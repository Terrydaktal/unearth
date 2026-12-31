#[cfg(feature = "watcher")]
use super::super::cli::parse_args_from;
use super::*;
#[cfg(feature = "watcher")]
mod server;
#[cfg(feature = "watcher")]
pub(crate) use server::start_query_server;

pub(crate) fn write_query_string(stream: &mut impl Write, value: &str) -> Result<(), String> {
    let bytes = value.as_bytes();
    let length = u32::try_from(bytes.len()).map_err(|_| "query string is too long".to_string())?;
    stream
        .write_all(&length.to_le_bytes())
        .and_then(|_| stream.write_all(bytes))
        .map_err(|e| e.to_string())
}

pub(crate) fn read_query_string(reader: &mut BufReader<UnixStream>) -> Result<String, String> {
    let mut length = [0u8; 4];
    reader.read_exact(&mut length).map_err(|e| e.to_string())?;
    let length = u32::from_le_bytes(length) as usize;
    if length > QUERY_MAX_FRAME {
        return Err("query string exceeds protocol limit".to_string());
    }
    let mut bytes = vec![0u8; length];
    reader.read_exact(&mut bytes).map_err(|e| e.to_string())?;
    String::from_utf8(bytes).map_err(|e| e.to_string())
}

pub(crate) fn write_query_request(
    stream: &mut UnixStream,
    opts: &Options,
    root: &Path,
    terms: &[String],
) -> Result<(), String> {
    let mut buffered = BufWriter::with_capacity(4096, stream);
    let stream = &mut buffered;
    let mut flags = 0u8;
    if opts.force_full {
        flags |= 1;
    }
    if opts.regex_mode {
        flags |= 1 << 1;
    }
    if opts.force_dir {
        flags |= 1 << 2;
    }
    if opts.force_file {
        flags |= 1 << 3;
    }
    if !opts.visible_only {
        flags |= 1 << 4;
    }
    if opts.recent_limit.is_some() {
        flags |= 1 << 5;
    }
    if opts.limit.is_some()
        && !opts.cache_output
        && opts.recent_limit.is_none()
        && opts.sort_field.is_none()
        && !opts.reverse
        && !opts.counts
        && !opts.sizes
        && !opts.long_format
        && super::super::presentation::can_stream_rendered(opts)
    {
        flags |= 1 << 6;
    }
    if opts.contains_all {
        flags |= 1 << 7;
    }
    stream
        .write_all(QUERY_PROTOCOL_MAGIC)
        .and_then(|_| stream.write_all(&[flags]))
        .map_err(|e| e.to_string())?;
    stream
        .write_all(
            &u64::try_from(opts.recent_limit.unwrap_or(0))
                .map_err(|_| "recent limit is too large".to_string())?
                .to_le_bytes(),
        )
        .and_then(|_| {
            let field = match opts.sort_field {
                Some(SortField::Date) => 1,
                Some(SortField::Size) => 2,
                Some(SortField::Name) => 3,
                None => 0,
            };
            let order = match opts.sort_order {
                Some(SortOrder::Asc) => 1,
                Some(SortOrder::Desc) | None => 2,
            };
            stream.write_all(&[field << 2 | order])
        })
        .and_then(|_| {
            stream.write_all(
                &u64::try_from(opts.limit.unwrap_or(0))
                    .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "limit too large"))?
                    .to_le_bytes(),
            )
        })
        .map_err(|e| e.to_string())?;
    write_query_string(stream, &normalize_index_dir(root))?;
    let term_count = u32::try_from(terms.len()).map_err(|_| "too many query terms".to_string())?;
    stream
        .write_all(&term_count.to_le_bytes())
        .map_err(|e| e.to_string())?;
    for term in terms {
        write_query_string(stream, term)?;
    }
    stream.flush().map_err(|e| e.to_string())
}

#[cfg(feature = "watcher")]
pub(crate) fn read_query_request(reader: &mut BufReader<UnixStream>) -> Result<Options, String> {
    let mut magic = [0u8; 8];
    reader.read_exact(&mut magic).map_err(|e| e.to_string())?;
    if &magic != QUERY_PROTOCOL_MAGIC {
        return Err("invalid fsxd query protocol header".to_string());
    }
    let mut flags = [0u8; 1];
    reader.read_exact(&mut flags).map_err(|e| e.to_string())?;
    let mut recent_limit = [0u8; 8];
    reader
        .read_exact(&mut recent_limit)
        .map_err(|e| e.to_string())?;
    let recent_limit = u64::from_le_bytes(recent_limit);
    let mut sort_code = [0u8; 1];
    reader
        .read_exact(&mut sort_code)
        .map_err(|e| e.to_string())?;
    let mut limit_bytes = [0u8; 8];
    reader
        .read_exact(&mut limit_bytes)
        .map_err(|e| e.to_string())?;
    let limit = u64::from_le_bytes(limit_bytes);
    let sort_field = match sort_code[0] >> 2 {
        0 => None,
        1 => Some("date"),
        2 => Some("size"),
        3 => Some("name"),
        _ => return Err("invalid query sort field".to_string()),
    };
    let sort_order = match sort_code[0] & 3 {
        1 => "asc",
        2 => "desc",
        _ => return Err("invalid query sort order".to_string()),
    };
    let root = read_query_string(reader)?;
    let mut request_bytes = root.len();
    if request_bytes > QUERY_MAX_REQUEST {
        return Err("query request exceeds protocol limit".to_string());
    }
    let mut count = [0u8; 4];
    reader.read_exact(&mut count).map_err(|e| e.to_string())?;
    let count = u32::from_le_bytes(count) as usize;
    if count > 256 {
        return Err("query has too many terms".to_string());
    }
    let mut terms = Vec::with_capacity(count);
    for _ in 0..count {
        let term = read_query_string(reader)?;
        request_bytes = request_bytes
            .checked_add(term.len())
            .ok_or_else(|| "query request exceeds protocol limit".to_string())?;
        if request_bytes > QUERY_MAX_REQUEST {
            return Err("query request exceeds protocol limit".to_string());
        }
        terms.push(term);
    }

    let mut args = vec!["--index".to_string()];
    if flags[0] & (1 << 5) != 0 {
        let limit =
            usize::try_from(recent_limit).map_err(|_| "recent limit is too large".to_string())?;
        if limit == 0 {
            return Err("recent query has no limit".to_string());
        }
        args.push("--recent".to_string());
        args.push(limit.to_string());
        args.extend([
            "--sort".to_string(),
            "date".to_string(),
            sort_order.to_string(),
        ]);
    } else if let Some(field) = sort_field {
        args.extend([
            "--sort".to_string(),
            field.to_string(),
            sort_order.to_string(),
        ]);
    }
    if flags[0] & 1 != 0 {
        args.push("--full".to_string());
    }
    if flags[0] & (1 << 1) != 0 {
        args.push("--regex".to_string());
    }
    if flags[0] & (1 << 2) != 0 {
        args.push("--dir".to_string());
    }
    if flags[0] & (1 << 3) != 0 {
        args.push("--file".to_string());
    }
    if flags[0] & (1 << 4) != 0 {
        args.push("--hidden".to_string());
    }
    if flags[0] & (1 << 6) != 0 {
        let limit = usize::try_from(limit).map_err(|_| "limit is too large".to_string())?;
        if limit == 0 {
            return Err("query limit must be positive".to_string());
        }
        args.extend(["--limit".to_string(), limit.to_string()]);
    }
    if flags[0] & (1 << 7) != 0 {
        args.push("--contains-all".into());
    }
    args.push("--".into());
    args.extend(terms);
    let root_path = fsx::decode_lossless_path(&root);
    args.push(root_path.to_string_lossy().into_owned());
    let mut opts = parse_args_from(args)?;
    opts.positional_os = opts.positional.iter().map(Into::into).collect();
    if let Some(raw) = opts.positional_os.last_mut() {
        *raw = root_path.into_os_string();
    }
    Ok(opts)
}

#[cfg(feature = "watcher")]
pub(crate) fn write_query_record(
    stream: &mut impl Write,
    result: &SearchResult,
    frame: &mut Vec<u8>,
) -> Result<(), String> {
    let path = result.path.as_bytes();
    let length = path
        .len()
        .checked_add(17)
        .and_then(|value| u32::try_from(value).ok())
        .ok_or_else(|| "query result path is too long".to_string())?;
    frame.clear();
    frame.extend_from_slice(&length.to_le_bytes());
    frame.push(u8::from(result.is_dir) | (u8::from(result.is_symlink) << 1));
    frame.extend_from_slice(
        &result
            .indexed_activity_nanos
            .unwrap_or(i64::MIN)
            .to_le_bytes(),
    );
    frame.extend_from_slice(
        &result
            .indexed_size
            .and_then(|size| i64::try_from(size).ok())
            .unwrap_or(i64::MIN)
            .to_le_bytes(),
    );
    frame.extend_from_slice(path);
    // Send each complete record immediately. Batching its fields eliminates
    // four syscalls without delaying the first result or changing timeouts.
    stream.write_all(frame).map_err(|e| e.to_string())
}

#[cfg(feature = "watcher")]
pub(crate) fn write_query_error(stream: &mut UnixStream, error: &str) -> Result<(), String> {
    stream
        .write_all(QUERY_RESPONSE_MAGIC)
        .map_err(|e| e.to_string())?;
    stream.write_all(&[1]).map_err(|e| e.to_string())?;
    write_query_string(stream, error)
}

#[cfg(feature = "watcher")]
pub(crate) fn handle_query_connection(
    mut stream: UnixStream,
    conn: &Connection,
) -> Result<(), String> {
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .map_err(|e| e.to_string())?;
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .map_err(|e| e.to_string())?;
    let mut reader = BufReader::new(stream.try_clone().map_err(|e| e.to_string())?);
    let opts = match read_query_request(&mut reader) {
        Ok(opts) => opts,
        Err(error) => {
            let _ = write_query_error(&mut stream, &error);
            return Ok(());
        }
    };
    stream
        .write_all(QUERY_RESPONSE_MAGIC)
        .and_then(|_| stream.write_all(&[0]))
        .map_err(|e| e.to_string())?;
    let mut frame = Vec::with_capacity(256);
    let mut output = super::super::streaming::StreamingWriter::new(32 * 1024, stream);
    let emit = |result: SearchResult| {
        write_query_record(&mut output, &result, &mut frame)?;
        output
            .finish_row()
            .and_then(|()| output.flush_if_due())
            .map_err(|e| e.to_string())
    };
    if opts.recent_limit.is_some() {
        query_recent_rows(&opts, conn, emit)?;
    } else {
        query_indexed_rows(&opts, None, conn, emit)?;
    }
    output
        .write_all(&0u32.to_le_bytes())
        .and_then(|()| output.flush())
        .map_err(|e| e.to_string())
}

pub(crate) fn ensure_index_search_ready(conn: &Connection) -> Result<bool, String> {
    let ready: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM index_meta WHERE key = 'fts_trigram_v1'",
            [],
            |row| row.get(0),
        )
        .map_err(|e| e.to_string())?;
    if ready > 0 {
        return Ok(true);
    }
    conn.execute_batch(
        "
        INSERT INTO strings_fts(strings_fts) VALUES ('rebuild');
        INSERT INTO dirs_fts(dirs_fts) VALUES ('rebuild');
        INSERT OR REPLACE INTO index_meta(key, value)
        VALUES ('fts_trigram_v1', 'ready');
        ",
    )
    .map_err(|e| e.to_string())?;
    Ok(true)
}

#[cfg(all(test, feature = "watcher"))]
mod optimization_tests {
    use super::server::receive_query_connections;
    use super::*;
    use std::sync::atomic::AtomicBool;

    #[derive(Default)]
    struct CountingWriter {
        bytes: Vec<u8>,
        writes: usize,
    }
    impl Write for CountingWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.writes += 1;
            self.bytes.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn result_framing_uses_one_write_and_reuses_storage_without_changing_bytes() {
        let result = SearchResult {
            path: "/r/a-%FF/".into(),
            path_encoded: true,
            is_dir: true,
            is_symlink: false,
            metadata: None,
            indexed_activity_nanos: Some(42),
            indexed_size: Some(123),
        };
        let mut expected = Vec::new();
        expected.extend_from_slice(&((result.path.len() + 17) as u32).to_le_bytes());
        expected.push(1);
        expected.extend_from_slice(&42i64.to_le_bytes());
        expected.extend_from_slice(&123i64.to_le_bytes());
        expected.extend_from_slice(result.path.as_bytes());
        let mut frame = Vec::with_capacity(256);
        let pointer = frame.as_ptr();
        let mut output = CountingWriter::default();
        write_query_record(&mut output, &result, &mut frame).unwrap();
        assert_eq!(output.bytes, expected);
        assert_eq!(output.writes, 1);
        assert_eq!(frame.as_ptr(), pointer);
        write_query_record(&mut output, &result, &mut frame).unwrap();
        assert_eq!(output.writes, 2);
        assert_eq!(frame.as_ptr(), pointer);
        assert_eq!(
            output.bytes,
            [expected.as_slice(), expected.as_slice()].concat()
        );
    }

    #[test]
    fn result_frame_reaches_peer_without_waiting_for_another_record() {
        let (mut writer, mut reader) = UnixStream::pair().unwrap();
        reader
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let result = SearchResult {
            path: "/r/a".into(),
            path_encoded: true,
            is_dir: false,
            is_symlink: true,
            metadata: None,
            indexed_activity_nanos: None,
            indexed_size: None,
        };
        write_query_record(&mut writer, &result, &mut Vec::new()).unwrap();
        let mut length = [0u8; 4];
        reader.read_exact(&mut length).unwrap();
        let mut payload = vec![0u8; u32::from_le_bytes(length) as usize];
        reader.read_exact(&mut payload).unwrap();
        assert_eq!(payload[0], 2);
        assert_eq!(&payload[1..9], &i64::MIN.to_le_bytes());
        assert_eq!(&payload[9..17], &i64::MIN.to_le_bytes());
        assert_eq!(&payload[17..], result.path.as_bytes());
    }

    #[test]
    fn idle_query_worker_exits_on_channel_disconnect_without_polling() {
        let (sender, receiver) = crossbeam_channel::bounded(2);
        let (finished, done) = crossbeam_channel::bounded(1);
        let join = std::thread::spawn(move || {
            receive_query_connections(&receiver, &AtomicBool::new(false), |_| {
                panic!("no requests expected")
            });
            finished.send(()).unwrap();
        });
        assert!(done.recv_timeout(Duration::from_millis(20)).is_err());
        drop(sender);
        done.recv_timeout(Duration::from_secs(1)).unwrap();
        join.join().unwrap();
    }

    #[test]
    fn stopped_query_worker_does_not_handle_a_queued_request() {
        let (sender, receiver) = crossbeam_channel::bounded(2);
        let (stream, _peer) = UnixStream::pair().unwrap();
        sender.send(stream).unwrap();
        receive_query_connections(&receiver, &AtomicBool::new(true), |_| {
            panic!("shutdown must discard queued requests")
        });
        assert_eq!(receiver.len(), 1);
    }
}
