/*!
 * Deterministic unit tests for `Input::UserWithNote` atomic human-turn +
 * untrusted harness-note recording, limits, queuing, and crash recovery.
 */
use super::super::*;
use super::support::{H, L, T, Text, fold, host, ran, reply, reread, user};

fn user_with_note(text: &str, note: &str) -> Input {
    Input::UserWithNote {
        text: text.into(),
        item: format!("user:{text}").into(),
        note_text: note.into(),
        note_item: format!("host:{note}").into(),
    }
}

#[test]
fn user_with_note_ignored_before_open() {
    assert_eq!(VERSION, 1);
    let mut fresh = Core::new(T, L);
    let s = fresh.handle(0, user_with_note("early", "mem"));
    assert!(s.ignored);
    assert_eq!(s.records, [] as [Record; 0]);
    assert_eq!(s.effects, [] as [Effect; 0]);
    assert_eq!(fresh.state().phase, Phase::Idle);
}

#[test]
fn user_with_note_from_idle_is_atomic_and_preserves_cache_prefix() {
    let mut h = H::new(L);
    let s1 = h.go(user_with_note("hi", "mem1"));
    assert!(!s1.ignored);
    assert_eq!(
        s1.records,
        vec![
            Record::User {
                text: "hi".into(),
                item: "user:hi".into(),
                human: true,
                at: 60_000,
            },
            Record::User {
                text: "mem1".into(),
                item: "host:mem1".into(),
                human: false,
                at: 60_000,
            },
            Record::Ask {
                ticket: 0,
                meter: None,
            },
        ]
    );
    assert_eq!(s1.effects, vec![Effect::Ask(0)]);
    assert_eq!(h.c.state().phase, Phase::Asking(0));
    assert_eq!(h.c.state().context, vec!["user:hi", "host:mem1"]);
    assert!(!h.c.state().edited);

    h.go(Input::Reply(0, reply(&[])));
    assert_eq!(h.c.state().phase, Phase::Idle);
    assert!(h.c.state().same_start);
    assert!(!h.c.state().edited);

    let s2 = h.go(user_with_note("next", "mem2"));
    assert!(!s2.ignored);
    assert_eq!(
        s2.records,
        vec![
            Record::User {
                text: "next".into(),
                item: "user:next".into(),
                human: true,
                at: 60_000,
            },
            Record::User {
                text: "mem2".into(),
                item: "host:mem2".into(),
                human: false,
                at: 60_000,
            },
            Record::Ask {
                ticket: 1,
                meter: None,
            },
        ]
    );
    assert_eq!(s2.effects, vec![Effect::Ask(1)]);
    assert!(h.c.state().same_start);
    assert!(!h.c.state().edited);
    assert!(
        !h.j.iter()
            .any(|r| matches!(r, Record::Edit { .. } | Record::Revert { .. }))
    );
    assert_eq!(
        h.c.state().context,
        vec!["user:hi", "host:mem1", "text", "user:next", "host:mem2"]
    );
}

#[test]
fn user_with_note_resets_limits_via_human_turn_not_note() {
    let mut h = H::new(Limits {
        turns: 1,
        cost: 0.4,
        ..L
    });
    h.go(user("a"));
    h.go(Input::Reply(0, reply(&["1"])));
    h.go(ran(1, None));
    assert_eq!(h.last_stop(), Some(Stop::Limit));
    assert_eq!(h.c.state().phase, Phase::Idle);
    assert_eq!(h.c.state().turns, 1);

    // A standalone `human: false` note does not renew limits.
    let s_host = h.go(host("still-capped"));
    assert_eq!(s_host.effects, [] as [Effect; 0]);
    assert_eq!(h.last_stop(), Some(Stop::Limit));
    assert_eq!(h.c.state().phase, Phase::Idle);

    // `UserWithNote` resets limits via its `human: true` record, and its
    // `human: false` note does not disturb `started` or add an extra ask.
    let s = h.c.handle(120_000, user_with_note("b", "mem"));
    h.j.extend(s.records.iter().cloned());
    assert_eq!(fold(&h.j).as_ref(), Ok(h.c.state()));
    assert_eq!(s.effects, vec![Effect::Ask(2)]);
    assert_eq!(h.c.state().turns, 1);
    assert_eq!(h.c.state().run_cost, 0.0);
    assert_eq!(h.c.state().started, 120_000);

    // After hitting the turn limit again, `human: false` cannot reset it.
    h.go(Input::Reply(2, reply(&["2"])));
    h.go(ran(3, None));
    assert_eq!(h.last_stop(), Some(Stop::Limit));
    assert_eq!(h.go(host("no-reset")).effects, [] as [Effect; 0]);
}

#[test]
fn user_with_note_queued_mid_turn_and_replayed_on_recovery() {
    let mut h = H::new(L);
    h.go(user("a"));
    assert_eq!(h.c.state().phase, Phase::Asking(0));

    // Queued while Asking: no extra Effect::Ask, both records batched atomically.
    let s_ask = h.go(user_with_note("queued-ask", "mem-ask"));
    assert!(!s_ask.ignored);
    assert_eq!(s_ask.records.len(), 2);
    assert_eq!(s_ask.effects, [] as [Effect; 0]);
    assert_eq!(h.c.state().phase, Phase::Asking(0));
    assert_eq!(h.c.state().inbox, vec!["user:queued-ask", "host:mem-ask"]);

    // Crash recovery while Asking replays and settles both records in order.
    let (rec_ask, step_ask) = Core::recover(&reread(&h.j), T, L).unwrap();
    assert_eq!(step_ask.effects, [] as [Effect; 0]);
    assert_eq!(rec_ask.state().phase, Phase::Idle);
    assert_eq!(
        rec_ask.state().context,
        vec!["user:a", "user:queued-ask", "host:mem-ask"]
    );
    let mut recovered_j = h.j.clone();
    recovered_j.extend(step_ask.records);
    assert_eq!(fold(&recovered_j).as_ref(), Ok(rec_ask.state()));

    // Normal completion of Asking settles the queued turn + note into one Ask.
    let s_reply = h.go(Input::Reply(0, reply(&[])));
    assert_eq!(s_reply.effects, vec![Effect::Ask(1)]);
    assert_eq!(h.c.state().phase, Phase::Asking(1));
    assert!(h.c.state().same_start);
    assert!(!h.c.state().edited);
    assert_eq!(
        &h.c.state().context[..4],
        ["user:a", "text", "user:queued-ask", "host:mem-ask"]
    );

    // Queued while Running: waits for Ran, then settles in order.
    h.go(Input::Reply(1, reply(&["1"])));
    assert!(matches!(h.c.state().phase, Phase::Running(2, _)));
    let queued_step = h.go(user_with_note("queued-run", "mem-run"));
    assert!(!queued_step.ignored);
    assert_eq!(queued_step.records.len(), 2);
    assert_eq!(queued_step.effects, [] as [Effect; 0]);
    assert!(matches!(h.c.state().phase, Phase::Running(2, _)));

    // Crash recovery while Running marks command Unknown and preserves turn + note.
    let (rec_run, step_run) = Core::recover(&reread(&h.j), T, L).unwrap();
    assert_eq!(step_run.effects, [] as [Effect; 0]);
    assert_eq!(rec_run.state().phase, Phase::Idle);
    let n = rec_run.state().context.len();
    assert!(
        rec_run.state().context[n - 3]
            .t()
            .starts_with("result:1:Unknown:")
    );
    assert_eq!(
        &rec_run.state().context[n - 2..],
        ["user:queued-run", "host:mem-run"]
    );
    let mut recovered_run_j = h.j.clone();
    recovered_run_j.extend(step_run.records);
    assert_eq!(fold(&recovered_run_j).as_ref(), Ok(rec_run.state()));

    // Normal completion of Running emits a single Ask with result, user, note, meter.
    let finished_step = h.go(ran(2, None));
    assert_eq!(finished_step.effects, vec![Effect::Ask(3)]);
    let ctx = &h.c.state().context;
    let m = ctx.len();
    assert_eq!(ctx[m - 4], "result:1:Ok:");
    assert_eq!(ctx[m - 3], "user:queued-run");
    assert_eq!(ctx[m - 2], "host:mem-run");
    assert!(ctx[m - 1].t().starts_with("note:[harness]"));
    assert!(h.c.state().same_start);
    assert!(!h.c.state().edited);
}

#[test]
fn user_with_note_against_exhausted_limit_stops_atomically() {
    let mut h = H::new(Limits { turns: 0, ..L });
    let s = h.go(user_with_note("hi", "mem"));
    assert!(!s.ignored);
    assert_eq!(s.effects, [] as [Effect; 0]);
    assert_eq!(h.c.state().phase, Phase::Idle);
    assert_eq!(
        s.records,
        vec![
            Record::User {
                text: "hi".into(),
                item: "user:hi".into(),
                human: true,
                at: 60_000,
            },
            Record::User {
                text: "mem".into(),
                item: "host:mem".into(),
                human: false,
                at: 60_000,
            },
            Record::Stop {
                why: Stop::Limit,
                detail: String::new(),
            },
        ]
    );
}
