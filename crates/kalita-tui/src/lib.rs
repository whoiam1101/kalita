/*!
 * Public entry point of `kalita-tui`: typed UI event/action contracts,
 * Cyrillic (`ЙЦУКЕН`) to `QWERTY` key normalization, stateful `SGR`-to-`Style`
 * command output parser, ANSI-16 Markdown renderer, multiline grapheme prompt
 * composer, write-only `OSC 52` clipboard builder, deterministic `UiState`,
 * and borderless virtualized `ratatui` renderer.
 */
pub mod composer;
pub mod events;
pub mod keymap;
pub mod markdown;
pub mod osc52;
pub mod render;
pub mod sgr;
pub mod state;

pub use composer::{
    Composer, ComposerOutcome, MAX_PASTE_BYTES, PASTE_CHIP_BYTE_THRESHOLD,
    PASTE_CHIP_LINE_THRESHOLD, PasteReport,
};
pub use events::{
    ApprovalOutcome, ApprovalPromptDto, ApproveDecision, SessionMetaDto, TrustChoice,
    TrustPromptDto, TuiOptions, UiAction, UiEvent,
};
pub use keymap::{cyrillic_to_qwerty, normalize_chord, normalize_modal_char, normalize_modal_key};
pub use markdown::{Theme, effective_prose_width, render_markdown};
pub use osc52::{MAX_OSC52_BYTES, Osc52Result, build_osc52, encode_base64};
pub use render::{render, render_into_buffer};
pub use sgr::{MAX_PENDING_BYTES, SgrParser, parse_sgr};
pub use state::{
    ApprovalCard, ApprovalQueue, BlockHit, BlockId, BlockKind, CommandBlock, CommandRing,
    CrashBanner, DOUBLE_CTRL_C_MS, ExpandState, FocusMode, LayoutCache, MAX_CMD_BYTES,
    MAX_CMD_LINES, NonHumanKind, QUEUE_SWAP_GUARD_MS, STATUS_NOTICE_MS, ScrollAnchor, ScrollState,
    StatusNotice, StreamBlock, TrustPromptState, UiEffects, UiState,
};
