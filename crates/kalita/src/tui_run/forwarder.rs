/*!
 * Host-to-UI event forwarding and command `work/out/` tailer coordination for
 * `tui_run::bridge`: drains active `OutputTailer` to EOF before forwarding
 * `Record::End` so trailing output is never dropped, then emits
 * `UiEvent::CommandFinished` and spawns a fresh tailer on `Record::Begin`.
 */
use super::tailer::OutputTailer;
use kalita_core::{Record, RunStatus, Stop, ports::Event};
use kalita_host::SessionLayout;
use kalita_tui::UiEvent;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
    mpsc,
};

pub(crate) struct EventForwarder {
    layout: SessionLayout,
    active_ticket: Arc<AtomicU64>,
    ui_tx: mpsc::Sender<UiEvent>,
    active_tailer: Option<OutputTailer>,
    pub(crate) last_stop: Option<Stop>,
}

impl EventForwarder {
    pub(crate) fn new(
        layout: SessionLayout,
        active_ticket: Arc<AtomicU64>,
        ui_tx: mpsc::Sender<UiEvent>,
    ) -> Self {
        Self {
            layout,
            active_ticket,
            ui_tx,
            active_tailer: None,
            last_stop: None,
        }
    }

    pub(crate) fn on_event(&mut self, event: Event) {
        match event {
            Event::Saved(records) => self.handle_saved(records),
            other => {
                let _ = self.ui_tx.send(UiEvent::Core(other));
            }
        }
    }

    fn handle_saved(&mut self, records: Vec<Record>) {
        // Drain active command tailer BEFORE forwarding `Record::End` so
        // `UiState` accepts every trailing `CommandOutput` chunk while status is `None`.
        let mut finished_meta = None;
        for rec in &records {
            if let Record::End { status, .. } = rec
                && let Some(tailer) = self.active_tailer.take()
            {
                finished_meta = Some(tailer.finish(exit_summary_for(*status).to_owned()));
            }
            if let Record::Stop { why, .. } = rec {
                self.last_stop = Some(*why);
            }
        }

        let begins: Vec<(u64, String)> = records
            .iter()
            .filter_map(|rec| match rec {
                Record::Begin { ticket, out } => Some((*ticket, out.clone())),
                _ => None,
            })
            .collect();

        let _ = self.ui_tx.send(UiEvent::Core(Event::Saved(records)));

        if let Some(meta) = finished_meta {
            let _ = self.ui_tx.send(UiEvent::CommandFinished {
                ticket: meta.ticket,
                exit_summary: meta.exit_summary,
                elapsed_ms: meta.elapsed_ms,
                total_lines: meta.total_lines,
            });
        }

        for (ticket, out) in begins {
            self.active_ticket.store(ticket, Ordering::Release);
            if let Ok(tailer) =
                OutputTailer::spawn(self.layout.clone(), ticket, out, self.ui_tx.clone())
            {
                self.active_tailer = Some(tailer);
            }
        }
    }

    pub(crate) fn finish_active_if_any(&mut self) {
        let _ = self.active_tailer.take();
    }
}

const fn exit_summary_for(status: RunStatus) -> &'static str {
    match status {
        RunStatus::Ok => "ok",
        RunStatus::Error => "error",
        RunStatus::Denied => "denied",
        RunStatus::Interrupted => "interrupted",
        RunStatus::NotRun => "not run",
        RunStatus::Unknown => "unknown",
    }
}
