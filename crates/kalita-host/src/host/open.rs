/*!
 * Session bootstrap and crash recovery helper for `Host::open`: replays
 * `journal.jsonl` into `Core` and `UnloadTracker`, validates session metadata
 * on reopen, persists recovery and moved-root/model-change `Record::Open`
 * entries, seeds `last_ask_at`, and mirrors `work/transcript.json`.
 */
use crate::{
    host::{
        policy::mirror_transcript_nonfatal,
        types::{HostConfig, HostError},
    },
    journal::Journal,
    layout::SessionLayout,
    transcript::TranscriptMirror,
    unload::UnloadTracker,
};
use kalita_core::{Core, Illegal, Input, Millis, Record, Session, VERSION, Wire, ports::Event};

pub(super) struct OpenedSession<W: Wire> {
    pub(super) journal: Journal,
    pub(super) transcript: TranscriptMirror,
    pub(super) core: Core<W>,
    pub(super) tracker: UnloadTracker,
    pub(super) last_ask_at: Option<Millis>,
    pub(super) mirror_synced: bool,
}

fn commit_records(
    journal: &mut Journal,
    tracker: &mut UnloadTracker,
    transcript: &TranscriptMirror,
    context: &[kalita_core::Json],
    records: Vec<Record>,
    on_event: &mut impl FnMut(Event),
) -> Result<bool, HostError> {
    journal.append(&records)?;
    tracker.apply_all(&records);
    let mirror_err = transcript.write(context).err();
    on_event(Event::Saved(records));
    if let Some(err) = mirror_err {
        on_event(Event::Problem(format!(
            "failed to mirror transcript.json: {err}"
        )));
        return Ok(false);
    }
    Ok(true)
}

fn seed_last_ask_at(replies: u64, model_changed: bool, records: &[Record]) -> Option<Millis> {
    (replies > 0).then(|| {
        if model_changed {
            0
        } else {
            records
                .iter()
                .rev()
                .find_map(|r| match r {
                    Record::User { at, .. } => Some(*at),
                    _ => None,
                })
                .unwrap_or(0)
        }
    })
}

pub(super) fn open_session<W: Wire>(
    layout: &SessionLayout,
    session: Session,
    wire: W,
    config: &HostConfig,
    on_event: &mut impl FnMut(Event),
) -> Result<OpenedSession<W>, HostError> {
    let mut opened = Journal::open(layout)?;
    let transcript = TranscriptMirror::new(layout.clone(), config.transcript);
    let mut tracker = UnloadTracker::default();
    let current_root = layout.project_root().to_string_lossy().into_owned();

    let (core, last_ask_at, mirror_synced) = if opened.records.is_empty() {
        let mut core = Core::new(wire, config.limits);
        let normalized = Session {
            root: current_root,
            ..session
        };
        let step = core.handle(0, Input::Open(normalized));
        if step.ignored || step.records.is_empty() {
            return Err(HostError::Illegal(Illegal(
                "session metadata rejected on open".to_owned(),
            )));
        }
        let synced = commit_records(
            &mut opened.journal,
            &mut tracker,
            &transcript,
            &core.state().context,
            step.records,
            on_event,
        )?;
        (core, None, synced)
    } else {
        let (mut core, recovery_step) = Core::recover(&opened.records, wire, config.limits)?;
        let Some(existing) = core.state().session.clone() else {
            return Err(HostError::Illegal(Illegal(
                "replayed journal has no session metadata".to_owned(),
            )));
        };

        // Validate immutable session identity before folding tracker state or writing records.
        if session.version != VERSION
            || session.format != existing.format
            || session.system != existing.system
            || session.tool != existing.tool
        {
            return Err(HostError::Illegal(Illegal(
                "reopened session metadata does not match existing journal".to_owned(),
            )));
        }
        tracker.apply_all(&opened.records);

        let model_changed = existing.model != session.model;
        let mut mirrored = false;
        let mut synced = false;
        if !recovery_step.records.is_empty() {
            synced = commit_records(
                &mut opened.journal,
                &mut tracker,
                &transcript,
                &core.state().context,
                recovery_step.records,
                on_event,
            )?;
            mirrored = true;
        }

        if existing.root != current_root || model_changed {
            let updated = Session {
                root: current_root,
                model: session.model,
                ..existing
            };
            let open_step = core.handle(0, Input::Open(updated));
            if !open_step.records.is_empty() {
                synced = commit_records(
                    &mut opened.journal,
                    &mut tracker,
                    &transcript,
                    &core.state().context,
                    open_step.records,
                    on_event,
                )?;
                mirrored = true;
            }
        }

        if !mirrored {
            synced = mirror_transcript_nonfatal(&transcript, &core.state().context, on_event);
        }

        // Seed `last_ask_at` from the last recorded `User` timestamp when replies exist,
        // or `0` when switching models so the new model's KV cache is treated as cold.
        let last_ask_at = seed_last_ask_at(core.state().replies, model_changed, &opened.records);
        (core, last_ask_at, synced)
    };

    Ok(OpenedSession {
        journal: opened.journal,
        transcript,
        core,
        tracker,
        last_ask_at,
        mirror_synced,
    })
}
