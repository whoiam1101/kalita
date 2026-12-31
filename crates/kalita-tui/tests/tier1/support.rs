/*!
 * Shared `TestBackend` rendering and `kalita-core` record fixture helpers for
 * the Tier-1 `kalita-tui` test suite.
 */
use kalita_core::{
    Call, Finish, Json, Millis, Record, Reply, RunStatus, Session, Ticket, Usage, VERSION,
};
use kalita_tui::{SessionMetaDto, UiState, render};
use ratatui::{
    Terminal,
    backend::TestBackend,
    buffer::Buffer,
    crossterm::event::{KeyCode, KeyEvent, KeyModifiers},
};

pub fn default_meta() -> SessionMetaDto {
    SessionMetaDto {
        model: "claude-sonnet".to_owned(),
        manual_mode: false,
        branch: Some("main".to_owned()),
        turns_limit: 40,
        cost_limit: 5.0,
        window_limit: 200_000,
        timeout_s: 60,
    }
}

pub fn manual_meta() -> SessionMetaDto {
    SessionMetaDto {
        manual_mode: true,
        ..default_meta()
    }
}

pub fn sample_session() -> Session {
    Session {
        version: VERSION,
        format: "anthropic".to_owned(),
        model: "claude-sonnet".to_owned(),
        root: "/workspace/repo".to_owned(),
        system: "system".to_owned(),
        tool: Json::String("bash".to_owned()),
        parent: None,
    }
}

pub fn user_record(text: &str, human: bool, at: Millis) -> Record {
    Record::User {
        text: text.to_owned(),
        item: Json::String(text.to_owned()),
        human,
        at,
    }
}

pub fn ask_record(ticket: Ticket) -> Record {
    Record::Ask {
        ticket,
        meter: None,
    }
}

pub fn reply_record(text: &str, calls: Vec<Call>, usage: Usage) -> Record {
    Record::Reply(Reply {
        items: vec![Json::String(text.to_owned())],
        text: text.to_owned(),
        calls,
        finish: Finish::Complete,
        usage,
    })
}

pub fn bash_call(id: &str, command: &str, label: Option<&str>) -> Call {
    Call {
        id: id.to_owned(),
        command: Ok(command.to_owned()),
        timeout_s: Some(30),
        label: label.map(str::to_owned),
    }
}

pub fn end_record(status: RunStatus) -> Record {
    Record::End {
        status,
        item: Json::String(format!("end:{status:?}")),
    }
}

pub fn usage(context: u64, input: u64, cached: u64, cost: Option<f64>) -> Usage {
    Usage {
        context,
        input,
        cached,
        cache_write: 0,
        output: 120,
        cost,
    }
}

pub fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

pub fn ctrl(ch: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL)
}

pub fn render_to_buffer(state: &mut UiState, width: u16, height: u16) -> Buffer {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("test backend terminal");
    terminal
        .draw(|frame| render(frame, state))
        .expect("render frame");
    terminal.backend().buffer().clone()
}

pub fn buffer_lines(buf: &Buffer) -> Vec<String> {
    let area = buf.area;
    let mut lines = Vec::with_capacity(usize::from(area.height));
    for y in area.y..area.y.saturating_add(area.height) {
        let mut row = String::new();
        for x in area.x..area.x.saturating_add(area.width) {
            if let Some(cell) = buf.cell((x, y)) {
                row.push_str(cell.symbol());
            }
        }
        lines.push(row.trim_end().to_owned());
    }
    lines
}

pub fn buffer_text(buf: &Buffer) -> String {
    buffer_lines(buf).join("\n")
}

pub fn assert_buffer_has_no_forbidden_chars(buf: &Buffer) {
    let area = buf.area;
    for y in area.y..area.y.saturating_add(area.height) {
        for x in area.x..area.x.saturating_add(area.width) {
            if let Some(cell) = buf.cell((x, y)) {
                for ch in cell.symbol().chars() {
                    let forbidden = matches!(
                        ch,
                        '\x00'..='\x1f'
                            | '\x7f'
                            | '\u{0080}'..='\u{009f}'
                            | '\u{00ad}'
                            | '\u{061c}'
                            | '\u{200b}'..='\u{200f}'
                            | '\u{2028}'..='\u{202e}'
                            | '\u{2060}'..='\u{2064}'
                            | '\u{2066}'..='\u{206f}'
                            | '\u{feff}'
                            | '\u{e0000}'..='\u{e007f}'
                    );
                    assert!(
                        !forbidden,
                        "forbidden character U+{:04X} leaked into TestBackend cell ({x}, {y}): {:?}",
                        u32::from(ch),
                        cell.symbol()
                    );
                }
            }
        }
    }
}
