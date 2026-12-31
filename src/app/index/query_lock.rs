//! Stable advisory leases: a stale file is harmless, unlinking it while another
//! process owns the inode is not. Pass the locked description to refresh children.
use fsx::lease::{lock_private, open_private as open, verify_private as verify};
use std::fs::{self, File};
use std::io::{self, Read, Seek, Write};
use std::os::fd::AsFd;
#[cfg(test)]
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::{Command, Stdio};

const INHERITED: &str = "UNEARTH_REFRESH_STDIN_LEASE";

struct Record {
    pid: u32,
    start: Option<u64>,
    advisory: bool,
}

impl Record {
    fn read(file: &mut File) -> io::Result<Option<Self>> {
        file.rewind()?;
        let mut text = String::new();
        file.take(257).read_to_string(&mut text)?;
        if text.is_empty() {
            return Ok(None);
        }
        let invalid = || io::Error::new(io::ErrorKind::InvalidData, "unrecognised lease contents");
        if text.len() > 256 {
            return Err(invalid());
        }
        let mut fields = text.split_ascii_whitespace();
        let pid = fields
            .next()
            .and_then(|s| s.parse().ok())
            .filter(|p| *p != 0 && *p <= i32::MAX as u32)
            .ok_or_else(invalid)?;
        let start = match fields.next() {
            None | Some("-1") => None,
            Some(value) => Some(value.parse().map_err(|_| invalid())?),
        };
        let advisory = match fields.next() {
            None => false,
            Some("lease-v1") if start.is_some() && fields.next().is_none() => true,
            _ => return Err(invalid()),
        };
        Ok(Some(Self {
            pid,
            start,
            advisory,
        }))
    }
    fn legacy_active(&self) -> bool {
        // Older writers used PID [starttime] and did not take a file lock.
        // Never overwrite their record while the owner may still be active.
        !self.advisory
            && fsx::process::status(self.pid, None, self.start) != fsx::process::Owner::Gone
    }
}

fn take(mut file: File, path: &Path) -> io::Result<File> {
    lock_private(&file, path)?;
    if Record::read(&mut file)?.is_some_and(|record| record.legacy_active()) {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "legacy refresh owner may still be active",
        ));
    }
    file.rewind()?;
    let pid = std::process::id();
    let start = fsx::process::starttime(pid).unwrap_or_default();
    let record = format!("{pid} {start} lease-v1\n");
    file.write_all(record.as_bytes())?;
    file.set_len(record.len() as u64)?;
    verify(&file, path)?;
    Ok(file)
}

pub(crate) fn acquire_refresh_lock(path: &Path) -> io::Result<File> {
    if std::env::var_os(INHERITED).as_deref() == Some(path.as_os_str()) {
        let held = File::from(io::stdin().as_fd().try_clone_to_owned()?);
        verify(&held, path)?;
        return take(held, path);
    }
    take(open(path, true)?, path)
}

pub(super) fn spawn(command: &mut Command, path: &Path) -> io::Result<()> {
    let lease = take(open(path, true)?, path)?;
    command
        .env(INHERITED, path)
        .stdin(Stdio::from(lease))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    Ok(())
}

pub(super) fn inspect(path: &Path) -> io::Result<(bool, Option<i64>, bool)> {
    let mut file = match open(path, false) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((false, None, false)),
        other => other?,
    };
    let locked = match file.try_lock_shared() {
        Ok(()) => false,
        Err(fs::TryLockError::WouldBlock) => true,
        Err(fs::TryLockError::Error(e)) => return Err(e),
    };
    let Some(record) = Record::read(&mut file)? else {
        return Ok((locked, None, false));
    };
    if !locked && !record.legacy_active() {
        return Ok((false, None, false));
    }
    let alive = record.start.is_some() && fsx::process::starttime(record.pid) == record.start;
    Ok((true, Some(i64::from(record.pid)), alive))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn lease_tracks_descriptor_not_contents_or_presence() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("refresh.lock");
        let held = acquire_refresh_lock(&path).unwrap();
        let inherited = held.try_clone().unwrap();
        drop(held);
        assert!(acquire_refresh_lock(&path).is_err());
        assert!(inspect(&path).unwrap().0);
        let inode = inherited.metadata().unwrap().ino();
        drop(inherited);
        assert_eq!(inspect(&path).unwrap(), (false, None, false));
        assert_eq!(
            acquire_refresh_lock(&path)
                .unwrap()
                .metadata()
                .unwrap()
                .ino(),
            inode
        );
    }

    #[test]
    fn live_legacy_leases_and_unrecognized_data_are_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lease");
        let pid = std::process::id();
        for record in [
            format!("{pid}\n"),
            format!("{pid} {}\n", fsx::process::starttime(pid).unwrap()),
            "unrelated data".to_string(),
        ] {
            fs::write(&path, &record).unwrap();
            assert!(acquire_refresh_lock(&path).is_err());
            assert_eq!(fs::read_to_string(&path).unwrap(), record);
        }
    }

    #[test]
    fn refuses_links_and_preserves_data() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        fs::write(&data, b"keep").unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&data, &link).unwrap();
        assert!(acquire_refresh_lock(&link).is_err());
        let hard = dir.path().join("hard");
        fs::hard_link(&data, &hard).unwrap();
        assert!(acquire_refresh_lock(&hard).is_err());
        assert_eq!(fs::read(&data).unwrap(), b"keep");
    }
}
