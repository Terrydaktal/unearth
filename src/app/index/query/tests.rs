use super::*;

#[test]
fn narrow_recent_plan_keeps_equal_time_cutoff_and_caps_both_probes() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE dirs(id INTEGER PRIMARY KEY,path TEXT UNIQUE);
         CREATE TABLE strings(id INTEGER PRIMARY KEY,value TEXT UNIQUE);
         CREATE TABLE entries(id INTEGER PRIMARY KEY,dir_id INTEGER,name_id INTEGER,kind INTEGER,activity INTEGER,size INTEGER);
         CREATE INDEX idx_entries_kind_activity ON entries(kind,activity DESC);
         CREATE INDEX idx_entries_dir ON entries(dir_id);
         CREATE INDEX idx_entries_dir_kind_activity ON entries(dir_id,kind,activity DESC);
         INSERT INTO dirs VALUES(1,'/base'),(2,'/base/sub'),(3,'/baseX');
         INSERT INTO strings VALUES(1,'first'),(2,'second'),(3,'third'),(4,'outside');
         INSERT INTO entries VALUES (1,2,1,0,9,0),(2,1,2,0,9,0),(3,2,3,0,9,0),(4,3,4,0,12,0);"
    ).unwrap();
    assert!(prefer_local_recent_plan(&conn, "/base", "/base/", "/base0").unwrap());
    assert!(!prefer_local_recent_plan(&conn, "/", "/", "0").unwrap());
    for local in [true, false] {
        for (order, expected) in [(SortOrder::Desc, "first"), (SortOrder::Asc, "third")] {
            let sql = recent_query_base(local) + recent_order_sql(order) + " LIMIT 1";
            let name: String = conn
                .query_row(&sql, params![0, "/base", "/base/", "/base0"], |r| r.get(1))
                .unwrap();
            assert_eq!(name, expected);
        }
    }
    conn.execute_batch(
        "WITH RECURSIVE x(n) AS (VALUES(2) UNION ALL SELECT n+1 FROM x WHERE n<32)
                INSERT INTO dirs(path) SELECT '/base/empty' || n FROM x;",
    )
    .unwrap();
    assert!(!prefer_local_recent_plan(&conn, "/base", "/base/", "/base0").unwrap());
    conn.execute_batch(
        "DELETE FROM dirs WHERE path LIKE '/base/empty%';
        WITH RECURSIVE x(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM x WHERE n<509)
                INSERT INTO entries(dir_id,kind,activity,name_id) SELECT 1,0,n,1 FROM x;",
    )
    .unwrap();
    assert!(!prefer_local_recent_plan(&conn, "/base", "/base/", "/base0").unwrap());
}

fn result_frame(path: &[u8]) -> Vec<u8> {
    // Independent protocol fixture: flags, activity, size, then path bytes.
    let mut frame = Vec::new();
    frame.extend_from_slice(&(17u32 + path.len() as u32).to_le_bytes());
    frame.push(0);
    frame.extend_from_slice(&i64::MIN.to_le_bytes());
    frame.extend_from_slice(&4i64.to_le_bytes());
    frame.extend_from_slice(path);
    frame
}

#[test]
fn buffered_daemon_burst_does_not_request_a_flush_per_result() {
    let (reader, mut peer) = UnixStream::pair().unwrap();
    reader
        .set_read_timeout(Some(Duration::from_secs(1)))
        .unwrap();
    let mut bytes = Vec::new();
    for number in 0..32 {
        bytes.extend_from_slice(&result_frame(format!("/r/{number}").as_bytes()));
    }
    bytes.extend_from_slice(&0u32.to_le_bytes());
    peer.write_all(&bytes).unwrap();
    let mut reader = BufReader::new(reader);
    let mut paths = Vec::new();
    read_query_results_with_readiness(&mut reader, |row, next_frame_buffered| {
        assert!(next_frame_buffered, "complete burst is already buffered");
        paths.push(row.path);
        Ok(())
    })
    .unwrap();
    assert_eq!(
        paths,
        (0..32)
            .map(|number| format!("/r/{number}"))
            .collect::<Vec<_>>()
    );
}

#[test]
fn daemon_readiness_publishes_rows_before_partial_next_headers_and_bodies() {
    for split in [2, 4, 12] {
        let first = result_frame(b"/r/first");
        let second = result_frame(b"/r/second");
        let third = result_frame(b"/r/third");
        let (reader, mut peer) = UnixStream::pair().unwrap();
        reader
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        // The first record is complete, but the next length/body is not.
        let mut initial = first;
        initial.extend_from_slice(&second[..split]);
        peer.write_all(&initial).unwrap();
        let (sent, received) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let mut reader = BufReader::new(reader);
            read_query_results_with_readiness(&mut reader, |row, next_frame_buffered| {
                sent.send((row.path, next_frame_buffered)).unwrap();
                Ok(())
            })
        });
        assert_eq!(
            received.recv_timeout(Duration::from_secs(2)).unwrap(),
            ("/r/first".to_owned(), false),
            "first output must be publishable before reading the incomplete next frame"
        );
        let mut middle = second[split..].to_vec();
        middle.extend_from_slice(&third[..split]);
        peer.write_all(&middle).unwrap();
        assert_eq!(
            received.recv_timeout(Duration::from_secs(2)).unwrap(),
            ("/r/second".to_owned(), false),
            "later sparse output must be publishable too"
        );
        let mut final_bytes = third[split..].to_vec();
        final_bytes.extend_from_slice(&0u32.to_le_bytes());
        peer.write_all(&final_bytes).unwrap();
        assert_eq!(
            received.recv_timeout(Duration::from_secs(2)).unwrap().0,
            "/r/third"
        );
        worker.join().unwrap().unwrap();
    }
}

#[test]
fn daemon_readiness_keeps_frame_validation_and_early_consumer_stop() {
    for bytes in [
        16u32.to_le_bytes().to_vec(),
        (QUERY_MAX_FRAME as u32 + 1).to_le_bytes().to_vec(),
        vec![17, 0, 0, 0, 0, 0],
        result_frame(b"/r/invalid-\xff"),
    ] {
        let (reader, mut peer) = UnixStream::pair().unwrap();
        peer.write_all(&bytes).unwrap();
        drop(peer);
        let mut reader = BufReader::new(reader);
        let mut emitted = false;
        assert!(read_query_results_with_readiness(&mut reader, |_, _| {
            emitted = true;
            Ok(())
        })
        .is_err());
        assert!(!emitted);
    }

    let (reader, mut peer) = UnixStream::pair().unwrap();
    peer.write_all(&result_frame(b"/r/first")).unwrap();
    let mut reader = BufReader::new(reader);
    let result =
        read_query_results_with_readiness(&mut reader, |_, _| Err(QUERY_CONSUMER_STOP.to_owned()));
    assert_eq!(result.unwrap_err(), QUERY_CONSUMER_STOP);
}

#[test]
fn daemon_handshake_is_bounded_but_unlimited_results_have_no_read_timeout() {
    assert_eq!(daemon_handshake_timeout(None), Duration::from_secs(6));
    assert_eq!(
        daemon_handshake_timeout(Some(Duration::from_secs(60))),
        Duration::from_secs(60)
    );
    assert_eq!(
        daemon_handshake_timeout(Some(Duration::from_millis(25))),
        Duration::from_millis(25)
    );
    assert_eq!(
        daemon_handshake_timeout(Some(Duration::ZERO)),
        Duration::from_secs(6)
    );
    let (stream, _peer) = UnixStream::pair().unwrap();
    stream
        .set_read_timeout(Some(daemon_handshake_timeout(None)))
        .unwrap();
    assert_eq!(stream.read_timeout().unwrap(), Some(Duration::from_secs(6)));
    let reader = BufReader::new(stream);
    configure_daemon_result_timeout(&reader, None).unwrap();
    assert_eq!(reader.get_ref().read_timeout().unwrap(), None);
    configure_daemon_result_timeout(&reader, Some(Duration::from_secs(60))).unwrap();
    assert_eq!(
        reader.get_ref().read_timeout().unwrap(),
        Some(Duration::from_secs(60))
    );
}

#[test]
fn zero_search_deadline_bypasses_daemon_before_accessing_index_state() {
    let opts = super::super::super::cli::parse_args_from(
        ["--timeout", "0", "needle"].into_iter().map(str::to_owned),
    )
    .unwrap();
    let mut cache = DirStatsCache::default();
    let colors = fsx::colors::parse_ls_colors_value("");
    let result = run_indexed(&opts, None, &mut cache, &colors, false)
        .unwrap()
        .expect("zero timeout must not fall back to an unlimited indexed query");
    assert!(result.timed_out);
    assert!(!result.incomplete);
    assert!(result.lines.is_empty());
}

#[cfg(unix)]
#[test]
fn binary_index_record_restores_non_utf8_path_bytes() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    let raw = PathBuf::from(OsString::from_vec(b"/tmp/invalid-\xff".to_vec()));
    let encoded = fsx::encode_lossless_path(&raw);
    let mut output = Vec::new();
    write_binary_path_record(&mut output, &encoded, true).expect("write record");

    let length = u32::from_le_bytes(output[..4].try_into().expect("length")) as usize;
    assert_eq!(length, raw.as_os_str().as_bytes().len());
    assert_eq!(&output[4..], raw.as_os_str().as_bytes());
}
