/*!
 * Symlink-safe `work/transcript.json` mirror: atomic `renameat` writes with
 * `0600` permissions, `O_NOFOLLOW` + regular-file reads bounded by byte size
 * and iterative JSON nesting depth, and `auto`-mode protection against forged
 * privileged-role (`user`/`system`/`developer`) edits.
 */
use crate::layout::SessionLayout;
use kalita_core::Json;
use rustix::{
    fd::{AsFd, BorrowedFd, OwnedFd},
    fs::{AtFlags, FileType, Mode, OFlags, fchmod, fstat, fsync, openat, renameat, unlinkat},
    io::{Errno, retry_on_intr},
};
use std::{
    collections::{HashMap, hash_map::DefaultHasher},
    error::Error,
    fmt,
    fs::File,
    hash::{Hash, Hasher},
    io::{self, Read, Write},
    sync::atomic::{AtomicU64, Ordering},
};

const TRANSCRIPT_FILE: &str = "transcript.json";
const MAX_TMP_ATTEMPTS: usize = 1024;
const HASH_DEPTH_LIMIT: usize = 16;
const ALLOWED_TOOL_RESULT_KEYS: &[&str] = &[
    "type",
    "tool_use_id",
    "content",
    "is_error",
    "cache_control",
];

/// Default maximum size of `work/transcript.json` accepted on read (16 MiB).
pub const DEFAULT_MAX_TRANSCRIPT_BYTES: usize = 16 * 1024 * 1024;
/// Default maximum JSON container nesting depth accepted on read.
pub const DEFAULT_MAX_TRANSCRIPT_DEPTH: usize = 64;

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Size and nesting limits enforced when reading `work/transcript.json`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TranscriptConfig {
    pub max_bytes: usize,
    pub max_depth: usize,
}

impl Default for TranscriptConfig {
    fn default() -> Self {
        Self {
            max_bytes: DEFAULT_MAX_TRANSCRIPT_BYTES,
            max_depth: DEFAULT_MAX_TRANSCRIPT_DEPTH,
        }
    }
}

/// Factual rejection reasons returned when reading or validating `work/transcript.json`.
#[derive(Debug)]
pub enum TranscriptError {
    Missing,
    Symlink,
    NotRegularFile,
    TooLarge { max_bytes: usize },
    TooDeep { max_depth: usize },
    InvalidJson(String),
    NotArray,
    ForgedUserEdit { index: usize },
    Io(io::Error),
}

impl fmt::Display for TranscriptError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing => write!(f, "transcript.json is missing"),
            Self::Symlink => write!(f, "transcript.json is a symlink"),
            Self::NotRegularFile => write!(f, "transcript.json is not a regular file"),
            Self::TooLarge { max_bytes } => {
                write!(
                    f,
                    "transcript.json exceeds maximum size of {max_bytes} bytes"
                )
            }
            Self::TooDeep { max_depth } => {
                write!(
                    f,
                    "transcript.json exceeds maximum nesting depth of {max_depth}"
                )
            }
            Self::InvalidJson(reason) => {
                write!(f, "transcript.json contains invalid JSON: {reason}")
            }
            Self::NotArray => write!(f, "transcript.json root value must be a JSON array"),
            Self::ForgedUserEdit { index } => {
                write!(
                    f,
                    "transcript.json forged privileged-role edit at item {index}"
                )
            }
            Self::Io(err) => write!(f, "transcript.json I/O error: {err}"),
        }
    }
}

impl Error for TranscriptError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for TranscriptError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

/// Symlink-safe reader and atomic writer for `<session>/work/transcript.json`.
#[derive(Clone, Debug)]
pub struct TranscriptMirror {
    layout: SessionLayout,
    config: TranscriptConfig,
}

impl TranscriptMirror {
    #[must_use]
    pub fn new(layout: SessionLayout, config: TranscriptConfig) -> Self {
        Self { layout, config }
    }

    /// Atomically write `items` as pretty-printed JSON to `work/transcript.json` with mode `0600`.
    ///
    /// Enforces the same byte-size and JSON nesting depth limits as [`Self::read`] before creating
    /// a temporary file, then replaces `transcript.json` via `renameat` so any pre-existing symlink
    /// is replaced rather than followed.
    pub fn write(&self, items: &[Json]) -> io::Result<()> {
        let bytes = serde_json::to_vec_pretty(items)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        if bytes.len() > self.config.max_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "transcript.json exceeds maximum size of {} bytes",
                    self.config.max_bytes
                ),
            ));
        }
        if let Err(err) = check_json_depth(&bytes, self.config.max_depth) {
            return Err(io::Error::new(io::ErrorKind::InvalidData, err));
        }
        let work_fd = self.layout.open_work_dir()?;
        let (tmp_name, tmp_fd) = create_unique_tmp_0600(work_fd.as_fd())?;

        let write_result = (|| -> io::Result<()> {
            let mut file = File::from(tmp_fd);
            file.write_all(&bytes)?;
            file.sync_data()?;
            drop(file);
            retry_on_intr(|| {
                renameat(work_fd.as_fd(), &tmp_name, work_fd.as_fd(), TRANSCRIPT_FILE)
            })
            .map_err(io::Error::from)?;
            retry_on_intr(|| fsync(work_fd.as_fd())).map_err(io::Error::from)?;
            Ok(())
        })();

        if let Err(err) = write_result {
            let _ = retry_on_intr(|| unlinkat(work_fd.as_fd(), &tmp_name, AtFlags::empty()));
            return Err(err);
        }
        Ok(())
    }

    /// Read and validate `work/transcript.json` without following symlinks.
    ///
    /// Enforces regular-file type, byte size cap, iterative nesting depth cap, valid JSON array
    /// structure, and — when `auto_mode` is true — blocks forged privileged-role edits.
    pub fn read(
        &self,
        old_context: &[Json],
        auto_mode: bool,
    ) -> Result<Vec<Json>, TranscriptError> {
        let work_fd = self.layout.open_work_dir()?;
        let fd = retry_on_intr(|| {
            openat(
                work_fd.as_fd(),
                TRANSCRIPT_FILE,
                // O_NONBLOCK prevents blocking on FIFOs/devices before `fstat` verifies `S_ISREG`.
                OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
                Mode::empty(),
            )
        })
        .map_err(|err| match err {
            Errno::NOENT => TranscriptError::Missing,
            Errno::LOOP => TranscriptError::Symlink,
            other => TranscriptError::Io(other.into()),
        })?;

        let stat = fstat(fd.as_fd()).map_err(io::Error::from)?;
        if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
            return Err(TranscriptError::NotRegularFile);
        }
        if u64::try_from(stat.st_size).is_ok_and(|sz| sz > self.config.max_bytes as u64) {
            return Err(TranscriptError::TooLarge {
                max_bytes: self.config.max_bytes,
            });
        }

        let limit = (self.config.max_bytes as u64).saturating_add(1);
        let mut buf = Vec::new();
        File::from(fd).take(limit).read_to_end(&mut buf)?;
        if buf.len() > self.config.max_bytes {
            return Err(TranscriptError::TooLarge {
                max_bytes: self.config.max_bytes,
            });
        }

        check_json_depth(&buf, self.config.max_depth)?;

        let value: Json = serde_json::from_slice(&buf)
            .map_err(|err| TranscriptError::InvalidJson(err.to_string()))?;
        let Json::Array(new_items) = value else {
            return Err(TranscriptError::NotArray);
        };

        if auto_mode {
            validate_auto_privileged_edits(old_context, &new_items)?;
        }

        Ok(new_items)
    }
}

fn create_unique_tmp_0600(work_fd: BorrowedFd<'_>) -> io::Result<(String, OwnedFd)> {
    let pid = std::process::id();
    let mode_0600 = Mode::from_raw_mode(0o600);

    for _ in 0..MAX_TMP_ATTEMPTS {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let name = format!(".transcript.tmp.{pid}.{seq}");
        match retry_on_intr(|| {
            openat(
                work_fd,
                &name,
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                mode_0600,
            )
        }) {
            Ok(fd) => {
                if let Err(err) = retry_on_intr(|| fchmod(fd.as_fd(), mode_0600)) {
                    drop(fd);
                    let _ = retry_on_intr(|| unlinkat(work_fd, &name, AtFlags::empty()));
                    return Err(err.into());
                }
                return Ok((name, fd));
            }
            Err(Errno::EXIST) => {}
            Err(err) => return Err(err.into()),
        }
    }

    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "failed to allocate unique temporary transcript file",
    ))
}

/// Iterative O(1)-stack nesting depth check over raw JSON bytes before parsing.
fn check_json_depth(bytes: &[u8], max_depth: usize) -> Result<(), TranscriptError> {
    let mut depth: usize = 0;
    let mut in_string = false;
    let mut escaped = false;

    for &b in bytes {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
        } else {
            match b {
                b'"' => in_string = true,
                b'[' | b'{' => {
                    depth += 1;
                    if depth > max_depth {
                        return Err(TranscriptError::TooDeep { max_depth });
                    }
                }
                b']' | b'}' => {
                    depth = depth.saturating_sub(1);
                }
                _ => {}
            }
        }
    }
    Ok(())
}

/// Guard `user`, `system`, and `developer` roles across trimmed ASCII case variants
/// so prompt-injection cannot smuggle privileged instructions in `auto` mode.
fn is_privileged_role(item: &Json) -> bool {
    item.get("role").and_then(Json::as_str).is_some_and(|role| {
        let trimmed = role.trim();
        trimmed.eq_ignore_ascii_case("user")
            || trimmed.eq_ignore_ascii_case("system")
            || trimmed.eq_ignore_ascii_case("developer")
    })
}

fn validate_auto_privileged_edits(
    old_context: &[Json],
    new_items: &[Json],
) -> Result<(), TranscriptError> {
    let mut old_privileged: HashMap<u64, Vec<&Json>> = HashMap::new();
    for item in old_context {
        if is_privileged_role(item) {
            let key = json_fingerprint(item, HASH_DEPTH_LIMIT);
            old_privileged.entry(key).or_default().push(item);
        }
    }

    let mut modified_privileged = Vec::new();
    for (index, item) in new_items.iter().enumerate() {
        if !is_privileged_role(item) {
            continue;
        }
        let key = json_fingerprint(item, HASH_DEPTH_LIMIT);
        let matched = old_privileged.get_mut(&key).is_some_and(|bucket| {
            if let Some(pos) = bucket.iter().position(|old| *old == item) {
                bucket.swap_remove(pos);
                true
            } else {
                false
            }
        });
        if !matched {
            modified_privileged.push((index, item));
        }
    }

    if modified_privileged.is_empty() {
        return Ok(());
    }

    // Only tool_use_ids from unmatched exact-`"user"` old items may back modified tool_result carriers.
    let mut remaining_tool_ids: HashMap<&str, usize> = HashMap::new();
    for bucket in old_privileged.values() {
        for item in bucket {
            collect_tool_result_ids(item, &mut remaining_tool_ids);
        }
    }

    for (index, item) in modified_privileged {
        if !consume_tool_result_carrier(item, &mut remaining_tool_ids) {
            return Err(TranscriptError::ForgedUserEdit { index });
        }
    }

    Ok(())
}

fn collect_tool_result_ids<'a>(item: &'a Json, out: &mut HashMap<&'a str, usize>) {
    if item.get("role").and_then(Json::as_str) != Some("user") {
        return;
    }
    let Some(Json::Array(blocks)) = item.get("content") else {
        return;
    };
    for block in blocks {
        let Some(obj) = block.as_object() else {
            continue;
        };
        if obj.get("type").and_then(Json::as_str) == Some("tool_result")
            && let Some(id) = obj.get("tool_use_id").and_then(Json::as_str)
            && !id.is_empty()
        {
            *out.entry(id).or_insert(0) += 1;
        }
    }
}

fn consume_tool_result_carrier(item: &Json, remaining_ids: &mut HashMap<&str, usize>) -> bool {
    let Some(obj) = item.as_object() else {
        return false;
    };
    if obj.get("role").and_then(Json::as_str) != Some("user") {
        return false;
    }
    if obj.keys().any(|k| k != "role" && k != "content") {
        return false;
    }
    let Some(Json::Array(blocks)) = obj.get("content") else {
        return false;
    };
    if blocks.is_empty() {
        return false;
    }

    let mut needed_ids = Vec::with_capacity(blocks.len());
    for block in blocks {
        let Some(block_obj) = block.as_object() else {
            return false;
        };
        if !block_obj
            .keys()
            .all(|k| ALLOWED_TOOL_RESULT_KEYS.contains(&k.as_str()))
        {
            return false;
        }
        if block_obj.get("type").and_then(Json::as_str) != Some("tool_result") {
            return false;
        }
        let Some(id) = block_obj.get("tool_use_id").and_then(Json::as_str) else {
            return false;
        };
        if id.is_empty() {
            return false;
        }
        needed_ids.push(id);
    }

    for id in needed_ids {
        let Some(count) = remaining_ids.get_mut(id) else {
            return false;
        };
        if *count == 0 {
            return false;
        }
        *count -= 1;
    }
    true
}

/// Order-independent bounded hash consistent with `serde_json::Value`'s `PartialEq`.
fn json_fingerprint(value: &Json, depth_budget: usize) -> u64 {
    let mut hasher = DefaultHasher::new();
    hash_json(value, depth_budget, &mut hasher);
    hasher.finish()
}

fn hash_json(value: &Json, depth_budget: usize, hasher: &mut DefaultHasher) {
    match value {
        Json::Null => 0u8.hash(hasher),
        Json::Bool(b) => {
            1u8.hash(hasher);
            b.hash(hasher);
        }
        Json::Number(n) => {
            2u8.hash(hasher);
            n.hash(hasher);
        }
        Json::String(s) => {
            3u8.hash(hasher);
            s.hash(hasher);
        }
        Json::Array(arr) => {
            4u8.hash(hasher);
            arr.len().hash(hasher);
            if let Some(next_budget) = depth_budget.checked_sub(1) {
                for elem in arr {
                    hash_json(elem, next_budget, hasher);
                }
            }
        }
        Json::Object(map) => {
            5u8.hash(hasher);
            map.len().hash(hasher);
            if let Some(next_budget) = depth_budget.checked_sub(1) {
                let mut acc: u64 = 0;
                for (k, v) in map {
                    let mut entry_hasher = DefaultHasher::new();
                    k.hash(&mut entry_hasher);
                    hash_json(v, next_budget, &mut entry_hasher);
                    acc = acc.wrapping_add(entry_hasher.finish());
                }
                acc.hash(hasher);
            }
        }
    }
}
