use super::*;

#[test]
fn foreground_search_has_no_default_deadline() {
    for arguments in [
        vec!["needle"],
        vec!["--live", "-F", "needle", "/tmp"],
        vec![
            "--live",
            "--contains-all",
            "needle",
            "other",
            "--path",
            "/tmp",
        ],
    ] {
        let mut options = parse_args_from(arguments.into_iter().map(str::to_string))
            .expect("valid foreground search");
        apply_snapshot_refresh_timeout(&mut options);
        assert!(options.timeout_dur.is_none());
        assert!(!options.timeout_explicit);
    }
}

#[test]
fn explicit_deadlines_preserve_seconds_minutes_and_immediate_zero() {
    for (arguments, seconds) in [
        (vec!["--timeout", "0", "needle"], 0),
        (vec!["--timeout=0", "needle"], 0),
        (vec!["--timeout", "9", "needle"], 9),
        (vec!["--timeout=9s", "needle"], 9),
        (vec!["--timeout", "2m", "needle"], 120),
        (vec!["--timeout=2m", "needle"], 120),
    ] {
        let mut options = parse_args_from(arguments.into_iter().map(str::to_string))
            .expect("valid explicit deadline");
        apply_snapshot_refresh_timeout(&mut options);
        assert_eq!(options.timeout_dur, Some(Duration::from_secs(seconds)));
        assert!(options.timeout_explicit);
    }
}

#[test]
fn missing_malformed_and_overflowing_deadlines_are_rejected() {
    assert!(parse_args_from(["--timeout".to_string()]).is_err());
    for value in [
        "",
        "-1",
        "+1",
        "1.5",
        "1h",
        "s",
        "1ms",
        "off",
        "--timeout=1",
        "18446744073709551616",
        "18446744073709551615m",
    ] {
        for arguments in [
            vec![
                "--timeout".to_string(),
                value.to_string(),
                "needle".to_string(),
            ],
            vec![format!("--timeout={value}"), "needle".to_string()],
        ] {
            assert!(parse_args_from(arguments.clone()).is_err(), "{arguments:?}");
        }
    }
}

#[test]
#[cfg(feature = "index")]
fn background_snapshot_refresh_keeps_its_safety_deadline() {
    let mut options = parse_args_from(
        ["--snapshot-refresh", "needle"]
            .into_iter()
            .map(str::to_string),
    )
    .expect("background snapshot refresh");
    assert!(options.timeout_dur.is_none());
    apply_snapshot_refresh_timeout(&mut options);
    assert_eq!(options.timeout_dur, Some(Duration::from_secs(24 * 60 * 60)));
    assert!(!options.timeout_explicit);

    for value in ["0", "2m"] {
        let mut explicit = parse_args_from(
            ["--snapshot-refresh", "--timeout", value, "needle"]
                .into_iter()
                .map(str::to_string),
        )
        .expect("explicit background snapshot deadline");
        apply_snapshot_refresh_timeout(&mut explicit);
        assert_eq!(explicit.timeout_dur, Some(parse_duration(value).unwrap()));
        assert!(explicit.timeout_explicit);
    }
}

#[test]
fn help_explains_unlimited_default_and_explicit_zero() {
    let help = usage();
    assert!(help.contains("Searches have no time limit by default."));
    assert!(help.contains("Ctrl+C cancels a foreground search."));
    assert!(help.contains("--timeout 0 expires immediately; it does not mean unlimited."));
}

#[test]
fn inline_non_utf8_path_option_keeps_original_bytes() {
    let value = OsString::from_vec(b"--path=/tmp/raw-\xff".to_vec());
    let decoded = inline_option_value(&value, "--path").expect("inline option value");
    assert_eq!(decoded.as_os_str().as_bytes(), b"/tmp/raw-\xff");

    let (path, positional) = raw_operands(&[value]).expect("raw operands");
    assert_eq!(
        path.expect("path override").as_os_str().as_bytes(),
        b"/tmp/raw-\xff"
    );
    assert!(positional.is_empty());
}

#[test]
fn path_transport_options_parse() {
    let options = parse_args_from(
        ["--case-sensitive", "--lossless-paths", "needle"]
            .into_iter()
            .map(str::to_string),
    )
    .expect("path transport options");

    assert!(options.case_sensitive);
    assert!(options.lossless_paths);
    assert_eq!(options.positional, vec!["needle"]);
}

#[test]
fn live_mode_disables_implicit_full_path_indexing() {
    let options = parse_args_from(
        ["--live", "-F", "needle", "/tmp"]
            .into_iter()
            .map(str::to_string),
    )
    .expect("live options");

    assert!(options.live_only);
    assert!(options.force_full);
    assert!(!options.index_mode);
    assert!(!options.index_if_watched);
}

#[test]
fn live_mode_rejects_explicit_indexing() {
    let error = parse_args_from(
        ["--no-index", "--index", "needle"]
            .into_iter()
            .map(str::to_string),
    )
    .expect_err("conflicting live/index modes");

    assert!(error.contains("cannot be combined"));
}

#[test]
#[cfg(feature = "index")]
fn diagnostic_status_and_metrics_bounds_parse() {
    let options = parse_args_from(
        [
            "--watch-status-json",
            "--watch-metrics-ttl",
            "7",
            "--watch-metrics-max-bytes=4096",
        ]
        .into_iter()
        .map(str::to_string),
    )
    .expect("diagnostic options");
    assert!(options.watch_status);
    assert!(options.watch_status_json);
    assert_eq!(options.watch_metrics_ttl, 7);
    assert_eq!(options.watch_metrics_max_bytes, 4096);
}

#[test]
#[cfg(not(feature = "index"))]
fn sqlite_free_build_rejects_index_diagnostic_status() {
    let error = parse_args_from(["--watch-status-json".to_string()])
        .expect_err("index diagnostics require the optional index feature");
    assert!(error.contains("built without the index feature"));
}
