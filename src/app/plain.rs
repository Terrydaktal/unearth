//! Live name searches without metadata or styling. Positional searches stream;
//! --path preserves the contains-all contract of sorting before escaping.
use super::filesystem::root_prefers_single_thread;
use super::model::{Options, SearchRun, TypeFlag};
use super::presentation::{can_stream_direct, escape_terminal_text};
use super::streaming::{StreamingWriter, STREAM_FLUSH_INTERVAL};
use super::LiveScanStatus;
use crossbeam_channel::{bounded, Sender};
use fsx::scan::discovery::{adaptive_batches, Literal};
use fsx_dir::{Action, Handles, Task};
use regex::Regex;
use std::io::{self, IsTerminal, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

pub(super) fn eligible(opts: &Options, style: bool) -> bool {
    can_stream_direct(opts, style)
        && !opts.cache_output
        && !opts.respect_ignore
        && !opts.follow_links
        && opts.limit.is_none()
        && opts.timeout_dur.is_none()
        && !(opts.threads_explicit && opts.threads_override == 1)
        && !io::stdout().is_terminal()
}

// Recognize only simple anchored forms of the already validated regex.
// Anything ambiguous (including regex escapes) stays with the regex engine.
fn literal<'a>(pattern: &str, bytes: &'a mut Vec<u8>) -> Option<Literal<'a>> {
    let start = pattern.starts_with('^');
    let end = pattern.ends_with('$');
    let body = pattern.strip_prefix('^').unwrap_or(pattern);
    let body = body.strip_suffix('$').unwrap_or(body);
    let body = if start {
        body
    } else {
        body.strip_prefix(".*").unwrap_or(body)
    };
    let body = if end {
        body
    } else {
        body.strip_suffix(".*").unwrap_or(body)
    };
    let mut it = body.bytes();
    while let Some(c) = it.next() {
        if c == b'\\' && it.next() == Some(b'.') {
            bytes.push(b'.');
        } else if c.is_ascii_alphanumeric() || b" _-".contains(&c) {
            bytes.push(c);
        } else {
            return None;
        }
    }
    Some(match (start, end) {
        (true, true) => Literal::Exact(bytes),
        (true, false) => Literal::Prefix(bytes),
        (false, true) => Literal::Suffix(bytes),
        (false, false) => Literal::Contains(bytes),
    })
}

struct Query<'a> {
    regex: &'a Regex,
    simple: Option<Literal<'a>>,
    fold: bool,
    all: bool,
    sorted: bool,
    kind: Option<TypeFlag>,
    opts: &'a Options,
}

impl Query<'_> {
    fn matches(&self, name: &[u8]) -> bool {
        if self.all {
            return true;
        }
        if let Some(simple) = self.simple {
            if name.is_ascii() {
                return simple.matches(name, self.fold);
            }
        }
        self.regex.is_match(&String::from_utf8_lossy(name))
    }
}

struct Output<'a> {
    handles: Handles,
    sender: Sender<Vec<u8>>,
    first: AtomicBool,
    closed: AtomicBool,
    status: &'a LiveScanStatus,
}

struct Batch<'a> {
    output: &'a Output<'a>,
    bytes: Vec<u8>,
    last: Instant,
}

// Each scheduled stack owns one batch. Its final partial chunk must reach
// the receiver before the scan closes the channel.
impl Drop for Batch<'_> {
    fn drop(&mut self) {
        self.publish();
    }
}

impl Batch<'_> {
    fn publish(&mut self) -> bool {
        if self.bytes.is_empty() {
            return true;
        }
        if self
            .output
            .sender
            .send(std::mem::take(&mut self.bytes))
            .is_err()
        {
            self.output.closed.store(true, Ordering::Relaxed);
            return false;
        }
        self.last = Instant::now();
        true
    }

    fn directory(&mut self, q: &Query<'_>, task: &Task, children: &mut Vec<Task>) {
        let output = self.output;
        if output.closed.load(Ordering::Relaxed) {
            return;
        }
        let dir = task.path();
        let prefix = dir.to_string_lossy();
        let escaped = if q.sorted {
            std::borrow::Cow::Borrowed(prefix.as_ref())
        } else {
            escape_terminal_text(&prefix)
        };
        let mut first = !q.sorted && !output.first.load(Ordering::Relaxed);
        let mut matches = 0;
        let result = task.visit(&output.handles, children, |name, directory| {
            if !q.sorted
                && !self.bytes.is_empty()
                && self.last.elapsed() >= STREAM_FLUSH_INTERVAL
                && !self.publish()
            {
                return Action::Stop;
            }
            let bytes = name.as_bytes();
            if q.opts.visible_only && bytes.starts_with(b".") {
                return Action::Skip;
            }
            let action = if directory
                && !q.opts.no_recurse
                && !(dir.as_os_str().as_bytes() == b"/"
                    && matches!(bytes, b"proc" | b"sys" | b"dev" | b"run"))
            {
                Action::Descend
            } else {
                Action::Skip
            };
            if q.kind.is_some_and(|t| (t == TypeFlag::Dir) != directory) || !q.matches(bytes) {
                return action;
            }
            matches += 1;
            let batch = &mut self.bytes;
            let fresh = batch.is_empty();
            if fresh {
                batch.reserve(if first || matches == 1 { 256 } else { 4096 });
            }
            batch.extend_from_slice(escaped.as_bytes());
            if !prefix.is_empty() && !prefix.ends_with('/') {
                batch.push(b'/');
            }
            if bytes.iter().all(|&b| (b' '..=b'~').contains(&b)) {
                batch.extend_from_slice(bytes);
            } else if q.sorted {
                batch.extend_from_slice(name.to_string_lossy().as_bytes());
            } else {
                batch.extend_from_slice(escape_terminal_text(&name.to_string_lossy()).as_bytes());
            }
            if directory {
                batch.push(b'/');
            }
            batch.push(if q.sorted { 0 } else { b'\n' });
            let immediate =
                std::mem::take(&mut first) && !output.first.swap(true, Ordering::Relaxed);
            let due = immediate
                || batch.len() >= 64 * 1024
                || (fresh && !q.sorted && self.last.elapsed() >= STREAM_FLUSH_INTERVAL);
            if due && !self.publish() {
                return Action::Stop;
            }
            action
        });
        if result.is_err() {
            output.status.record_error();
        }
        // Do not hide an isolated hit behind a potentially slow open of a sibling.
        if !q.sorted && matches <= 1 {
            self.publish();
        }
    }
}

pub(super) fn search(
    opts: &Options,
    root: PathBuf,
    re: &Regex,
    kind: Option<TypeFlag>,
    sorted: bool,
) -> Result<SearchRun, String> {
    // A leading/trailing .* adjacent to an unanchored literal can match zero
    // characters. Keep anchors on the opposite side and preserve escaped dots.
    let mut bytes = Vec::new();
    let q = Query {
        regex: re,
        simple: literal(re.as_str(), &mut bytes),
        all: re.as_str() == ".*" || (!sorted && re.as_str() == "^.*$"),
        fold: !opts.case_sensitive,
        sorted,
        kind,
        opts,
    };
    let status = LiveScanStatus::default();
    let threads = if opts.threads_explicit {
        opts.threads_override
    } else {
        std::thread::available_parallelism().map_or(1, usize::from).min(12)
    };
    let threads = threads.min((fsx_dir::descriptor_limit().saturating_sub(16) / 4).max(1));
    let (sender, rx) = bounded(64);
    let output = Output {
        handles: Handles::for_workers(threads),
        sender,
        first: AtomicBool::new(false),
        closed: AtomicBool::new(false),
        status: &status,
    };
    std::thread::scope(|scope| -> io::Result<()> {
        let scan = scope.spawn(move || {
            adaptive_batches(
                Task::root(root),
                threads,
                |d| !opts.threads_explicit && root_prefers_single_thread(d.path()),
                || {
                    let mut batch = Batch {
                        output: &output,
                        bytes: Vec::new(),
                        last: Instant::now(),
                    };
                    let query = &q;
                    move |dir, children| batch.directory(query, dir, children)
                },
            )
        });
        let mut writer = StreamingWriter::new(128 * 1024, io::stdout().lock());
        let mut chunks = Vec::new();
        let receiver = rx;
        while let Some(batch) = writer.next_batch(&receiver)? {
            if sorted {
                chunks.push(String::from_utf8(batch).expect("lossy paths are UTF-8"));
            } else {
                writer.write_all(&batch)?;
                writer.finish_row()?;
                writer.flush_if_due()?;
            }
        }
        if sorted {
            let pool = scan.join().unwrap();
            let mut rows: Vec<_> = chunks
                .iter()
                .flat_map(|b| b.split_terminator('\0'))
                .collect();
            if let Some(pool) = pool.filter(|_| rows.len() > 8192) {
                use rayon::prelude::*;
                pool.install(|| rows.par_sort_unstable());
            } else {
                rows.sort_unstable();
            }
            for path in rows {
                writer.write_all(escape_terminal_text(path).as_bytes())?;
                writer.write_all(b"\n")?;
            }
        }
        writer.flush()
    })
    .map_err(|e| e.to_string())?;
    Ok(SearchRun {
        lines: Vec::new(),
        timed_out: false,
        incomplete: status.is_incomplete(),
    })
}
