/*!
 * ANSI-16 semantic `Theme` honoring `NO_COLOR` and optional `subtle_tint`.
 *
 * Secondary metadata always uses `Color::Reset` + `Modifier::DIM` rather than
 * `Color::DarkGray` so light and Solarized themes remain legible.
 */
use ratatui::style::{Color, Modifier, Style};

/// Semantic ANSI-16 palette aligned with `docs/tui.md` Section 4.1.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Theme {
    pub no_color: bool,
    pub subtle_tint: bool,
}

impl Theme {
    #[must_use]
    pub const fn new(no_color: bool, subtle_tint: bool) -> Self {
        Self {
            no_color,
            subtle_tint,
        }
    }

    const fn fg_style(self, fg: Color, color_mod: Modifier, mono_mod: Modifier) -> Style {
        if self.no_color {
            Style::new().add_modifier(mono_mod)
        } else {
            Style::new().fg(fg).add_modifier(color_mod)
        }
    }

    #[must_use]
    pub const fn primary(self) -> Style {
        self.fg_style(Color::Reset, Modifier::empty(), Modifier::empty())
    }

    #[must_use]
    pub const fn human(self) -> Style {
        self.fg_style(Color::Cyan, Modifier::BOLD, Modifier::BOLD)
    }

    #[must_use]
    pub const fn non_human(self) -> Style {
        self.secondary()
    }

    #[must_use]
    pub const fn success(self) -> Style {
        self.fg_style(Color::Green, Modifier::empty(), Modifier::empty())
    }

    #[must_use]
    pub const fn warning(self) -> Style {
        self.fg_style(Color::Yellow, Modifier::empty(), Modifier::BOLD)
    }

    #[must_use]
    pub const fn error(self) -> Style {
        self.fg_style(Color::Red, Modifier::empty(), Modifier::BOLD)
    }

    #[must_use]
    pub const fn accent(self) -> Style {
        self.fg_style(Color::Magenta, Modifier::empty(), Modifier::BOLD)
    }

    #[must_use]
    pub const fn secondary(self) -> Style {
        self.fg_style(Color::Reset, Modifier::DIM, Modifier::DIM)
    }

    #[must_use]
    pub const fn heading(self) -> Style {
        self.human()
    }

    #[must_use]
    pub const fn inline_code(self) -> Style {
        self.fg_style(Color::Cyan, Modifier::empty(), Modifier::BOLD)
    }

    #[must_use]
    pub const fn code_block(self) -> Style {
        self.primary()
    }

    #[must_use]
    pub const fn diff_add(self) -> Style {
        let base = self.success();
        if self.subtle_tint && !self.no_color {
            base.bg(Color::Rgb(16, 36, 22))
        } else {
            base
        }
    }

    #[must_use]
    pub const fn diff_remove(self) -> Style {
        let base = self.fg_style(Color::Red, Modifier::empty(), Modifier::empty());
        if self.subtle_tint && !self.no_color {
            base.bg(Color::Rgb(42, 18, 20))
        } else {
            base
        }
    }

    #[must_use]
    pub const fn diff_hunk(self) -> Style {
        self.fg_style(Color::Cyan, Modifier::DIM, Modifier::DIM)
    }

    #[must_use]
    pub const fn link(self) -> Style {
        self.fg_style(Color::Cyan, Modifier::UNDERLINED, Modifier::UNDERLINED)
    }

    #[must_use]
    pub const fn composer_bg(self) -> Style {
        if self.subtle_tint && !self.no_color {
            Style::new().bg(Color::Rgb(26, 28, 34))
        } else {
            Style::new()
        }
    }
}
