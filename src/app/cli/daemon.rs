use super::*;

#[cfg(feature = "watcher")]
pub(crate) fn run_watch(opts: &Options) -> ExitCode {
    match watcher::run(opts) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{}", error);
            ExitCode::from(1)
        }
    }
}

#[cfg(not(feature = "watcher"))]
pub(crate) fn run_compat_watch() -> ExitCode {
    let args = env::args_os().skip(1).collect::<Vec<_>>();
    let daemon = env::var_os("FSX_DAEMON_BIN").unwrap_or_else(|| "fsxd".into());
    match Command::new(&daemon).args(&args).status() {
        Ok(status) => ExitCode::from(status.code().unwrap_or(1).clamp(0, 255) as u8),
        Err(error) if error.kind() == io::ErrorKind::NotFound && daemon != "unearthd" => {
            match Command::new("unearthd").args(&args).status() {
                Ok(status) => ExitCode::from(status.code().unwrap_or(1).clamp(0, 255) as u8),
                Err(fallback_error) => {
                    eprintln!(
                        "unearth: cannot start fsxd or compatibility unearthd: {}",
                        fallback_error
                    );
                    ExitCode::from(1)
                }
            }
        }
        Err(error) => {
            eprintln!("unearth: cannot start fsxd: {}", error);
            ExitCode::from(1)
        }
    }
}

#[cfg(not(feature = "watcher"))]
pub(crate) fn run_watch(_opts: &Options) -> ExitCode {
    run_compat_watch()
}

pub(crate) fn daemon_usage() -> &'static str {
    "fsx live filesystem index daemon\n\nUsage:\n  fsxd [--threads N] [--watch-metrics FILE] [--watch-metrics-ttl N] [--watch-metrics-max-bytes N] ROOT ...\n\nOptions:\n  --threads N             Metadata workers (default: 1 on HDD, otherwise 8)\n  --watch-metrics FILE   Write one-second resource metrics to FILE\n  --watch-metrics-ttl N  Stop metrics collection after N seconds (default: 300)\n  --watch-metrics-max-bytes N  Stop metrics collection after N bytes (default: 16777216)\n  --help                 Show this help\n  --version              Show the version\n  --build-info           Print machine-readable build identity\n\nThe daemon owns the shared fsx SQLite index and stays in the foreground. Run\nit under systemd or another supervisor for automatic restart. unearthd is\nretained as a compatibility entry point.\n"
}

pub(crate) fn fsxd_main(package: &'static str, version: &'static str) -> ExitCode {
    let raw_args: Vec<OsString> = env::args_os().skip(1).collect();
    if raw_args
        .iter()
        .any(|arg| arg == OsStr::new("--help") || arg == OsStr::new("-h"))
    {
        print!("{}", daemon_usage());
        return ExitCode::SUCCESS;
    }
    if raw_args
        .iter()
        .any(|arg| arg == OsStr::new("--version") || arg == OsStr::new("-V"))
    {
        println!("fsxd {}", VERSION);
        return ExitCode::SUCCESS;
    }
    if raw_args.iter().any(|arg| arg == OsStr::new("--build-info")) {
        fsx::build_info::print_json(crate::app_build_info(package, version));
        return ExitCode::SUCCESS;
    }
    let mut arguments = Vec::with_capacity(raw_args.len() + 1);
    arguments.push(OsString::from("--watch"));
    arguments.extend(raw_args);
    let mut opts = match parse_args_from(
        arguments
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned()),
    ) {
        Ok(opts) => opts,
        Err(error) => {
            if !error.is_empty() {
                eprintln!("{}", error);
            }
            return ExitCode::from(2);
        }
    };
    if let Ok((path_override_os, positional_os)) = raw_operands(&arguments) {
        opts.path_override_os = path_override_os;
        opts.positional_os = positional_os;
    }
    opts.watch_metrics_os = raw_option_value(&arguments, "--watch-metrics");
    run_fsxd(&opts)
}

#[cfg(feature = "watcher")]
pub(crate) fn run_fsxd(opts: &Options) -> ExitCode {
    match watcher::run(opts) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{}", error);
            ExitCode::from(1)
        }
    }
}

#[cfg(not(feature = "watcher"))]
pub(crate) fn run_fsxd(_opts: &Options) -> ExitCode {
    eprintln!("fsxd was built without the watcher feature");
    ExitCode::from(1)
}
