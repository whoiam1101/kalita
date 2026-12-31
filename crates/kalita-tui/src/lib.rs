/*!
 * Public entry point of `kalita-tui`: typed UI event/action contracts,
 * Cyrillic (`ЙЦУКЕН`) to `QWERTY` key normalization, stateful `SGR`-to-`Style`
 * command output parser, ANSI-16 Markdown renderer, and multiline grapheme
 * prompt composer.
 */
pub mod composer;
pub mod events;
pub mod keymap;
pub mod markdown;
pub mod sgr;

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
pub use sgr::{MAX_PENDING_BYTES, SgrParser, parse_sgr};
