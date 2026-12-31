use super::*;

#[derive(Default)]
pub(super) struct MetricsCounters {
    pub(super) raw_events: AtomicU64,
    pub(super) coalesced_events: AtomicU64,
    pub(super) batches: AtomicU64,
    pub(super) upserts: AtomicU64,
    pub(super) removes: AtomicU64,
    pub(super) moves: AtomicU64,
    pub(super) reconciles: AtomicU64,
    pub(super) overflows: AtomicU64,
    pub(super) refreshes: AtomicU64,
    pub(super) refresh_nanos: AtomicU64,
    pub(super) subtree_scans: AtomicU64,
    pub(super) subtree_scan_nanos: AtomicU64,
    pub(super) db_transactions: AtomicU64,
    pub(super) db_nanos: AtomicU64,
    pub(super) queue_high_water: AtomicU64,
    pub(super) batch_high_water: AtomicU64,
    pub(super) cache_high_water: AtomicU64,
}

#[derive(Clone, Copy, Default)]
struct MetricsSnapshot {
    pub(super) raw_events: u64,
    pub(super) coalesced_events: u64,
    pub(super) batches: u64,
    pub(super) upserts: u64,
    pub(super) removes: u64,
    pub(super) moves: u64,
    pub(super) reconciles: u64,
    pub(super) overflows: u64,
    pub(super) refreshes: u64,
    pub(super) refresh_nanos: u64,
    pub(super) subtree_scans: u64,
    pub(super) subtree_scan_nanos: u64,
    pub(super) db_transactions: u64,
    pub(super) db_nanos: u64,
    pub(super) queue_high_water: u64,
    pub(super) batch_high_water: u64,
    pub(super) cache_high_water: u64,
}

impl MetricsCounters {
    fn snapshot(&self) -> MetricsSnapshot {
        MetricsSnapshot {
            raw_events: self.raw_events.load(Ordering::Relaxed),
            coalesced_events: self.coalesced_events.load(Ordering::Relaxed),
            batches: self.batches.load(Ordering::Relaxed),
            upserts: self.upserts.load(Ordering::Relaxed),
            removes: self.removes.load(Ordering::Relaxed),
            moves: self.moves.load(Ordering::Relaxed),
            reconciles: self.reconciles.load(Ordering::Relaxed),
            overflows: self.overflows.load(Ordering::Relaxed),
            refreshes: self.refreshes.load(Ordering::Relaxed),
            refresh_nanos: self.refresh_nanos.load(Ordering::Relaxed),
            subtree_scans: self.subtree_scans.load(Ordering::Relaxed),
            subtree_scan_nanos: self.subtree_scan_nanos.load(Ordering::Relaxed),
            db_transactions: self.db_transactions.load(Ordering::Relaxed),
            db_nanos: self.db_nanos.load(Ordering::Relaxed),
            queue_high_water: self.queue_high_water.load(Ordering::Relaxed),
            batch_high_water: self.batch_high_water.load(Ordering::Relaxed),
            cache_high_water: self.cache_high_water.load(Ordering::Relaxed),
        }
    }
}

#[derive(Clone, Copy, Default)]
struct ProcessSample {
    pub(super) rss_bytes: u64,
    pub(super) vm_bytes: u64,
    pub(super) threads: u64,
    pub(super) cpu_user_nanos: u64,
    pub(super) cpu_system_nanos: u64,
}

#[cfg(target_os = "linux")]
fn read_process_sample() -> ProcessSample {
    let status = fs::read_to_string("/proc/self/status").unwrap_or_default();
    let value = |key: &str, multiplier: u64| {
        status
            .lines()
            .find_map(|line| {
                line.strip_prefix(key)
                    .and_then(|rest| rest.split_whitespace().next())
                    .and_then(|raw| raw.parse::<u64>().ok())
                    .map(|value| value.saturating_mul(multiplier))
            })
            .unwrap_or(0)
    };
    let mut usage = unsafe { std::mem::zeroed::<libc::rusage>() };
    let (cpu_user_nanos, cpu_system_nanos) =
        if unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) } == 0 {
            (
                timeval_to_nanos(usage.ru_utime),
                timeval_to_nanos(usage.ru_stime),
            )
        } else {
            (0, 0)
        };
    ProcessSample {
        rss_bytes: value("VmRSS:", 1024),
        vm_bytes: value("VmSize:", 1024),
        threads: value("Threads:", 1),
        cpu_user_nanos,
        cpu_system_nanos,
    }
}

#[cfg(not(target_os = "linux"))]
fn read_process_sample() -> ProcessSample {
    ProcessSample::default()
}

#[cfg(target_os = "linux")]
fn timeval_to_nanos(value: libc::timeval) -> u64 {
    let seconds = u64::try_from(value.tv_sec).unwrap_or(0);
    let micros = u64::try_from(value.tv_usec).unwrap_or(0);
    seconds
        .saturating_mul(1_000_000_000)
        .saturating_add(micros.saturating_mul(1_000))
}

pub(super) struct MetricsLogger {
    pub(super) stop: Arc<AtomicBool>,
    pub(super) handle: Option<thread::JoinHandle<()>>,
}

impl MetricsLogger {
    pub(super) fn start(
        path: &Path,
        counters: Arc<MetricsCounters>,
        ttl: Duration,
        max_bytes: u64,
    ) -> Result<Self, String> {
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent).map_err(|error| {
                format!(
                    "cannot create metrics report directory '{}': {error}",
                    parent.display()
                )
            })?;
        }
        let file = File::create(path).map_err(|error| {
            format!("cannot create metrics report '{}': {error}", path.display())
        })?;
        let mut writer = BufWriter::new(file);
        writeln!(
            writer,
            "timestamp_ms\telapsed_ms\tpid\trss_bytes\tvm_bytes\tthreads\tcpu_user_ms\tcpu_system_ms\tcpu_total_ms\tcpu_percent\traw_events\tcoalesced_events\tbatches\tupserts\tremoves\tmoves\treconciles\toverflows\trefreshes\trefresh_ms\tsubtree_scans\tsubtree_scan_ms\tdb_transactions\tdb_ms\tqueue_high_water\tbatch_high_water\tcache_high_water"
        )
        .map_err(|error| format!("cannot write metrics report header: {error}"))?;
        writer
            .flush()
            .map_err(|error| format!("cannot flush metrics report header: {error}"))?;
        let header_bytes = writer
            .get_ref()
            .metadata()
            .map_err(|error| format!("cannot inspect metrics report size: {error}"))?
            .len();
        if max_bytes == 0 || header_bytes > max_bytes {
            return Err("metrics report byte limit is smaller than its header".to_string());
        }

        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let pid = std::process::id();
        let started = Instant::now();
        let handle = thread::Builder::new()
            .name("unearth-metrics".to_string())
            .spawn(move || {
                let mut writer = writer;
                let mut previous = None;
                let mut last_written = Instant::now();
                let sample = read_process_sample();
                if let Err(error) = write_metrics_row(
                    &mut writer,
                    started,
                    last_written,
                    previous,
                    sample,
                    pid,
                    &counters,
                ) {
                    eprintln!("unearth: metrics report write failed: {error}");
                    return;
                }
                previous = Some((last_written, sample));
                let _ = writer.flush();

                while !thread_stop.load(Ordering::Relaxed) {
                    thread::sleep(Duration::from_secs(1));
                    if started.elapsed() >= ttl {
                        break;
                    }
                    let now = Instant::now();
                    let sample = read_process_sample();
                    if let Err(error) = write_metrics_row(
                        &mut writer,
                        started,
                        now,
                        previous,
                        sample,
                        pid,
                        &counters,
                    ) {
                        eprintln!("unearth: metrics report write failed: {error}");
                        break;
                    }
                    let _ = writer.flush();
                    if writer
                        .get_ref()
                        .metadata()
                        .map(|metadata| metadata.len() >= max_bytes)
                        .unwrap_or(true)
                    {
                        break;
                    }
                    previous = Some((now, sample));
                    last_written = now;
                }

                let now = Instant::now();
                if now.duration_since(last_written) >= Duration::from_millis(100) {
                    let sample = read_process_sample();
                    if write_metrics_row(
                        &mut writer,
                        started,
                        now,
                        previous,
                        sample,
                        pid,
                        &counters,
                    )
                    .is_ok()
                    {
                        let _ = writer.flush();
                    }
                }
            })
            .map_err(|error| format!("cannot start metrics sampler: {error}"))?;
        Ok(Self {
            stop,
            handle: Some(handle),
        })
    }
}

impl Drop for MetricsLogger {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn write_metrics_row(
    writer: &mut BufWriter<File>,
    started: Instant,
    at: Instant,
    previous: Option<(Instant, ProcessSample)>,
    sample: ProcessSample,
    pid: u32,
    counters: &MetricsCounters,
) -> io::Result<()> {
    let elapsed = at.duration_since(started);
    let cpu_total_nanos = sample
        .cpu_user_nanos
        .saturating_add(sample.cpu_system_nanos);
    let cpu_percent = previous
        .and_then(|(previous_at, previous_sample)| {
            let wall_nanos = at.duration_since(previous_at).as_nanos();
            if wall_nanos == 0 {
                return None;
            }
            let previous_cpu = previous_sample
                .cpu_user_nanos
                .saturating_add(previous_sample.cpu_system_nanos);
            Some((cpu_total_nanos.saturating_sub(previous_cpu) as f64 / wall_nanos as f64) * 100.0)
        })
        .unwrap_or(0.0);
    let timestamp_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_millis())
        .unwrap_or_default();
    let metrics = counters.snapshot();
    writeln!(
        writer,
        "{}\t{}\t{}\t{}\t{}\t{}\t{:.3}\t{:.3}\t{:.3}\t{:.3}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{:.3}\t{}\t{:.3}\t{}\t{:.3}\t{}\t{}\t{}",
        timestamp_ms,
        elapsed.as_millis(),
        pid,
        sample.rss_bytes,
        sample.vm_bytes,
        sample.threads,
        sample.cpu_user_nanos as f64 / 1_000_000.0,
        sample.cpu_system_nanos as f64 / 1_000_000.0,
        cpu_total_nanos as f64 / 1_000_000.0,
        cpu_percent,
        metrics.raw_events,
        metrics.coalesced_events,
        metrics.batches,
        metrics.upserts,
        metrics.removes,
        metrics.moves,
        metrics.reconciles,
        metrics.overflows,
        metrics.refreshes,
        metrics.refresh_nanos as f64 / 1_000_000.0,
        metrics.subtree_scans,
        metrics.subtree_scan_nanos as f64 / 1_000_000.0,
        metrics.db_transactions,
        metrics.db_nanos as f64 / 1_000_000.0,
        metrics.queue_high_water,
        metrics.batch_high_water,
        metrics.cache_high_water,
    )
}

fn add_elapsed(counter: &AtomicU64, started: Instant) {
    counter.fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
}

pub(super) fn metric_add(counter: Option<&AtomicU64>, amount: u64) {
    if let Some(counter) = counter {
        counter.fetch_add(amount, Ordering::Relaxed);
    }
}

pub(super) fn metric_elapsed(counter: Option<&AtomicU64>, started: Instant) {
    if let Some(counter) = counter {
        add_elapsed(counter, started);
    }
}

pub(super) fn metric_max(counter: Option<&AtomicU64>, value: u64) {
    let Some(counter) = counter else {
        return;
    };
    let mut current = counter.load(Ordering::Relaxed);
    while value > current {
        match counter.compare_exchange_weak(current, value, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => break,
            Err(observed) => current = observed,
        }
    }
}
