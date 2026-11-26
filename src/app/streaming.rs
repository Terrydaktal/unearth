//! Low-latency output without flushing every row or waking an idle search.

use crossbeam_channel::{Receiver, RecvTimeoutError};
use std::io::{self, BufWriter, Write};
use std::time::{Duration, Instant};

pub(super) const STREAM_FLUSH_INTERVAL: Duration = Duration::from_millis(50);

pub(super) struct StreamingWriter<W: Write> {
    output: BufWriter<W>,
    first_row: bool,
    last_flush: Instant,
}

impl<W: Write> StreamingWriter<W> {
    pub(super) fn new(capacity: usize, output: W) -> Self {
        Self {
            output: BufWriter::with_capacity(capacity, output),
            first_row: true,
            last_flush: Instant::now(),
        }
    }

    /// Publish the first complete row immediately; later rows remain batched.
    pub(super) fn finish_row(&mut self) -> io::Result<()> {
        if self.first_row {
            self.first_row = false;
            self.flush_pending()?;
        }
        Ok(())
    }

    pub(super) fn flush_pending(&mut self) -> io::Result<()> {
        if !self.output.buffer().is_empty() {
            self.flush()?;
        }
        Ok(())
    }

    pub(super) fn flush_if_due(&mut self) -> io::Result<()> {
        if self.flush_wait().is_some_and(|wait| wait.is_zero()) {
            self.flush_pending()?;
        }
        Ok(())
    }

    fn flush_wait(&self) -> Option<Duration> {
        (!self.output.buffer().is_empty())
            .then(|| STREAM_FLUSH_INTERVAL.saturating_sub(self.last_flush.elapsed()))
    }

    /// A pending row gets a deadline even if the walker finds nothing else.
    /// With no pending bytes, block normally: no timer thread or idle polling.
    pub(super) fn next_batch<T>(&mut self, receiver: &Receiver<T>) -> io::Result<Option<T>> {
        loop {
            let Some(wait) = self.flush_wait() else {
                return Ok(receiver.recv().ok());
            };
            match receiver.recv_timeout(wait) {
                Ok(batch) => return Ok(Some(batch)),
                Err(RecvTimeoutError::Timeout) => self.flush_pending()?,
                Err(RecvTimeoutError::Disconnected) => {
                    self.flush_pending()?;
                    return Ok(None);
                }
            }
        }
    }
}

impl<W: Write> Write for StreamingWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.output.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.output.flush()?;
        self.last_flush = Instant::now();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossbeam_channel::{bounded, unbounded, Sender};

    #[derive(Default)]
    struct RecordingWriter {
        bytes: Vec<u8>,
        flushes: usize,
    }

    impl Write for RecordingWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.bytes.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            self.flushes += 1;
            Ok(())
        }
    }

    #[test]
    fn first_row_is_immediate_and_later_rows_are_batched() {
        let mut output = StreamingWriter::new(1024, RecordingWriter::default());
        assert!(output.flush_wait().is_none());
        writeln!(output, "first").unwrap();
        output.finish_row().unwrap();
        assert_eq!(output.output.get_ref().bytes, b"first\n");
        assert_eq!(output.output.get_ref().flushes, 1);
        for _ in 0..10 {
            writeln!(output, "later").unwrap();
            output.finish_row().unwrap();
        }
        assert_eq!(output.output.get_ref().bytes, b"first\n");
        assert_eq!(output.output.get_ref().flushes, 1);
        output.last_flush = Instant::now() - STREAM_FLUSH_INTERVAL;
        output.flush_if_due().unwrap();
        assert_eq!(output.output.get_ref().flushes, 2);
        assert_eq!(output.output.get_ref().bytes.len(), 6 + 10 * 6);
        assert!(output.flush_wait().is_none());
    }

    struct NotifyingWriter(Sender<Vec<u8>>);

    impl Write for NotifyingWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.send(bytes.to_vec()).unwrap();
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn idle_producer_does_not_hold_a_later_sparse_row_until_completion() {
        let (written, observed) = unbounded();
        let (send_batch, batches) = bounded(1);
        std::thread::scope(|scope| {
            // Close the producer on an assertion failure before scope joins.
            let send_batch = send_batch;
            let worker = scope.spawn(move || {
                let mut output = StreamingWriter::new(1024, NotifyingWriter(written));
                writeln!(output, "first").unwrap();
                output.finish_row().unwrap();
                writeln!(output, "second").unwrap();
                output.finish_row().unwrap();
                assert_eq!(output.next_batch(&batches).unwrap(), Some(42));
            });
            assert_eq!(
                observed.recv_timeout(Duration::from_secs(2)).unwrap(),
                b"first\n"
            );
            // No additional batch or channel closure triggers this publication.
            assert_eq!(
                observed.recv_timeout(Duration::from_secs(2)).unwrap(),
                b"second\n"
            );
            send_batch.send(42).unwrap();
            worker.join().unwrap();
        });
    }

    #[test]
    fn disconnected_producer_flushes_pending_output() {
        let mut output = StreamingWriter::new(1024, RecordingWriter::default());
        writeln!(output, "first").unwrap();
        output.finish_row().unwrap();
        writeln!(output, "second").unwrap();
        let (sender, receiver) = bounded::<()>(1);
        drop(sender);
        assert!(output.next_batch(&receiver).unwrap().is_none());
        assert_eq!(output.output.get_ref().bytes, b"first\nsecond\n");
    }

    #[test]
    fn flush_errors_are_not_hidden_by_a_wait_for_the_next_batch() {
        struct BrokenWriter;
        impl Write for BrokenWriter {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut output = StreamingWriter::new(1024, BrokenWriter);
        writeln!(output, "pending").unwrap();
        output.last_flush = Instant::now() - STREAM_FLUSH_INTERVAL;
        let (_sender, receiver) = bounded::<()>(1);
        assert_eq!(
            output.next_batch(&receiver).unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );
    }
}
