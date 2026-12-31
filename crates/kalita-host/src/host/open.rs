/*!
 * Session bootstrap and crash recovery helper for `Host::open`: replays
 * `journal.jsonl` into `Core` and `UnloadTracker`, validates session metadata
 * on reopen, persists recovery and moved-root/model-change `Record::Open`
 * entries, seeds `last_ask_at`, and mirrors `work/transcript.json`.
 */
use crate::{
    host::{
        Host,
        policy::mirror_transcript_nonfatal,
        types::{Clock, HostConfig, HostError, system_millis},
    },
    journal::Journal,
    layout::SessionLayout,
    transcript::TranscriptMirror,
    unload::UnloadTracker,
};
use kalita_core::{
    Core, Illegal, Input, Millis, Record, Session, VERSION, Wire,
    ports::{Event, Executor, Model},
};
use std::{
    collections::HashMap,
    sync::{Arc, mpsc},
};

struct OpenedSession<W: Wire> {
    journal: Journal,
    transcript: TranscriptMirror,
    core: Core<W>,
    tracker: UnloadTracker,
    last_ask_at: Option<Millis>,
    mirror_synced: bool,
    replay: Vec<Record>,
}

impl<W: Wire, M: Model + 'static, E: Executor + 'static> Host<W, M, E> {
    /// Open a new or existing session under `layout`.
    ///
    /// Acquires `session.lock`, replays and validates `journal.jsonl`, recovers
    /// any interrupted crash state, validates session identity on reopen,
    /// records a moved project root or model change via `Record::Open`, and
    /// mirrors `work/transcript.json`.
    pub fn open(
        layout: SessionLayout,
        session: Session,
        wire: W,
        model: Arc<M>,
        executor: Arc<E>,
        config: HostConfig,
        on_event: impl FnMut(Event),
    ) -> Result<Self, HostError> {
        Self::open_with_replay(layout, session, wire, model, executor, config, on_event)
            .map(|(host, _)| host)
    }

    /// Open a new or existing session under `layout`, also returning the
    /// pre-existing replayed `journal.jsonl` records before any newly appended
    /// `Record::Open` or crash-recovery records emitted via `on_event`.
    ///
    /// Callers driving a UI should buffer events received in `on_event` until
    /// `open_with_replay` returns, emit `SessionLoaded { replay, .. }` first,
    /// and then forward the buffered `on_event` items so recovery/reopen
    /// records apply after the replay boundary.
    pub fn open_with_replay(
        layout: SessionLayout,
        session: Session,
        wire: W,
        model: Arc<M>,
        executor: Arc<E>,
        config: HostConfig,
        mut on_event: impl FnMut(Event),
    ) -> Result<(Self, Vec<Record>), HostError> {
        let clock: Clock = Arc::new(system_millis);
        let opened = open_session(&layout, session, wire, &config, &mut on_event)?;
        let (tx, rx) = mpsc::channel();
        let host = Self {
            layout,
            journal: opened.journal,
            transcript: opened.transcript,
            core: opened.core,
            tracker: opened.tracker,
            model,
            executor,
            config,
            clock,
            tx,
            rx,
            workers: HashMap::new(),
            last_ask_at: opened.last_ask_at,
            mirror_synced: opened.mirror_synced,
            overflow_retried: false,
            poisoned: false,
        };
        Ok((host, opened.replay))
    }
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

fn open_session<W: Wire>(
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
        replay: opened.records,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        runner::{BashRunner, RunnerConfig},
        unload::UnloadMode,
    };
    use kalita_core::{
        Call, Fault, Finish, Json, Limits, Reply, RunStatus, Stop, Usage,
        ports::{Live, Request},
    };
    use serde_json::json;
    use std::path::Path;
    use tempfile::tempdir;

    struct DummyWire;
    impl Wire for DummyWire {
        fn result(&self, call: &Call, status: RunStatus, text: &str) -> Json {
            json!({"id": call.id, "text": text, "status": format!("{status:?}")})
        }
        fn note(&self, text: &str) -> Json {
            json!({"role": "note", "text": text})
        }
    }

    struct SingleReplyModel;
    impl Model for SingleReplyModel {
        fn ask(
            &self,
            _: &Request,
            _: &kalita_core::ports::Cancel,
            _: &dyn Fn(Live),
        ) -> Result<Reply, Fault> {
            Ok(Reply {
                items: vec![json!({"role": "assistant", "content": "ok"})],
                text: "ok".to_owned(),
                calls: Vec::new(),
                finish: Finish::Complete,
                usage: Usage::default(),
            })
        }
    }

    fn base_session(root: &Path) -> Session {
        Session {
            version: VERSION,
            format: "test".to_owned(),
            model: "test-model".to_owned(),
            root: root.to_string_lossy().into_owned(),
            system: "sys".to_owned(),
            tool: json!({"name": "bash"}),
            parent: None,
        }
    }

    fn base_config() -> HostConfig {
        let mut cfg = HostConfig {
            limits: Limits {
                turns: 8,
                cost: 10.0,
                window: 100_000,
            },
            ..HostConfig::default()
        };
        cfg.unload.mode = UnloadMode::Off;
        cfg
    }

    #[test]
    fn open_with_replay_fresh_and_clean_reopen() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempdir()?;
        let layout = SessionLayout::prepare(dir.path(), "open_replay")?;
        let session = base_session(layout.project_root());
        let exec = Arc::new(BashRunner::new(layout.clone(), RunnerConfig::default()));

        // Fresh open: empty replay, Record::Open emitted via on_event.
        let mut fresh_events = Vec::new();
        let (mut host, fresh_replay) = Host::open_with_replay(
            layout.clone(),
            session.clone(),
            DummyWire,
            Arc::new(SingleReplyModel),
            exec.clone(),
            base_config(),
            |e| fresh_events.push(e),
        )?;
        host = host.with_clock(|| 1);
        assert_eq!(fresh_replay.len(), 0);
        assert!(fresh_events.iter().any(|e| {
            matches!(e, Event::Saved(rs) if matches!(rs.as_slice(), [Record::Open(_)]))
        }));
        host.run_user(
            "hi".to_owned(),
            json!({"role": "user", "content": "hi"}),
            true,
            |_| {},
        )?;
        drop(host);

        // Clean reopen: replay has full history, no duplicate on_event records.
        let mut reopen_events = Vec::new();
        let (host2, clean_replay) = Host::open_with_replay(
            layout.clone(),
            session.clone(),
            DummyWire,
            Arc::new(SingleReplyModel),
            exec.clone(),
            base_config(),
            |e| reopen_events.push(e),
        )?;
        assert!(clean_replay.len() >= 4);
        assert!(matches!(clean_replay[0], Record::Open(_)));
        assert_eq!(reopen_events.len(), 0);
        drop(host2);

        // Model-change reopen: replay has pre-reopen history; new Record::Open arrives via on_event.
        let mut model_change_events = Vec::new();
        let mut changed_session = session;
        changed_session.model = "new-model".to_owned();
        let (_host3, model_replay) = Host::open_with_replay(
            layout,
            changed_session,
            DummyWire,
            Arc::new(SingleReplyModel),
            exec,
            base_config(),
            |e| model_change_events.push(e),
        )?;
        assert_eq!(model_replay.len(), clean_replay.len());
        assert!(model_change_events.iter().any(|e| {
            matches!(
                e,
                Event::Saved(rs)
                    if matches!(rs.as_slice(), [Record::Open(s)] if s.model == "new-model")
            )
        }));
        Ok(())
    }

    #[test]
    fn open_with_replay_crash_recovery() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempdir()?;
        let crash_layout = SessionLayout::prepare(dir.path(), "open_replay_crash")?;
        let crash_session = base_session(crash_layout.project_root());
        let exec = Arc::new(BashRunner::new(
            crash_layout.clone(),
            RunnerConfig::default(),
        ));
        Journal::open(&crash_layout)?.journal.append(&[
            Record::Open(crash_session.clone()),
            Record::User {
                text: "run".to_owned(),
                item: json!({"role": "user", "content": "run"}),
                human: true,
                at: 1,
            },
            Record::Ask {
                ticket: 0,
                meter: None,
            },
            Record::Reply(Reply {
                items: vec![json!({"role": "assistant", "content": "run"})],
                text: "run".to_owned(),
                calls: vec![Call {
                    id: "c1".to_owned(),
                    command: Ok("echo hi".to_owned()),
                    timeout_s: None,
                    label: None,
                }],
                finish: Finish::Complete,
                usage: Usage::default(),
            }),
            Record::Begin {
                ticket: 1,
                out: "out/0001_echo-hi.txt".to_owned(),
            },
        ])?;

        let mut crash_events = Vec::new();
        let (_host, crash_replay) = Host::open_with_replay(
            crash_layout,
            crash_session,
            DummyWire,
            Arc::new(SingleReplyModel),
            exec,
            base_config(),
            |e| crash_events.push(e),
        )?;
        assert_eq!(crash_replay.len(), 5);
        assert!(matches!(crash_replay.last(), Some(Record::Begin { .. })));
        let saved: Vec<&Record> = crash_events
            .iter()
            .flat_map(|e| match e {
                Event::Saved(rs) => rs.as_slice(),
                _ => &[],
            })
            .collect();
        assert!(saved.iter().any(|r| matches!(
            r,
            Record::End {
                status: RunStatus::Unknown,
                ..
            }
        )));
        assert!(saved.iter().any(|r| matches!(
            r,
            Record::Stop {
                why: Stop::Crash,
                ..
            }
        )));
        Ok(())
    }
}
