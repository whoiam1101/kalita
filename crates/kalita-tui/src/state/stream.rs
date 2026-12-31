/*!
 * Conversation stream data model: virtualized `StreamBlock` items with width-keyed
 * lazy height caching, bounded `CommandRing` (`<= 256` lines / `<= 64 KiB`),
 * smart auto-scroll state with `(block_id, line_offset)` anchors, and hit ranges.
 */
use crate::sgr::SgrParser;
use kalita_core::{Millis, RunStatus, Stop, Ticket, sanitize::sanitize_multi_line};
use ratatui::text::{Line, Span};
use std::collections::VecDeque;

/// Monotonic identifier assigned to every block in the conversation stream.
pub type BlockId = u64;

/// Maximum buffered preview lines per command block (completed + partial).
pub const MAX_CMD_LINES: usize = 256;
/// Maximum buffered preview bytes per command block (64 KiB, completed + partial).
pub const MAX_CMD_BYTES: usize = 64 * 1024;

const MAX_CHUNK_SLICE: usize = 4096;

#[derive(Clone, Debug)]
struct StoredLine {
    line: Line<'static>,
    byte_len: usize,
}

/// Bounded ring buffer holding sanitized styled lines for one command execution.
#[derive(Clone, Debug)]
pub struct CommandRing {
    parser: SgrParser,
    lines: VecDeque<StoredLine>,
    total_bytes: usize,
    evicted_lines: usize,
    evicted_bytes: u64,
    host_truncated_bytes: u64,
    total_lines_seen: usize,
}

impl CommandRing {
    #[must_use]
    pub const fn new(no_color: bool) -> Self {
        Self {
            parser: SgrParser::new(no_color),
            lines: VecDeque::new(),
            total_bytes: 0,
            evicted_lines: 0,
            evicted_bytes: 0,
            host_truncated_bytes: 0,
            total_lines_seen: 0,
        }
    }

    /// Feed a chunk of command output through [`SgrParser`] into the bounded ring.
    pub fn push(&mut self, chunk: &str, truncated_bytes: u64) {
        self.host_truncated_bytes = self.host_truncated_bytes.max(truncated_bytes);
        let mut rest = chunk;
        while !rest.is_empty() {
            let cut = next_slice_end(rest, MAX_CHUNK_SLICE);
            let (slice, tail) = rest.split_at(cut);
            rest = tail;

            for line in self.parser.push(slice) {
                self.push_line(line);
            }
            if let Some(in_progress) = self.parser.current_line()
                && line_byte_len(&in_progress) > MAX_CMD_BYTES
                && let Some(flushed) = self.parser.take_current_line()
            {
                self.push_line(flushed);
            }
            self.evict_for_combined_cap();
        }
    }

    /// Flush any trailing unterminated line when the command finishes.
    pub fn finish(&mut self) {
        if let Some(tail) = self.parser.finish() {
            self.push_line(tail);
        }
        self.evict_for_combined_cap();
    }

    #[must_use]
    pub fn buffered_len(&self) -> usize {
        self.lines.len() + usize::from(self.parser.current_line().is_some())
    }

    #[must_use]
    pub fn total_bytes(&self) -> usize {
        let partial = self
            .parser
            .current_line()
            .map_or(0, |l| line_byte_len(&l).min(MAX_CMD_BYTES));
        self.total_bytes.saturating_add(partial)
    }

    #[must_use]
    pub const fn evicted_lines(&self) -> usize {
        self.evicted_lines
    }

    #[must_use]
    pub const fn truncated_bytes(&self) -> u64 {
        self.host_truncated_bytes.saturating_add(self.evicted_bytes)
    }

    #[must_use]
    pub const fn total_lines_seen(&self) -> usize {
        self.total_lines_seen
    }

    /// Collect all buffered lines (including any in-progress partial line).
    #[must_use]
    pub fn snapshot_lines(&self) -> Vec<Line<'static>> {
        let mut out: Vec<Line<'static>> = self.lines.iter().map(|s| s.line.clone()).collect();
        if let Some(cur) = self.parser.current_line() {
            let bounded = if line_byte_len(&cur) > MAX_CMD_BYTES {
                truncate_line_bytes(cur, MAX_CMD_BYTES).0
            } else {
                cur
            };
            out.push(bounded);
        }
        out
    }

    /// Extract plain text across buffered lines for clipboard copy.
    #[must_use]
    pub fn plain_text(&self) -> String {
        let mut out = String::new();
        for (idx, line) in self.snapshot_lines().iter().enumerate() {
            if idx > 0 {
                out.push('\n');
            }
            for span in &line.spans {
                out.push_str(span.content.as_ref());
            }
        }
        out
    }

    fn push_line(&mut self, line: Line<'static>) {
        self.total_lines_seen = self.total_lines_seen.saturating_add(1);
        let raw_bytes = line_byte_len(&line);
        let (bounded, byte_len) = if raw_bytes > MAX_CMD_BYTES {
            let dropped = raw_bytes - MAX_CMD_BYTES;
            self.evicted_bytes = self.evicted_bytes.saturating_add(dropped as u64);
            truncate_line_bytes(line, MAX_CMD_BYTES)
        } else {
            (line, raw_bytes)
        };
        self.lines.push_back(StoredLine {
            line: bounded,
            byte_len,
        });
        self.total_bytes = self.total_bytes.saturating_add(byte_len);
        self.evict_for_combined_cap();
    }

    fn evict_for_combined_cap(&mut self) {
        let (partial_lines, partial_bytes) = self
            .parser
            .current_line()
            .map_or((0, 0), |l| (1usize, line_byte_len(&l).min(MAX_CMD_BYTES)));
        let max_lines = MAX_CMD_LINES.saturating_sub(partial_lines);
        let max_bytes = MAX_CMD_BYTES.saturating_sub(partial_bytes);

        while self.lines.len() > max_lines || self.total_bytes > max_bytes {
            let Some(evicted) = self.lines.pop_front() else {
                break;
            };
            self.total_bytes = self.total_bytes.saturating_sub(evicted.byte_len);
            self.evicted_lines = self.evicted_lines.saturating_add(1);
            self.evicted_bytes = self.evicted_bytes.saturating_add(evicted.byte_len as u64);
        }
    }
}

fn next_slice_end(input: &str, limit: usize) -> usize {
    if input.len() <= limit {
        return input.len();
    }
    let mut end = limit;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    if let Some(nl) = input[..end].rfind('\n') {
        return nl + 1;
    }
    // Avoid splitting right after an ESC introducer near the slice boundary.
    if let Some(esc) = input[..end].rfind('\x1b')
        && esc > 0
        && end - esc <= 32
    {
        return esc;
    }
    end.max(input.chars().next().map_or(0, char::len_utf8))
}

fn line_byte_len(line: &Line<'_>) -> usize {
    line.spans.iter().map(|s| s.content.len()).sum()
}

fn truncate_line_bytes(line: Line<'static>, max_bytes: usize) -> (Line<'static>, usize) {
    let mut remaining = max_bytes;
    let mut kept = Vec::new();
    let mut used = 0usize;
    for span in line.spans {
        if remaining == 0 {
            break;
        }
        let s = span.content.as_ref();
        if s.len() <= remaining {
            used += s.len();
            remaining -= s.len();
            kept.push(span);
        } else {
            let mut end = remaining;
            while end > 0 && !s.is_char_boundary(end) {
                end -= 1;
            }
            if end > 0 {
                used += end;
                kept.push(Span::styled(s[..end].to_owned(), span.style));
            }
            break;
        }
    }
    (Line::from(kept), used)
}

/// Expansion state of a command block.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ExpandState {
    /// Running shows compact preview; `Error`/`Denied` stays expanded; others collapse.
    #[default]
    Auto,
    /// Explicitly expanded by operator (`e` or click).
    Expanded,
    /// Explicitly collapsed by operator (`e` or click).
    Collapsed,
}

/// State of a single `bash` command block in the stream.
#[derive(Clone, Debug)]
pub struct CommandBlock {
    /// Execution ticket (`None` for skipped `RunStatus::NotRun` calls).
    pub ticket: Option<Ticket>,
    pub out: String,
    pub label: String,
    pub command: String,
    pub started_at: Option<Millis>,
    pub status: Option<RunStatus>,
    pub exit_summary: Option<String>,
    pub elapsed_ms: Option<u64>,
    pub total_lines: Option<usize>,
    pub ring: CommandRing,
    pub expand: ExpandState,
}

impl CommandBlock {
    /// Whether body preview lines are currently shown for this command block.
    #[must_use]
    pub const fn shows_body(&self) -> bool {
        match self.expand {
            ExpandState::Expanded => true,
            ExpandState::Collapsed => false,
            ExpandState::Auto => match self.status {
                None | Some(RunStatus::Error | RunStatus::Denied) => true,
                Some(
                    RunStatus::Ok | RunStatus::Interrupted | RunStatus::NotRun | RunStatus::Unknown,
                ) => false,
            },
        }
    }

    /// Toggle expansion explicitly between showing and hiding buffered output.
    pub const fn toggle_expand(&mut self) {
        if self.shows_body() {
            self.expand = ExpandState::Collapsed;
        } else {
            self.expand = ExpandState::Expanded;
        }
    }
}

/// Classification for `Record::User { human: false }` entries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NonHumanKind {
    Memory,
    Harness,
}

/// Kind and payload of a single conversation stream block.
#[derive(Clone, Debug)]
pub enum BlockKind {
    UserHuman {
        text: String,
    },
    UserNonHuman {
        kind: NonHumanKind,
        text: String,
        expanded: bool,
    },
    Assistant {
        text: String,
    },
    Command(Box<CommandBlock>),
    Unload {
        freed: u64,
        paid: f64,
        price: f64,
        applied: bool,
    },
    Problem(String),
    Revert,
    Stop {
        why: Stop,
        detail: String,
    },
}

/// Width-keyed lazy height cache entry stored per stream block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LayoutCache {
    pub width: u16,
    pub prose_width: u16,
    pub viewport_rows: u16,
    pub selected: bool,
    pub rev: u64,
    pub line_count: usize,
}

/// One addressable entry in the borderless conversation stream.
#[derive(Clone, Debug)]
pub struct StreamBlock {
    pub id: BlockId,
    pub rev: u64,
    pub kind: BlockKind,
    pub cache: Option<LayoutCache>,
}

impl StreamBlock {
    #[must_use]
    pub const fn new(id: BlockId, kind: BlockKind) -> Self {
        Self {
            id,
            rev: 0,
            kind,
            cache: None,
        }
    }

    pub const fn bump_rev(&mut self) {
        self.rev = self.rev.saturating_add(1);
        self.cache = None;
    }

    #[must_use]
    pub const fn is_collapsible(&self) -> bool {
        matches!(
            self.kind,
            BlockKind::Command(_) | BlockKind::UserNonHuman { .. }
        )
    }

    pub fn toggle_expand(&mut self) -> bool {
        match &mut self.kind {
            BlockKind::Command(cmd) => {
                cmd.toggle_expand();
                self.bump_rev();
                true
            }
            BlockKind::UserNonHuman { expanded, .. } => {
                *expanded = !*expanded;
                self.bump_rev();
                true
            }
            _ => false,
        }
    }

    /// Plain text representation used by Stream Browse `y` (`OSC 52` copy).
    #[must_use]
    pub fn plain_text(&self) -> String {
        match &self.kind {
            BlockKind::UserHuman { text }
            | BlockKind::UserNonHuman { text, .. }
            | BlockKind::Assistant { text }
            | BlockKind::Problem(text) => sanitize_multi_line(text),
            BlockKind::Command(cmd) => {
                let body = cmd.ring.plain_text();
                if body.is_empty() {
                    sanitize_multi_line(&cmd.command)
                } else {
                    format!("{}\n{body}", sanitize_multi_line(&cmd.command))
                }
            }
            BlockKind::Unload {
                freed,
                paid,
                price,
                applied,
            } => format_unload_summary(*freed, *paid, *price, *applied),
            BlockKind::Revert => "transcript edit reverted by provider".to_owned(),
            BlockKind::Stop { why, detail } => {
                if detail.is_empty() {
                    format!("{why:?}")
                } else {
                    format!("{why:?}: {}", sanitize_multi_line(detail))
                }
            }
        }
    }
}

/// Top-of-viewport anchor preserved across `SIGWINCH` width reflows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScrollAnchor {
    pub block_id: BlockId,
    pub line_offset: usize,
}

/// Smart auto-scroll state for the conversation stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScrollState {
    pub stuck_to_bottom: bool,
    pub anchor: Option<ScrollAnchor>,
    pub has_new_output: bool,
    pub last_top_anchor: Option<ScrollAnchor>,
}

impl Default for ScrollState {
    fn default() -> Self {
        Self {
            stuck_to_bottom: true,
            anchor: None,
            has_new_output: false,
            last_top_anchor: None,
        }
    }
}

/// Screen-coordinate row range for mouse click hit-testing against a stream block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockHit {
    pub block_id: BlockId,
    pub top_row: u16,
    pub bottom_row: u16,
}

/// Classify a non-human `Record::User { human: false }` message.
#[must_use]
pub fn classify_non_human(text: &str) -> NonHumanKind {
    if text.trim_start().starts_with("[memory]") {
        NonHumanKind::Memory
    } else {
        NonHumanKind::Harness
    }
}

/// Format a context unload notice with optional dollar savings estimate.
#[must_use]
pub fn format_unload_summary(freed: u64, paid: f64, price: f64, applied: bool) -> String {
    let mode = if applied { "applied" } else { "dry-run" };
    let tok = if freed >= 1000 {
        format!("{:.1}k", freed as f64 / 1000.0)
    } else {
        freed.to_string()
    };
    let saved = (paid - price).max(0.0);
    if saved.is_finite() && saved > 0.0 {
        format!("unload: -{tok} tok (~${saved:.2}, {mode})")
    } else {
        format!("unload: -{tok} tok ({mode})")
    }
}
