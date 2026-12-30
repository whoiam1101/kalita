/*!
 * Durable append-only `journal.jsonl` WAL with single-process `flock` locking,
 * chained SHA-256 batch checksums over raw on-disk record bytes, bounded line
 * reads, torn trailing-line truncation, and exact 1-based line corruption
 * reporting.
 */
use crate::layout::SessionLayout;
use kalita_core::Record;
use rustix::{
    fd::{AsFd, BorrowedFd, OwnedFd},
    fs::{FileType, FlockOperation, Mode, OFlags, fchmod, flock, fstat, fsync, ftruncate, openat},
    io::{Errno, retry_on_intr},
};
use sha2::{Digest, Sha256};
use std::{
    error::Error,
    fmt,
    fs::File,
    io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write},
};

const LOCK_FILE: &str = "session.lock";
const JOURNAL_FILE: &str = "journal.jsonl";
const GENESIS_HASH: &str = "0000000000000000000000000000000000000000000000000000000000000000";
const HASH_HEX_LEN: usize = 64;
const PREFIX_PREV: &str = r#"{"prev":""#;
const MID_HASH: &str = r#"","hash":""#;
const MID_RECORDS: &str = r#"","records":"#;
const MAX_JOURNAL_LINE_BYTES: usize = 64 * 1024 * 1024;

/// Errors returned while acquiring the session lock, replaying, or appending to `journal.jsonl`.
#[derive(Debug)]
pub enum JournalError {
    /// Another process or open `Journal` handle already holds `session.lock`.
    Locked,
    /// A line in `journal.jsonl` failed size, framing, checksum, or schema validation.
    Corrupt { line: usize, reason: String },
    /// Underlying filesystem or I/O failure.
    Io(io::Error),
}

impl fmt::Display for JournalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Locked => write!(f, "session is already locked by another process"),
            Self::Corrupt { line, reason } => {
                write!(f, "corrupt journal.jsonl at line {line}: {reason}")
            }
            Self::Io(err) => write!(f, "journal I/O error: {err}"),
        }
    }
}

impl Error for JournalError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Locked | Self::Corrupt { .. } => None,
        }
    }
}

impl From<io::Error> for JournalError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

/// Exclusive advisory `flock` on `sessions/<id>/session.lock`.
///
/// Kept inside `Journal` so the WAL cannot be opened or written without holding the lock.
/// Dropping the owned descriptor (or killing the process with `SIGKILL`) releases the lock.
struct SessionLock {
    _fd: OwnedFd,
}

impl SessionLock {
    fn acquire(session_fd: BorrowedFd<'_>) -> Result<Self, JournalError> {
        let (fd, _) = open_regular_rw_0600(session_fd, LOCK_FILE)?;
        match retry_on_intr(|| flock(fd.as_fd(), FlockOperation::NonBlockingLockExclusive)) {
            Ok(()) => Ok(Self { _fd: fd }),
            Err(err) if err == Errno::WOULDBLOCK || err == Errno::AGAIN => {
                Err(JournalError::Locked)
            }
            Err(err) => Err(JournalError::Io(err.into())),
        }
    }
}

/// Result of opening and replaying a session's `journal.jsonl`.
pub struct OpenedJournal {
    pub journal: Journal,
    pub records: Vec<Record>,
    pub truncated_tail: bool,
}

/// Locked, append-only handle to `sessions/<id>/journal.jsonl`.
pub struct Journal {
    _lock: SessionLock,
    file: File,
    last_hash: String,
    valid_end: u64,
    line_count: usize,
}

impl Journal {
    /// Acquire `session.lock`, open `journal.jsonl` without following symlinks,
    /// validate every newline-terminated batch line, and truncate any torn trailing line.
    pub fn open(layout: &SessionLayout) -> Result<OpenedJournal, JournalError> {
        let session_fd = layout.open_session_dir()?;
        let lock = SessionLock::acquire(session_fd.as_fd())?;
        let (journal_fd, is_empty) = open_regular_rw_0600(session_fd.as_fd(), JOURNAL_FILE)?;

        if is_empty {
            // Persist newly created directory entries (`session.lock` and `journal.jsonl`).
            retry_on_intr(|| fsync(session_fd.as_fd())).map_err(io::Error::from)?;
        }

        let file = File::from(journal_fd);
        let replay = replay_journal_with_limit(&file, MAX_JOURNAL_LINE_BYTES)?;

        if replay.truncated_tail {
            retry_on_intr(|| ftruncate(file.as_fd(), replay.valid_end)).map_err(io::Error::from)?;
            file.sync_data()?;
        }

        let journal = Self {
            _lock: lock,
            file,
            last_hash: replay.last_hash,
            valid_end: replay.valid_end,
            line_count: replay.line_count,
        };

        Ok(OpenedJournal {
            journal,
            records: replay.records,
            truncated_tail: replay.truncated_tail,
        })
    }

    /// Append a non-empty batch of records as one newline-terminated JSON line with a chained
    /// SHA-256 checksum, syncing data before advancing in-memory state.
    pub fn append(&mut self, records: &[Record]) -> Result<(), JournalError> {
        self.append_with_limit(records, MAX_JOURNAL_LINE_BYTES)
    }

    fn append_with_limit(
        &mut self,
        records: &[Record],
        max_line_bytes: usize,
    ) -> Result<(), JournalError> {
        if records.is_empty() {
            return Ok(());
        }

        let canonical = serde_json::to_string(records)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        let hash = compute_batch_hash(&self.last_hash, &canonical);

        // Build the complete line in one buffer so it is written in a single `write_all` call.
        let mut buf = Vec::with_capacity(canonical.len() + 170);
        buf.extend_from_slice(PREFIX_PREV.as_bytes());
        buf.extend_from_slice(self.last_hash.as_bytes());
        buf.extend_from_slice(MID_HASH.as_bytes());
        buf.extend_from_slice(hash.as_bytes());
        buf.extend_from_slice(MID_RECORDS.as_bytes());
        buf.extend_from_slice(canonical.as_bytes());
        buf.extend_from_slice(b"}\n");

        if buf.len() > max_line_bytes {
            return Err(JournalError::Io(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "journal line of {} bytes exceeds maximum size of {max_line_bytes} bytes",
                    buf.len()
                ),
            )));
        }

        self.file.seek(SeekFrom::Start(self.valid_end))?;
        if let Err(err) = self
            .file
            .write_all(&buf)
            .and_then(|()| self.file.sync_data())
        {
            let _ = retry_on_intr(|| ftruncate(self.file.as_fd(), self.valid_end));
            return Err(err.into());
        }

        self.last_hash = hash;
        self.valid_end += buf.len() as u64;
        self.line_count += 1;
        Ok(())
    }

    #[must_use]
    pub fn last_hash(&self) -> &str {
        &self.last_hash
    }

    #[must_use]
    pub fn line_count(&self) -> usize {
        self.line_count
    }
}

struct ReplayState {
    records: Vec<Record>,
    last_hash: String,
    valid_end: u64,
    line_count: usize,
    truncated_tail: bool,
}

fn replay_journal_with_limit(
    file: &File,
    max_line_bytes: usize,
) -> Result<ReplayState, JournalError> {
    let mut reader = BufReader::new(file);
    let mut line_buf = Vec::new();
    let mut line_no: usize = 0;
    let mut valid_end: u64 = 0;
    let mut line_count: usize = 0;
    let mut last_hash = GENESIS_HASH.to_owned();
    let mut records = Vec::new();
    let mut truncated_tail = false;

    loop {
        line_buf.clear();
        let cap = (max_line_bytes as u64).saturating_add(1);
        let read = (&mut reader).take(cap).read_until(b'\n', &mut line_buf)?;
        if read == 0 {
            break;
        }
        line_no += 1;

        // Fail closed on oversized lines before torn-tail handling to prevent OOM or silent truncation.
        if line_buf.len() > max_line_bytes {
            return Err(corrupt(
                line_no,
                format!("line exceeds maximum size of {max_line_bytes} bytes"),
            ));
        }

        if !line_buf.ends_with(b"\n") {
            // Trailing bytes without '\n' represent an incomplete write interrupted by crash.
            truncated_tail = true;
            break;
        }

        let (batch_hash, batch_records) =
            validate_line(&line_buf[..line_buf.len() - 1], line_no, &last_hash)?;
        last_hash = batch_hash;
        valid_end += read as u64;
        line_count += 1;
        records.extend(batch_records);
    }

    Ok(ReplayState {
        records,
        last_hash,
        valid_end,
        line_count,
        truncated_tail,
    })
}

fn corrupt(line: usize, reason: impl Into<String>) -> JournalError {
    JournalError::Corrupt {
        line,
        reason: reason.into(),
    }
}

fn is_lower_hex_64(s: &str) -> bool {
    s.len() == HASH_HEX_LEN
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn parse_envelope(text: &str, line: usize) -> Result<(&str, &str, &str), JournalError> {
    let rest = text
        .strip_prefix(PREFIX_PREV)
        .ok_or_else(|| corrupt(line, "invalid journal envelope prefix"))?;
    if rest.len() < HASH_HEX_LEN || !rest.is_char_boundary(HASH_HEX_LEN) {
        return Err(corrupt(line, "invalid prev hash field"));
    }
    let (prev, rest) = rest.split_at(HASH_HEX_LEN);
    if !is_lower_hex_64(prev) {
        return Err(corrupt(
            line,
            "prev hash is not 64 lowercase hex characters",
        ));
    }

    let rest = rest
        .strip_prefix(MID_HASH)
        .ok_or_else(|| corrupt(line, "invalid hash field delimiter"))?;
    if rest.len() < HASH_HEX_LEN || !rest.is_char_boundary(HASH_HEX_LEN) {
        return Err(corrupt(line, "invalid hash field"));
    }
    let (hash, rest) = rest.split_at(HASH_HEX_LEN);
    if !is_lower_hex_64(hash) {
        return Err(corrupt(
            line,
            "checksum hash is not 64 lowercase hex characters",
        ));
    }

    let rest = rest
        .strip_prefix(MID_RECORDS)
        .ok_or_else(|| corrupt(line, "invalid records field delimiter"))?;
    let raw_records = rest
        .strip_suffix('}')
        .ok_or_else(|| corrupt(line, "missing closing envelope brace"))?;
    if !raw_records.starts_with('[') || !raw_records.ends_with(']') {
        return Err(corrupt(line, "records field is not a JSON array"));
    }

    Ok((prev, hash, raw_records))
}

fn validate_line(
    payload: &[u8],
    line: usize,
    expected_prev: &str,
) -> Result<(String, Vec<Record>), JournalError> {
    if payload.is_empty() {
        return Err(corrupt(line, "empty line"));
    }

    let text = std::str::from_utf8(payload)
        .map_err(|err| corrupt(line, format!("invalid UTF-8: {err}")))?;

    let (prev, hash, raw_records) = parse_envelope(text, line)?;

    if prev != expected_prev {
        return Err(corrupt(
            line,
            format!("prev hash mismatch: expected {expected_prev}, found {prev}"),
        ));
    }

    // Hash the exact raw on-disk records bytes before deserializing so any byte-level tampering
    // (whitespace, escape rewrites, numeric spelling, or duplicate keys) is caught immediately.
    let expected_hash = compute_batch_hash(prev, raw_records);
    if hash != expected_hash {
        return Err(corrupt(
            line,
            format!("checksum mismatch: expected {expected_hash}, found {hash}"),
        ));
    }

    let records: Vec<Record> = serde_json::from_str(raw_records)
        .map_err(|err| corrupt(line, format!("invalid JSON: {err}")))?;
    if records.is_empty() {
        return Err(corrupt(line, "empty records array"));
    }

    Ok((hash.to_owned(), records))
}

fn open_regular_rw_0600(dir: BorrowedFd<'_>, name: &str) -> io::Result<(OwnedFd, bool)> {
    let mode_0600 = Mode::from_raw_mode(0o600);
    let fd = retry_on_intr(|| {
        openat(
            dir,
            name,
            // O_NONBLOCK prevents blocking on FIFOs/devices before `fstat` verifies `S_ISREG`.
            OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
            mode_0600,
        )
    })
    .map_err(|err| match err {
        Errno::LOOP => io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("refusing to follow symlink at '{name}'"),
        ),
        other => other.into(),
    })?;

    let stat = fstat(fd.as_fd()).map_err(io::Error::from)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("'{name}' is not a regular file"),
        ));
    }

    retry_on_intr(|| fchmod(fd.as_fd(), mode_0600)).map_err(io::Error::from)?;
    Ok((fd, stat.st_size == 0))
}

fn compute_batch_hash(prev: &str, raw_records_json: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(prev.as_bytes());
    hasher.update([0u8]);
    hasher.update(raw_records_json.as_bytes());
    hex_lower(&hasher.finalize())
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::{tempdir, tempfile};

    #[test]
    fn append_enforces_line_size_cap_symmetrically_without_mutating_state()
    -> Result<(), Box<dyn Error>> {
        let dir = tempdir()?;
        let layout = SessionLayout::prepare(dir.path(), "append_cap")?;
        let mut journal = Journal::open(&layout)?.journal;
        let records = [Record::Cancel];
        let canonical = serde_json::to_string(&records)?;
        let exact_len = PREFIX_PREV.len()
            + HASH_HEX_LEN * 2
            + MID_HASH.len()
            + MID_RECORDS.len()
            + canonical.len()
            + 2;

        let err = journal
            .append_with_limit(&records, exact_len - 1)
            .err()
            .ok_or("expected oversized append error")?;
        assert!(matches!(err, JournalError::Io(ref e) if e.kind() == io::ErrorKind::InvalidInput));
        assert_eq!(journal.last_hash(), GENESIS_HASH);
        assert_eq!((journal.valid_end, journal.line_count()), (0, 0));
        assert_eq!(journal.file.metadata()?.len(), 0);

        journal.append_with_limit(&records, exact_len)?;
        assert_eq!(
            (journal.line_count(), journal.valid_end),
            (1, exact_len as u64)
        );
        journal.file.seek(SeekFrom::Start(0))?;
        let replayed = replay_journal_with_limit(&journal.file, exact_len)?;
        assert_eq!(
            (replayed.records, replayed.truncated_tail),
            (records.to_vec(), false)
        );
        drop(journal);
        let reopened = Journal::open(&layout)?;
        assert_eq!(
            (reopened.records, reopened.truncated_tail),
            (records.to_vec(), false)
        );
        Ok(())
    }

    #[test]
    fn replay_enforces_line_size_cap_and_fails_closed() -> Result<(), Box<dyn Error>> {
        let records_json = serde_json::to_string(&[Record::Cancel])?;
        let hash = compute_batch_hash(GENESIS_HASH, &records_json);
        let line =
            format!("{PREFIX_PREV}{GENESIS_HASH}{MID_HASH}{hash}{MID_RECORDS}{records_json}}}\n");

        let mut file = tempfile()?;
        file.write_all(line.as_bytes())?;
        file.seek(SeekFrom::Start(0))?;

        // Exact line-length boundary succeeds.
        let ok = replay_journal_with_limit(&file, line.len())?;
        assert_eq!(ok.records, vec![Record::Cancel]);
        assert!(!ok.truncated_tail);

        // One byte smaller fails closed with Corrupt on line 1.
        file.seek(SeekFrom::Start(0))?;
        let err = replay_journal_with_limit(&file, line.len() - 1)
            .err()
            .ok_or("expected Corrupt")?;
        assert!(
            matches!(err, JournalError::Corrupt { line: 1, ref reason } if reason.contains("exceeds maximum size"))
        );

        // Oversized non-newline-terminated blob fails closed rather than truncating.
        let mut blob_file = tempfile()?;
        blob_file.write_all(&vec![b'x'; 512])?;
        blob_file.seek(SeekFrom::Start(0))?;
        let blob_err = replay_journal_with_limit(&blob_file, 128)
            .err()
            .ok_or("expected Corrupt")?;
        assert!(
            matches!(blob_err, JournalError::Corrupt { line: 1, ref reason } if reason.contains("exceeds maximum size"))
        );
        Ok(())
    }
}
