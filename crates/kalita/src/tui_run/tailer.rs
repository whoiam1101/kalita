/*!
 * Host-side incremental `work/out/` tailer for running `bash` commands in TUI
 * mode: opens files safely via `SessionLayout::open_out_read`, preserves
 * multi-byte UTF-8 sequences split across reads, counts lines and elapsed
 * time, emits `UiEvent::CommandOutput`, and performs a guaranteed final drain
 * to EOF before `Record::End` closes the command block.
 */
use kalita_core::Ticket;
use kalita_host::SessionLayout;
use kalita_tui::UiEvent;
use std::{
    fs::File,
    io::{self, Read},
    sync::{Arc, Condvar, Mutex, mpsc},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const READ_BUF_SIZE: usize = 4096;
const OPEN_RETRY_SLICE: Duration = Duration::from_millis(10);
const POLL_IDLE_SLICE: Duration = Duration::from_millis(15);

/// Final live metrics collected by [`OutputTailer`] for `UiEvent::CommandFinished`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandTailMeta {
    pub ticket: Ticket,
    pub exit_summary: String,
    pub elapsed_ms: u64,
    pub total_lines: usize,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct TailStats {
    elapsed_ms: u64,
    total_lines: usize,
}

/// Background worker tailing one active command's `work/out/` file.
pub struct OutputTailer {
    ticket: Ticket,
    stop: Arc<(Mutex<bool>, Condvar)>,
    thread: Option<JoinHandle<TailStats>>,
}

impl OutputTailer {
    /// Start tailing `out_rel` (e.g. `out/0001.out`) for `ticket`.
    pub fn spawn(
        layout: SessionLayout,
        ticket: Ticket,
        out_rel: String,
        ui_tx: mpsc::Sender<UiEvent>,
    ) -> io::Result<Self> {
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let stop_bg = Arc::clone(&stop);
        let thread = thread::Builder::new()
            .name(format!("kalita-tail-{ticket}"))
            .spawn(move || tail_worker(&layout, ticket, &out_rel, &ui_tx, &stop_bg))?;
        Ok(Self {
            ticket,
            stop,
            thread: Some(thread),
        })
    }

    /// Signal completion, perform one final drain to EOF, join the worker thread,
    /// and return metadata for `UiEvent::CommandFinished`.
    pub fn finish(mut self, exit_summary: String) -> CommandTailMeta {
        let stats = self.stop_and_join();
        CommandTailMeta {
            ticket: self.ticket,
            exit_summary,
            elapsed_ms: stats.elapsed_ms,
            total_lines: stats.total_lines,
        }
    }

    fn stop_and_join(&mut self) -> TailStats {
        let (lock, cv) = &*self.stop;
        let mut stopped = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *stopped = true;
        cv.notify_all();
        drop(stopped);

        self.thread
            .take()
            .and_then(|handle| handle.join().ok())
            .unwrap_or_default()
    }
}

impl Drop for OutputTailer {
    fn drop(&mut self) {
        let _ = self.stop_and_join();
    }
}

fn tail_worker(
    layout: &SessionLayout,
    ticket: Ticket,
    out_rel: &str,
    ui_tx: &mpsc::Sender<UiEvent>,
    stop: &(Mutex<bool>, Condvar),
) -> TailStats {
    let started = Instant::now();
    let mut decoder = Utf8ChunkDecoder::default();
    let mut counter = LineCounter::default();

    let mut file = wait_and_open(layout, out_rel, stop);
    if file.is_none() {
        file = layout.open_out_read(out_rel).ok();
    }

    if let Some(mut f) = file {
        let mut buf = [0u8; READ_BUF_SIZE];
        loop {
            match drain_available(&mut f, &mut buf, &mut decoder, &mut counter, ticket, ui_tx) {
                DrainResult::ReadSome => {}
                DrainResult::Eof => {
                    if is_stopped(stop) {
                        break;
                    }
                    wait_slice(stop, POLL_IDLE_SLICE);
                }
                DrainResult::ChannelClosed | DrainResult::Error => break,
            }
        }
        // Final drain to EOF after stop is observed so trailing bytes are never dropped.
        let _ = drain_to_eof(&mut f, &mut buf, &mut decoder, &mut counter, ticket, ui_tx);
        let tail = decoder.finish();
        if !tail.is_empty() {
            counter.observe(&tail);
            let _ = ui_tx.send(UiEvent::CommandOutput {
                ticket,
                chunk: tail,
                truncated_bytes: 0,
            });
        }
    }

    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    TailStats {
        elapsed_ms,
        total_lines: counter.total_lines(),
    }
}

fn wait_and_open(
    layout: &SessionLayout,
    out_rel: &str,
    stop: &(Mutex<bool>, Condvar),
) -> Option<File> {
    loop {
        match layout.open_out_read(out_rel) {
            Ok(file) => return Some(file),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                if is_stopped(stop) {
                    return None;
                }
                wait_slice(stop, OPEN_RETRY_SLICE);
            }
            Err(_) => return None,
        }
    }
}

enum DrainResult {
    ReadSome,
    Eof,
    ChannelClosed,
    Error,
}

fn drain_available(
    file: &mut File,
    buf: &mut [u8],
    decoder: &mut Utf8ChunkDecoder,
    counter: &mut LineCounter,
    ticket: Ticket,
    ui_tx: &mpsc::Sender<UiEvent>,
) -> DrainResult {
    match file.read(buf) {
        Ok(0) => DrainResult::Eof,
        Ok(n) => {
            let chunk = decoder.push(&buf[..n]);
            if !chunk.is_empty() {
                counter.observe(&chunk);
                if ui_tx
                    .send(UiEvent::CommandOutput {
                        ticket,
                        chunk,
                        truncated_bytes: 0,
                    })
                    .is_err()
                {
                    return DrainResult::ChannelClosed;
                }
            }
            DrainResult::ReadSome
        }
        Err(err) if err.kind() == io::ErrorKind::Interrupted => DrainResult::ReadSome,
        Err(err) if err.kind() == io::ErrorKind::WouldBlock => DrainResult::Eof,
        Err(_) => DrainResult::Error,
    }
}

fn drain_to_eof(
    file: &mut File,
    buf: &mut [u8],
    decoder: &mut Utf8ChunkDecoder,
    counter: &mut LineCounter,
    ticket: Ticket,
    ui_tx: &mpsc::Sender<UiEvent>,
) -> bool {
    loop {
        match drain_available(file, buf, decoder, counter, ticket, ui_tx) {
            DrainResult::ReadSome => {}
            DrainResult::Eof => return true,
            DrainResult::ChannelClosed | DrainResult::Error => return false,
        }
    }
}

fn is_stopped(stop: &(Mutex<bool>, Condvar)) -> bool {
    *stop
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn wait_slice(stop: &(Mutex<bool>, Condvar), duration: Duration) {
    let guard = stop
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if !*guard {
        let _ = stop.1.wait_timeout(guard, duration);
    }
}

/// Incremental UTF-8 decoder holding up to 3 incomplete trailing bytes across reads.
#[derive(Default)]
struct Utf8ChunkDecoder {
    carry: Vec<u8>,
}

impl Utf8ChunkDecoder {
    fn push(&mut self, bytes: &[u8]) -> String {
        self.carry.extend_from_slice(bytes);
        let mut out = String::new();

        loop {
            match std::str::from_utf8(&self.carry) {
                Ok(valid) => {
                    out.push_str(valid);
                    self.carry.clear();
                    break;
                }
                Err(err) => {
                    let valid_up_to = err.valid_up_to();
                    if valid_up_to > 0
                        && let Ok(prefix) = std::str::from_utf8(&self.carry[..valid_up_to])
                    {
                        out.push_str(prefix);
                    }
                    if let Some(invalid_len) = err.error_len() {
                        out.push('\u{FFFD}');
                        self.carry.drain(..valid_up_to + invalid_len);
                    } else {
                        // Incomplete multi-byte sequence at end of chunk: retain for next read.
                        self.carry.drain(..valid_up_to);
                        break;
                    }
                }
            }
        }
        out
    }

    fn finish(&mut self) -> String {
        if self.carry.is_empty() {
            return String::new();
        }
        let remainder = String::from_utf8_lossy(&self.carry).into_owned();
        self.carry.clear();
        remainder
    }
}

#[derive(Default)]
struct LineCounter {
    newlines: usize,
    trailing_non_newline: bool,
}

impl LineCounter {
    fn observe(&mut self, chunk: &str) {
        for byte in chunk.bytes() {
            if byte == b'\n' {
                self.newlines = self.newlines.saturating_add(1);
                self.trailing_non_newline = false;
            } else {
                self.trailing_non_newline = true;
            }
        }
    }

    const fn total_lines(&self) -> usize {
        self.newlines
            .saturating_add(if self.trailing_non_newline { 1 } else { 0 })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::TempDir;

    #[test]
    fn utf8_decoder_and_line_counter_cover_splits_invalid_incomplete_and_edges() {
        let mut dec = Utf8ChunkDecoder::default();
        let text = "Привет 🚀 мир\n";
        let bytes = text.as_bytes();
        let mut out = String::new();
        for b in bytes {
            out.push_str(&dec.push(&[*b]));
        }
        out.push_str(&dec.finish());
        assert_eq!(out, text);

        // Invalid byte in middle becomes U+FFFD without dropping following valid UTF-8.
        let mut dec2 = Utf8ChunkDecoder::default();
        assert_eq!(dec2.push(&[b'a', 0xff, b'b']), "a\u{FFFD}b");

        // Trailing incomplete multi-byte UTF-8 sequence flushes as U+FFFD on finish().
        let mut dec3 = Utf8ChunkDecoder::default();
        assert_eq!(dec3.push(&"🚀".as_bytes()[..2]), "");
        assert_eq!(dec3.finish(), "\u{FFFD}");

        // LineCounter edge cases: empty, unterminated single line, trailing newline, multi-line.
        let empty = LineCounter::default();
        assert_eq!(empty.total_lines(), 0);
        let mut single = LineCounter::default();
        single.observe("no-nl");
        assert_eq!(single.total_lines(), 1);
        single.observe("\n");
        assert_eq!(single.total_lines(), 1);
        single.observe("line2\nline3");
        assert_eq!(single.total_lines(), 3);
    }

    #[test]
    fn tailer_streams_incrementally_handles_split_utf8_and_drains_eof_on_finish()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = TempDir::new()?;
        let root = std::fs::canonicalize(dir.path())?;
        let layout = SessionLayout::prepare(&root, "tail_test")?;
        let (tx, rx) = mpsc::channel();

        // Start tailer BEFORE file exists to verify open retry.
        let tailer = OutputTailer::spawn(layout.clone(), 42, "out/0001.out".to_owned(), tx)?;

        // Write prefix + first byte of a split 2-byte UTF-8 char, then wait deterministically
        // until the prefix chunk is observed before writing the remaining bytes.
        let mut file = layout.create_out_file("out/0001.out")?;
        let line1 = "ok:строка 1\n";
        let line2 = "🎉 done";
        let split_at = 4; // "ok:" (3 bytes) + 1st byte of 'с'
        file.write_all(&line1.as_bytes()[..split_at])?;
        file.flush()?;

        let mut received = String::new();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !received.contains("ok:") && Instant::now() < deadline {
            if let Ok(UiEvent::CommandOutput { ticket, chunk, .. }) =
                rx.recv_timeout(Duration::from_millis(20))
            {
                assert_eq!(ticket, 42);
                received.push_str(&chunk);
            }
        }
        assert_eq!(received, "ok:", "incomplete UTF-8 byte must be held back");

        file.write_all(&line1.as_bytes()[split_at..])?;
        file.flush()?;
        let deadline2 = Instant::now() + Duration::from_secs(2);
        while !received.contains("строка 1\n") && Instant::now() < deadline2 {
            if let Ok(UiEvent::CommandOutput { ticket, chunk, .. }) =
                rx.recv_timeout(Duration::from_millis(20))
            {
                assert_eq!(ticket, 42);
                received.push_str(&chunk);
            }
        }
        assert_eq!(received, "ok:строка 1\n");

        // Write final line right before calling finish() to verify final EOF drain.
        file.write_all(line2.as_bytes())?;
        file.flush()?;
        drop(file);

        let meta = tailer.finish("ok".to_owned());
        while let Ok(UiEvent::CommandOutput { chunk, .. }) = rx.try_recv() {
            received.push_str(&chunk);
        }

        assert_eq!(received, "ok:строка 1\n🎉 done");
        assert_eq!(meta.ticket, 42);
        assert_eq!(meta.exit_summary, "ok");
        assert_eq!(meta.total_lines, 2);
        Ok(())
    }

    #[test]
    fn tailer_stops_cleanly_on_missing_file_disconnected_channel_and_drop()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = TempDir::new()?;
        let root = std::fs::canonicalize(dir.path())?;
        let layout = SessionLayout::prepare(&root, "tail_missing")?;

        let (tx, _rx) = mpsc::channel();
        let tailer = OutputTailer::spawn(layout.clone(), 9, "out/never.out".to_owned(), tx)?;
        let meta = tailer.finish("denied".to_owned());
        assert_eq!(meta.ticket, 9);
        assert_eq!(meta.exit_summary, "denied");
        assert_eq!(meta.total_lines, 0);

        // Disconnected receiver + Drop must exit and join without blocking.
        let mut f = layout.create_out_file("out/0002.out")?;
        f.write_all(b"line\n")?;
        f.flush()?;
        let (dead_tx, dead_rx) = mpsc::channel();
        drop(dead_rx);
        let dropped_tailer = OutputTailer::spawn(layout, 10, "out/0002.out".to_owned(), dead_tx)?;
        drop(dropped_tailer);
        Ok(())
    }
}
