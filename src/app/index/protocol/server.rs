use super::*;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

struct SocketPath {
    path: PathBuf,
    id: (u64, u64),
}

impl SocketPath {
    fn identity(path: &Path) -> io::Result<(u64, u64)> {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};
        let md = path.symlink_metadata()?;
        if !md.file_type().is_socket() {
            return Err(io::Error::other(
                "refusing to replace a non-socket at the query path",
            ));
        }
        Ok((md.dev(), md.ino()))
    }

    fn bind(path: PathBuf) -> io::Result<(UnixListener, Self)> {
        let listener = match UnixListener::bind(&path) {
            Ok(listener) => listener,
            Err(error) if error.kind() == io::ErrorKind::AddrInUse => {
                let existing = Self::identity(&path)?;
                match UnixStream::connect(&path) {
                    Ok(_) => return Err(error),
                    Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => (),
                    Err(e) => return Err(e),
                }
                if Self::identity(&path)? != existing {
                    return Err(error);
                }
                fs::remove_file(&path)?;
                UnixListener::bind(&path)?
            }
            Err(error) => return Err(error),
        };
        let id = Self::identity(&path)?;
        let guard = Self { path, id };
        fs::set_permissions(&guard.path, fs::Permissions::from_mode(0o600))?;
        Ok((listener, guard))
    }
}

impl Drop for SocketPath {
    fn drop(&mut self) {
        if Self::identity(&self.path).ok() == Some(self.id) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

pub(crate) struct QueryServerHandle {
    stop: Arc<AtomicBool>,
    shutdown: UnixListener,
    // Drop the guard before releasing the lease.
    _socket: SocketPath,
    _lease: File,
    join: Option<std::thread::JoinHandle<()>>,
}

fn wake_listener(listener: &UnixListener) {
    use std::os::fd::AsRawFd;
    // SAFETY: the live duplicate of the Linux listening socket pins the
    // descriptor. shutdown wakes accept even if the name has been replaced.
    unsafe {
        libc::shutdown(listener.as_raw_fd(), libc::SHUT_RDWR);
    }
}

impl Drop for QueryServerHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        wake_listener(&self.shutdown);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

pub(super) fn receive_query_connections(
    receiver: &crossbeam_channel::Receiver<UnixStream>,
    stop: &AtomicBool,
    mut handle: impl FnMut(UnixStream),
) {
    while !stop.load(Ordering::Acquire) {
        let Ok(stream) = receiver.recv() else {
            break;
        };
        if stop.load(Ordering::Acquire) {
            break;
        }
        handle(stream);
    }
}

fn query_server_loop(listener: UnixListener, stop: Arc<AtomicBool>) {
    let (sender, receiver) = crossbeam_channel::bounded::<UnixStream>(64);
    let workers = (0..4)
        .filter_map(|index| {
            let receiver = receiver.clone();
            let worker_stop = Arc::clone(&stop);
            std::thread::Builder::new()
                .name(format!("fsxd-query-{index}"))
                .spawn(move || {
                    let conn = match open_index_db_readonly() {
                        Ok(conn) => conn,
                        Err(error) => {
                            eprintln!("fsxd: query worker {index} could not open index: {error}");
                            return;
                        }
                    };
                    receive_query_connections(&receiver, &worker_stop, |stream| {
                        if let Err(error) = handle_query_connection(stream, &conn) {
                            eprintln!("fsxd: query worker {index} request failed: {error}");
                        }
                    });
                })
                .ok()
        })
        .collect::<Vec<_>>();
    if workers.is_empty() {
        eprintln!("fsxd: unable to start any query workers");
        return;
    }
    while !stop.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, _)) => {
                if stop.load(Ordering::Acquire) {
                    break;
                }
                if sender.try_send(stream).is_err() {
                    // Never let an untrusted local client block the accept
                    // loop or prevent the daemon from observing shutdown.
                    continue;
                }
            }
            Err(error) => {
                if !stop.load(Ordering::Acquire) {
                    eprintln!("fsxd: query socket accept failed: {error}");
                }
                break;
            }
        }
    }
    drop(sender);
    for worker in workers {
        let _ = worker.join();
    }
}

pub(crate) fn start_query_server() -> Result<QueryServerHandle, String> {
    let socket =
        query_socket_path().ok_or_else(|| "Could not determine fsx cache dir".to_string())?;
    if let Some(parent) = socket.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        let metadata = fs::symlink_metadata(parent).map_err(|e| e.to_string())?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err("fsxd query socket parent is not a real directory".to_string());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            if metadata.uid() != unsafe { libc::getuid() } {
                return Err("fsxd query socket parent is not user-owned".to_string());
            }
            if metadata.mode() & 0o077 != 0 {
                fs::set_permissions(parent, fs::Permissions::from_mode(0o700))
                    .map_err(|e| e.to_string())?;
            }
        }
    }
    let lock = socket.with_file_name(format!(
        "{}.lock",
        socket
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("fsxd.sock")
    ));
    let lease = acquire_refresh_lock(&lock)
        .map_err(|err| format!("cannot acquire fsxd query server lock: {err}"))?;
    // Acquire the cleanup guard before any fallible worker setup. A
    // shutdown never needs the pathname to still name this listener.
    let (listener, guard) = SocketPath::bind(socket).map_err(|e| e.to_string())?;
    let shutdown = listener.try_clone().map_err(|e| e.to_string())?;
    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = Arc::clone(&stop);
    let join = std::thread::Builder::new()
        .name("fsxd-query".to_string())
        .spawn(move || query_server_loop(listener, thread_stop))
        .map_err(|e| e.to_string())?;
    Ok(QueryServerHandle {
        stop,
        shutdown,
        _socket: guard,
        _lease: lease,
        join: Some(join),
    })
}

#[cfg(test)]
mod socket_tests {
    use super::*;

    #[test]
    fn stale_socket_recovery_never_replaces_a_file_or_live_listener() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.sock");
        fs::write(&path, b"data").unwrap();
        assert!(SocketPath::bind(path.clone()).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"data");
        fs::rename(&path, dir.path().join("data")).unwrap();
        let listener = UnixListener::bind(&path).unwrap();
        assert!(SocketPath::bind(path.clone()).is_err());
        drop(listener);
        let (_listener, guard) = SocketPath::bind(path.clone()).unwrap();
        drop(guard);
        assert!(!path.exists());
    }

    #[test]
    fn shutdown_wakes_original_listener_and_leaves_replacement_intact() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.sock");
        let (listener, guard) = SocketPath::bind(path.clone()).unwrap();
        let shutdown = listener.try_clone().unwrap();
        let old = dir.path().join("moved");
        fs::rename(&path, &old).unwrap();
        let _other = UnixListener::bind(&path).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let job = std::thread::spawn(move || tx.send(listener.accept().is_err()).unwrap());
        wake_listener(&shutdown);
        let result = rx.recv_timeout(std::time::Duration::from_secs(2));
        if result.is_err() {
            let _ = UnixStream::connect(old);
        }
        job.join().unwrap();
        assert!(result.unwrap());
        drop(guard);
        assert!(UnixStream::connect(path).is_ok());
    }
}
