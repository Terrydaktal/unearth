use super::*;

pub(crate) fn parse_duration(t: &str) -> Result<Duration, String> {
    let (number, multiplier) = match t.strip_suffix(['s', 'm']) {
        Some(value) => (value, t.as_bytes().last().copied()),
        None => (t, None),
    };
    if number.is_empty() || !number.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(format!("Invalid timeout format: {}", t));
    }
    let seconds = number
        .parse::<u64>()
        .map_err(|_| format!("Invalid timeout format: {}", t))?;
    let seconds = if multiplier == Some(b'm') {
        seconds
            .checked_mul(60)
            .ok_or_else(|| format!("Invalid timeout format: {}", t))?
    } else {
        seconds
    };
    Ok(Duration::from_secs(seconds))
}

pub(crate) fn parse_args() -> Result<Options, String> {
    // `args()` panics before we can report an error when a Unix operand is not
    // valid UTF-8. Keep parsing total; filesystem paths are handled as bytes
    // by the search layer where possible.
    let raw_args: Vec<OsString> = env::args_os().skip(1).collect();
    let mut options = parse_args_from(
        raw_args
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned()),
    )?;
    let (path_override_os, positional_os) = raw_operands(&raw_args)?;
    options.path_override_os = path_override_os;
    options.positional_os = positional_os;
    options.index_refresh_os = raw_option_value(&raw_args, "--index-refresh");
    options.index_snapshot_os = raw_option_value(&raw_args, "--index-snapshot");
    options.index_purge_os = raw_option_value(&raw_args, "--index-purge");
    options.watch_metrics_os = raw_option_value(&raw_args, "--watch-metrics");
    Ok(options)
}

pub(super) fn raw_option_value(args: &[OsString], option: &str) -> Option<OsString> {
    args.iter().enumerate().find_map(|(index, value)| {
        if let Some(value) = inline_option_value(value, option) {
            Some(value)
        } else if value.to_str() == Some(option) {
            args.get(index + 1).cloned()
        } else {
            None
        }
    })
}

pub(super) fn inline_option_value(value: &OsString, option: &str) -> Option<OsString> {
    #[cfg(unix)]
    {
        let prefix = format!("{option}=");
        let bytes = value.as_os_str().as_bytes();
        bytes
            .strip_prefix(prefix.as_bytes())
            .map(|value| OsString::from_vec(value.to_vec()))
    }
    #[cfg(not(unix))]
    {
        value
            .to_str()
            .and_then(|value| value.strip_prefix(&format!("{option}=")))
            .map(OsString::from)
    }
}

pub(super) fn raw_operands(args: &[OsString]) -> Result<(Option<OsString>, Vec<OsString>), String> {
    let mut positional = Vec::new();
    let mut path_override = None;
    let mut i = 0usize;
    let mut options_done = false;
    while i < args.len() {
        let raw = args[i].to_str();
        if options_done {
            positional.push(args[i].clone());
            i += 1;
            continue;
        }
        if raw == Some("--") {
            options_done = true;
            i += 1;
            continue;
        }
        if let Some(value) = inline_option_value(&args[i], "--path") {
            path_override = Some(value);
            i += 1;
            continue;
        }
        if [
            "--timeout",
            "--threads",
            "--color",
            "--sort",
            "--limit",
            "--recent",
            "--index-refresh",
            "--index-snapshot",
            "--index-purge",
            "--watch-metrics",
            "--watch-metrics-ttl",
            "--watch-metrics-max-bytes",
        ]
        .iter()
        .any(|option| inline_option_value(&args[i], option).is_some())
        {
            i += 1;
            continue;
        }
        match raw {
            Some("--path") => {
                i += 1;
                let value = args
                    .get(i)
                    .ok_or_else(|| "--path requires a directory argument".to_string())?;
                path_override = Some(value.clone());
            }
            Some(value) if value.starts_with("--path=") => {
                path_override = Some(OsString::from(&value[7..]));
            }
            Some(value)
                if matches!(
                    value,
                    "--timeout"
                        | "--threads"
                        | "--color"
                        | "--sort"
                        | "--limit"
                        | "--recent"
                        | "--index-refresh"
                        | "--index-snapshot"
                        | "--index-purge"
                        | "--watch-metrics"
                        | "--watch-metrics-ttl"
                        | "--watch-metrics-max-bytes"
                ) =>
            {
                i += if value == "--sort" { 2 } else { 1 };
                if i >= args.len() {
                    return Err(format!("{value} requires an argument"));
                }
            }
            Some(value) if value.starts_with("--") => {}
            Some(value) if value.starts_with('-') && value.len() > 1 => {}
            _ => positional.push(args[i].clone()),
        }
        i += 1;
    }
    Ok((path_override, positional))
}

pub(crate) fn parse_args_from<I>(arguments: I) -> Result<Options, String>
where
    I: IntoIterator<Item = String>,
{
    let args: Vec<String> = arguments.into_iter().collect();
    let mut opts = Options {
        timeout_dur: None,
        timeout_explicit: false,
        force_pattern_mode: false,
        long_format: false,
        long_extended: false,
        sizes: false,
        counts: false,
        regex_mode: false,
        case_sensitive: false,
        sort_field: None,
        sort_order: None,
        limit: None,
        reverse: false,
        no_recurse: false,
        follow_links: false,
        respect_ignore: false,
        visible_only: true,
        threads_override: 8,
        threads_explicit: false,
        cache_output: false,
        snapshot_cache: false,
        snapshot_refresh: false,
        live_only: false,
        index_mode: false,
        index_if_watched: false,
        index_binary: false,
        recent_limit: None,
        index_refresh: None,
        index_snapshot: None,
        index_purge: None,
        watch: false,
        watch_status: false,
        watch_status_json: false,
        watch_metrics: None,
        watch_metrics_os: None,
        watch_metrics_ttl: 300,
        watch_metrics_max_bytes: 16 * 1024 * 1024,
        absolute_paths: false,
        lossless_paths: false,
        force_dir: false,
        force_file: false,
        force_full: false,
        classify: false,
        color_when: ColorWhen::Auto,
        hyperlinks: false,
        highlight_match: false,
        contains_all: false,
        path_override: None,
        positional: Vec::new(),
        path_override_os: None,
        positional_os: Vec::new(),
        index_refresh_os: None,
        index_snapshot_os: None,
        index_purge_os: None,
    };

    let mut i = 0usize;

    while i < args.len() {
        let arg = &args[i];

        if arg.starts_with('-') && !arg.starts_with("--") && arg.len() > 2 {
            if !arg[1..].chars().all(|ch| {
                matches!(
                    ch,
                    'd' | 'f' | 'F' | 'C' | 'A' | 'r' | 'R' | 'H' | 'b' | 'l' | 'L'
                )
            }) {
                return Err(format!(
                    "Unknown short option '{}'; use --help for usage",
                    arg
                ));
            }
            for ch in arg[1..].chars() {
                let handled = match ch {
                    'd' => {
                        opts.force_dir = true;
                        true
                    }
                    'f' => {
                        opts.force_file = true;
                        true
                    }
                    'F' => {
                        opts.force_full = true;
                        true
                    }
                    'C' => {
                        opts.classify = true;
                        true
                    }
                    'A' => {
                        opts.absolute_paths = true;
                        true
                    }
                    'r' => {
                        opts.regex_mode = true;
                        true
                    }
                    'R' => {
                        opts.no_recurse = true;
                        true
                    }
                    'H' => {
                        opts.visible_only = false;
                        true
                    }
                    'b' => {
                        opts.force_pattern_mode = true;
                        true
                    }
                    'l' => {
                        opts.long_format = true;
                        true
                    }
                    'L' => {
                        opts.long_format = true;
                        opts.long_extended = true;
                        true
                    }
                    'h' => {
                        print!("{}", usage());
                        std::process::exit(0);
                    }
                    'V' => {
                        println!("unearth {}", VERSION);
                        std::process::exit(0);
                    }
                    _ => unreachable!("short options were validated above"),
                };
                debug_assert!(handled);
            }
            i += 1;
            continue;
        }

        match arg.as_str() {
            "--timeout" => {
                i += 1;
                if i >= args.len() {
                    return Err("--timeout requires a duration".to_string());
                }
                opts.timeout_dur = Some(parse_duration(&args[i])?);
                opts.timeout_explicit = true;
            }
            _ if arg.starts_with("--timeout=") => {
                opts.timeout_dur = Some(parse_duration(&arg["--timeout=".len()..])?);
                opts.timeout_explicit = true;
            }
            "--threads" => {
                i += 1;
                if i >= args.len() {
                    return Err("--threads requires a positive integer".to_string());
                }
                opts.threads_override = args[i]
                    .parse::<usize>()
                    .map_err(|_| "Invalid threads count")?;
                if opts.threads_override == 0 {
                    return Err("--threads requires a positive integer".to_string());
                }
                opts.threads_explicit = true;
            }
            _ if arg.starts_with("--threads=") => {
                opts.threads_override = arg
                    .trim_start_matches("--threads=")
                    .parse::<usize>()
                    .map_err(|_| "Invalid threads count")?;
                if opts.threads_override == 0 {
                    return Err("--threads requires a positive integer".to_string());
                }
                opts.threads_explicit = true;
            }
            "--color" => {
                i += 1;
                if i >= args.len() {
                    return Err("--color requires auto, always, or never".to_string());
                }
                opts.color_when = parse_color_when(&args[i])?;
            }
            _ if arg.starts_with("--color=") => {
                opts.color_when = parse_color_when(arg.trim_start_matches("--color="))?;
            }
            "--hyperlink" => opts.hyperlinks = true,
            "--highlight-match" | "--match-red" => opts.highlight_match = true,
            "--contains-all" => opts.contains_all = true,
            "--path" => {
                i += 1;
                if i < args.len() {
                    opts.path_override = Some(args[i].clone());
                } else {
                    return Err("--path requires a directory argument".to_string());
                }
            }
            _ if arg.starts_with("--path=") => {
                let v = arg.trim_start_matches("--path=").to_string();
                if v.is_empty() {
                    return Err("--path requires a non-empty directory argument".to_string());
                }
                opts.path_override = Some(v);
            }
            "--dir" | "-d" => opts.force_dir = true,
            "--file" | "-f" => opts.force_file = true,
            "--full" | "-F" => opts.force_full = true,
            "--counts" => opts.counts = true,
            "--classify" | "-C" => opts.classify = true,
            "--absolute-paths" | "-A" => opts.absolute_paths = true,
            "--regex" | "-r" => opts.regex_mode = true,
            "--case-sensitive" => opts.case_sensitive = true,
            "--lossless-paths" => opts.lossless_paths = true,
            "--sort" => {
                if i + 2 >= args.len() {
                    return Err("--sort requires a field and order".to_string());
                }
                let field = args[i + 1].as_str();
                let order = args[i + 2].as_str();
                opts.sort_field = match field {
                    "date" => Some(SortField::Date),
                    "size" => Some(SortField::Size),
                    "name" => Some(SortField::Name),
                    _ => return Err(format!("Unsupported sort field '{}'", field)),
                };
                opts.sort_order = match order {
                    "asc" => Some(SortOrder::Asc),
                    "desc" => Some(SortOrder::Desc),
                    _ => return Err(format!("Unsupported sort order '{}'", order)),
                };
                i += 2;
            }
            "--limit" => {
                i += 1;
                if i < args.len() {
                    let parsed = args[i]
                        .parse::<usize>()
                        .map_err(|_| "--limit requires a positive integer".to_string())?;
                    if parsed == 0 {
                        return Err("--limit requires a positive integer".to_string());
                    }
                    opts.limit = Some(parsed);
                } else {
                    return Err("--limit requires a count".to_string());
                }
            }
            _ if arg.starts_with("--limit=") => {
                let parsed = arg
                    .trim_start_matches("--limit=")
                    .parse::<usize>()
                    .map_err(|_| "--limit requires a positive integer".to_string())?;
                if parsed == 0 {
                    return Err("--limit requires a positive integer".to_string());
                }
                opts.limit = Some(parsed);
            }
            "--reverse" => opts.reverse = true,
            "--no-recurse" | "-R" => opts.no_recurse = true,
            "--follow-links" => opts.follow_links = true,
            "--ignore" => opts.respect_ignore = true,
            "--hidden" | "-H" => opts.visible_only = false,
            "--cache-raw" => opts.cache_output = true,
            "--snapshot-cache" => opts.snapshot_cache = true,
            "--snapshot-refresh" => opts.snapshot_refresh = true,
            "--live" | "--no-index" => opts.live_only = true,
            "--index" => opts.index_mode = true,
            "--index-if-watched" => opts.index_if_watched = true,
            "--index-binary" => {
                opts.index_mode = true;
                opts.index_binary = true;
            }
            "--recent" => {
                i += 1;
                if i < args.len() {
                    opts.recent_limit = Some(
                        args[i]
                            .parse::<usize>()
                            .map_err(|_| "--recent requires a positive integer".to_string())?,
                    );
                    if opts.recent_limit == Some(0) {
                        return Err("--recent requires a positive integer".to_string());
                    }
                    opts.index_mode = true;
                } else {
                    return Err("--recent requires a count".to_string());
                }
            }
            _ if arg.starts_with("--recent=") => {
                let value = arg.trim_start_matches("--recent=");
                let parsed = value
                    .parse::<usize>()
                    .map_err(|_| "--recent requires a positive integer".to_string())?;
                if parsed == 0 {
                    return Err("--recent requires a positive integer".to_string());
                }
                opts.recent_limit = Some(parsed);
                opts.index_mode = true;
            }
            "--index-refresh" => {
                i += 1;
                if i < args.len() {
                    opts.index_refresh = Some(args[i].clone());
                } else {
                    return Err("--index-refresh requires a root path".to_string());
                }
            }
            _ if arg.starts_with("--index-refresh=") => {
                let v = arg.trim_start_matches("--index-refresh=").to_string();
                if v.is_empty() {
                    return Err("--index-refresh requires a non-empty root path".to_string());
                }
                opts.index_refresh = Some(v);
            }
            "--index-snapshot" => {
                i += 1;
                if i < args.len() {
                    opts.index_snapshot = Some(args[i].clone());
                } else {
                    return Err("--index-snapshot requires a root path".to_string());
                }
            }
            _ if arg.starts_with("--index-snapshot=") => {
                let v = arg.trim_start_matches("--index-snapshot=").to_string();
                if v.is_empty() {
                    return Err("--index-snapshot requires a non-empty root path".to_string());
                }
                opts.index_snapshot = Some(v);
            }
            "--index-purge" => {
                i += 1;
                if i < args.len() {
                    opts.index_purge = Some(args[i].clone());
                } else {
                    return Err("--index-purge requires a root path".to_string());
                }
            }
            _ if arg.starts_with("--index-purge=") => {
                let v = arg.trim_start_matches("--index-purge=").to_string();
                if v.is_empty() {
                    return Err("--index-purge requires a non-empty root path".to_string());
                }
                opts.index_purge = Some(v);
            }
            "--watch" => opts.watch = true,
            "--watch-status" => opts.watch_status = true,
            "--watch-status-json" => {
                opts.watch_status = true;
                opts.watch_status_json = true;
            }
            "--watch-metrics" => {
                i += 1;
                if i < args.len() {
                    opts.watch_metrics = Some(args[i].clone());
                } else {
                    return Err("--watch-metrics requires a report file path".to_string());
                }
            }
            _ if arg.starts_with("--watch-metrics=") => {
                let value = arg.trim_start_matches("--watch-metrics=");
                if value.is_empty() {
                    return Err("--watch-metrics requires a non-empty report file path".to_string());
                }
                opts.watch_metrics = Some(value.to_string());
            }
            "--watch-metrics-ttl" => {
                i += 1;
                opts.watch_metrics_ttl = args
                    .get(i)
                    .ok_or_else(|| "--watch-metrics-ttl requires seconds".to_string())?
                    .parse::<u64>()
                    .map_err(|_| "--watch-metrics-ttl must be an integer".to_string())?;
            }
            _ if arg.starts_with("--watch-metrics-ttl=") => {
                opts.watch_metrics_ttl = arg
                    .trim_start_matches("--watch-metrics-ttl=")
                    .parse::<u64>()
                    .map_err(|_| "--watch-metrics-ttl must be an integer".to_string())?;
            }
            "--watch-metrics-max-bytes" => {
                i += 1;
                opts.watch_metrics_max_bytes = args
                    .get(i)
                    .ok_or_else(|| "--watch-metrics-max-bytes requires bytes".to_string())?
                    .parse::<u64>()
                    .map_err(|_| "--watch-metrics-max-bytes must be an integer".to_string())?;
            }
            _ if arg.starts_with("--watch-metrics-max-bytes=") => {
                opts.watch_metrics_max_bytes = arg
                    .trim_start_matches("--watch-metrics-max-bytes=")
                    .parse::<u64>()
                    .map_err(|_| "--watch-metrics-max-bytes must be an integer".to_string())?;
            }
            "--cache" => return Err("--cache was renamed to --cache-raw".to_string()),
            "--bypass" | "-b" => opts.force_pattern_mode = true,
            "--long" | "-l" => opts.long_format = true,
            "--sizes" => opts.sizes = true,
            "-L" | "--long-true-dirsize" => {
                opts.long_format = true;
                opts.long_extended = true;
            }
            "--info" | "-i" => return Err("--info/-i was renamed to --long/-l".to_string()),
            "--version" | "-V" => {
                println!("unearth {}", VERSION);
                std::process::exit(0);
            }
            "-h" | "--help" => {
                print!("{}", usage());
                std::process::exit(0);
            }
            "--" => {
                for x in args.iter().skip(i + 1) {
                    opts.positional.push(x.clone());
                }
                break;
            }
            _ if arg.starts_with('-') => {
                return Err(format!("Unknown option '{}'; use --help for usage", arg));
            }
            _ => opts.positional.push(arg.clone()),
        }
        i += 1;
    }

    if opts.positional.is_empty()
        && opts.index_refresh.is_none()
        && opts.index_snapshot.is_none()
        && opts.index_purge.is_none()
        && opts.recent_limit.is_none()
        && !opts.watch_status
        && !opts.watch
    {
        return Err(usage());
    }
    let maintenance_modes = [
        opts.index_refresh.is_some(),
        opts.index_snapshot.is_some(),
        opts.index_purge.is_some(),
        opts.watch,
        opts.watch_status,
    ]
    .into_iter()
    .filter(|enabled| *enabled)
    .count();
    if maintenance_modes > 1 {
        return Err(
            "--watch, --watch-status, --index-refresh, --index-snapshot, and --index-purge are mutually exclusive"
                .to_string(),
        );
    }
    if opts.watch
        && (opts.index_mode
            || opts.index_if_watched
            || opts.recent_limit.is_some()
            || opts.snapshot_cache
            || opts.snapshot_refresh)
    {
        return Err("--watch cannot be combined with search or snapshot modes".to_string());
    }
    if opts.watch_metrics.is_some() && !opts.watch {
        return Err("--watch-metrics requires --watch".to_string());
    }
    if opts.live_only
        && (opts.index_mode
            || opts.index_if_watched
            || opts.recent_limit.is_some()
            || opts.index_refresh.is_some()
            || opts.index_snapshot.is_some()
            || opts.index_purge.is_some()
            || opts.watch
            || opts.watch_status
            || opts.snapshot_cache
            || opts.snapshot_refresh)
    {
        return Err(
            "--live/--no-index cannot be combined with index, watcher, recent, or snapshot modes"
                .to_string(),
        );
    }
    if !cfg!(feature = "index")
        && (opts.index_mode
            || opts.index_if_watched
            || opts.recent_limit.is_some()
            || opts.index_refresh.is_some()
            || opts.index_snapshot.is_some()
            || opts.index_purge.is_some()
            || opts.watch
            || opts.watch_status
            || opts.snapshot_cache
            || opts.snapshot_refresh)
    {
        return Err(
            "this unearth binary was built without the index feature; use --live for filesystem traversal"
                .to_string(),
        );
    }
    if opts.force_dir && opts.force_file {
        return Err("--dir and --file are mutually exclusive".to_string());
    }
    if opts.index_binary
        && (opts.long_format
            || opts.sizes
            || opts.counts
            || opts.sort_field.is_some()
            || opts.reverse
            || opts.classify
            || opts.hyperlinks
            || opts.highlight_match
            || opts.absolute_paths
            || opts.color_when == ColorWhen::Always)
    {
        return Err("--index-binary cannot be combined with formatted output options".to_string());
    }
    Ok(opts)
}

pub(crate) fn parse_color_when(v: &str) -> Result<ColorWhen, String> {
    match v {
        "auto" => Ok(ColorWhen::Auto),
        "always" => Ok(ColorWhen::Always),
        "never" => Ok(ColorWhen::Never),
        _ => Err(format!("Unsupported --color value '{}'", v)),
    }
}
