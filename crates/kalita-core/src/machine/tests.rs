/*!
 * Deterministic unit and regression tests for the `machine` state machine,
 * journal fold invariants, limits, edits, and crash recovery.
 */
mod note;
mod random;
mod support;

use super::*;
use support::{H, L, T, Text, call, fold, host, ran, reply, session, user};

#[test]
fn message_typed_after_interrupt_is_sent() {
    let mut h = H::new(L);
    h.go(user("a"));
    h.go(Input::Reply(0, reply(&["1", "2"])));
    h.go(Input::Interrupt);
    h.go(user("do B"));
    let s = h.go(ran(1, None));
    assert_eq!(s.effects, vec![Effect::Ask(2)]);
    assert!(h.c.state().context.contains(&Json::from("user:do B")));
    h.go(Input::Interrupt);
    assert_eq!(h.c.state().phase, Phase::Idle); // the second Esc really stops
}
#[test]
fn harness_messages_do_not_renew_limits() {
    let mut h = H::new(Limits { turns: 3, ..L });
    h.go(user("a"));
    let mut asks = 1;
    for _ in 0..100 {
        if h.c.state().phase == Phase::Idle {
            h.go(host("unloaded"));
            if h.c.state().phase == Phase::Idle {
                break;
            }
            asks += 1;
        }
        h.go(Input::Fault(h.live(), Fault::Overflow));
    }
    assert_eq!((asks, h.last_stop()), (3, Some(Stop::Limit)));
    assert_eq!(h.go(user("b")).effects.len(), 1); // a person renews them
}
#[test]
fn cost_limit_is_per_run() {
    let mut h = H::new(Limits { cost: 0.4, ..L });
    h.go(user("a"));
    h.go(Input::Reply(0, reply(&["1"])));
    h.go(ran(1, None));
    assert_eq!(h.last_stop(), Some(Stop::Limit));
    assert_eq!(h.go(user("b")).effects, vec![Effect::Ask(2)]);
    assert_eq!(h.c.state().total.cost, Some(0.5));
}
#[test]
fn non_finite_cost_is_sanitized_and_nan_limit_stops() {
    let mut h = H::new(L);
    h.go(user("a"));
    let mut r = reply(&["1"]);
    r.usage.cost = Some(f64::NAN);
    h.go(Input::Reply(0, r));
    h.go(ran(1, None));
    assert_eq!(h.c.state().total.cost, None);
    assert_eq!(h.c.state().last.cost, None);
    assert_eq!(h.c.state().run_cost, 0.0);

    let mut h_nan = H::new(Limits {
        cost: f64::NAN,
        ..L
    });
    h_nan.go(user("a"));
    assert_eq!(h_nan.last_stop(), Some(Stop::Limit));
}
#[test]
fn huge_edit_is_undone_on_overflow_but_useful_one_is_kept() {
    let mut h = H::new(L);
    h.go(user("a"));
    h.go(Input::Reply(0, reply(&["1"])));
    h.go(ran(1, Some(vec!["HUGE".repeat(99).into()])));
    assert_eq!(
        h.go(Input::Fault(2, Fault::Overflow)).effects,
        vec![Effect::Ask(3)]
    );
    assert_eq!(h.c.state().context[0], "user:a");
    h.go(Input::Reply(3, reply(&["2"])));
    h.go(ran(4, Some(vec!["user:s".into()])));
    h.go(Input::Fault(5, Fault::Overflow));
    assert_eq!(
        (h.last_stop(), h.c.state().context[0].t()),
        (Some(Stop::Overflow), "user:s")
    );
}
#[test]
fn rejected_edit_goes_back_but_keeps_new_results() {
    let mut h = H::new(L);
    h.go(user("task"));
    h.go(Input::Reply(0, reply(&["1"])));
    h.go(ran(1, Some(vec!["broken".into()])));
    assert!(h.c.state().edited);
    assert_eq!(
        h.go(Input::Fault(2, Fault::Rejected("400".into()))).effects,
        vec![Effect::Ask(3)]
    );
    assert!(!h.c.state().edited);
    assert_eq!(
        &h.c.state().context[..4],
        ["user:task", "text", "call:1", "result:1:Ok:"]
    );
    h.go(Input::Fault(3, Fault::Rejected("400".into())));
    assert_eq!(h.last_stop(), Some(Stop::Fault)); // no endless loop
}
#[test]
fn impossible_journals_are_refused() {
    assert!(Core::recover(&[], T, L).is_err());
    let mut h = H::new(L);
    h.go(user("a"));
    h.go(Input::Reply(0, reply(&["1", "2"])));
    h.go(ran(1, None));
    h.go(ran(2, None));
    h.go(Input::Reply(3, reply(&[])));
    assert!(fold(&h.j).is_ok());
    for i in 0..h.j.len() {
        let mut j = h.j.clone();
        let r = j.remove(i);
        // Losing the final reply looks like a failed request; journal.rs catches it by checksum.
        let last_reply = matches!(&r, Record::Reply(r) if r.calls.is_empty());
        if i + 1 < h.j.len() && !last_reply {
            assert!(fold(&j).is_err(), "losing {r:?} was not noticed");
        }
    }
}
#[test]
fn format_system_and_tool_are_fixed_and_unopened_core_ignores_inputs() {
    let mut fresh = Core::new(T, L);
    assert!(fresh.handle(0, user("early")).ignored);
    assert!(fresh.handle(0, Input::Edit(vec!["x".into()])).ignored);
    assert!(
        fresh
            .handle(
                0,
                Input::Open(Session {
                    version: 2,
                    ..session("a")
                })
            )
            .ignored
    );

    let mut h = H::new(L);
    assert!(h.go(Input::Open(session("b"))).ignored);
    assert!(
        h.go(Input::Open(Session {
            system: "other".into(),
            ..session("a")
        }))
        .ignored
    );
    assert!(
        h.go(Input::Open(Session {
            tool: "other".into(),
            ..session("a")
        }))
        .ignored
    );
    assert!(
        h.go(Input::Open(Session {
            version: 2,
            ..session("a")
        }))
        .ignored
    );
    assert!(
        !h.go(Input::Open(Session {
            model: "m2".into(),
            root: "/new".into(),
            ..session("a")
        }))
        .ignored
    );
}
#[test]
fn unfinished_replies_are_not_success() {
    for (f, want) in [
        (Finish::Truncated, Stop::Truncated),
        (Finish::Refused("no".into()), Stop::Refused),
        (Finish::ContextFull, Stop::Overflow),
        (Finish::Complete, Stop::Done),
    ] {
        let mut h = H::new(L);
        h.go(user("a"));
        h.go(Input::Reply(
            0,
            Reply {
                finish: f,
                ..reply(&[])
            },
        ));
        assert_eq!(
            (h.last_stop(), &h.c.state().phase),
            (Some(want), &Phase::Idle)
        );
    }
}
#[test]
fn refused_and_truncated_stop_even_with_queued_message() {
    for (f, want) in [
        (Finish::Refused("no".into()), Stop::Refused),
        (Finish::Truncated, Stop::Truncated),
    ] {
        let mut h = H::new(L);
        h.go(user("a"));
        h.go(user("queued"));
        let s = h.go(Input::Reply(
            0,
            Reply {
                finish: f,
                ..reply(&[])
            },
        ));
        assert_eq!(s.effects, [] as [Effect; 0]);
        assert_eq!(
            (h.last_stop(), &h.c.state().phase),
            (Some(want), &Phase::Idle)
        );
    }
}
#[test]
fn meter_shows_totals_and_time_after_the_person() {
    let mut h = H::new(L);
    h.c.handle(0, user("ignored")); // starts the clock at 0
    let mut r1 = reply(&["1"]);
    r1.usage.cached = 5; // greater than input=1: should clamp to 100%
    h.c.handle(1, Input::Reply(0, r1));
    h.c.handle(1, ran(1, None));
    assert!(
        h.c.state()
            .context
            .last()
            .unwrap()
            .t()
            .contains("100% cached")
    );
    h.c.handle(1, Input::Reply(2, reply(&["2"])));
    h.c.handle(1, user("queued"));
    h.c.handle(180_000, ran(3, None));
    let n = h.c.state().context.len();
    assert_eq!(h.c.state().context[n - 2], "user:queued");
    // The queued human message restarts the run, so time counts from it.
    assert_eq!(
        h.c.state().context[n - 1],
        "note:[harness] turn 0 | context 0/1000 tokens | last request $0.50, 0% cached | total in 2 (cached 5) out 2 | $1.00 | 2 min elapsed"
    );
}
#[test]
fn unknown_price_is_never_partial() {
    let mut h = H::new(L);
    let empty_free = |ids: &[&str]| Reply {
        usage: Usage::default(),
        ..reply(ids)
    };
    h.go(user("a"));
    h.go(Input::Reply(0, empty_free(&["1"])));
    h.go(ran(1, None));
    h.go(Input::Reply(2, reply(&["2"])));
    h.go(ran(3, None));
    assert_eq!(h.c.state().total.cost, None);
}
#[test]
fn crash_names_the_partial_output() {
    let mut h = H::new(L);
    h.go(user("a"));
    h.go(Input::Reply(0, reply(&["1", "2"])));
    let (c, s) = Core::recover(&h.j, T, L).unwrap();
    assert_eq!(s.effects, [] as [Effect; 0]);
    assert!(
        c.state().context[4].t().starts_with("result:1:Unknown")
            && c.state().context[4].t().contains("out/0001_x.txt")
    );
    assert!(c.state().context[5].t().starts_with("result:2:NotRun"));
}
#[test]
fn names() {
    let n = |t, command: &str, label: Option<&str>| {
        out_name(
            t,
            &Call {
                command: Ok(command.into()),
                label: label.map(Into::into),
                ..call("1")
            },
        )
    };
    assert_eq!(n(42, "x", Some("Cargo test")), "out/0042_cargo-test.txt");
    assert_eq!(
        n(7, "ls -la ../../etc/passwd", None),
        "out/0007_ls-la-etc-passwd.txt"
    );
    assert_eq!(n(8, "cargo test", Some("тест")), "out/0008_cargo-test.txt");
    assert_eq!(n(9, "..", Some("../..")), "out/0009_command.txt");
}
#[test]
fn accepted_edit_is_final() {
    let mut h = H::new(L);
    h.go(user("a"));
    h.go(Input::Reply(0, reply(&["1"])));
    h.go(ran(1, Some(vec!["pruned".into()])));
    h.go(Input::Reply(2, reply(&["2"])));
    h.go(ran(3, Some(vec!["bad-second".into()])));
    h.go(Input::Fault(4, Fault::Rejected("other".into())));
    assert!(h.c.state().edited);
    assert_eq!(h.c.state().context[0].t(), "pruned");
    h.go(Input::Fault(5, Fault::Rejected("other".into())));
    assert_eq!(
        (h.last_stop(), h.c.state().context[0].t()),
        (Some(Stop::Fault), "pruned")
    );
}
#[test]
fn message_sent_while_the_model_was_finishing_is_answered() {
    let mut h = H::new(L);
    h.go(user("a"));
    h.go(user("b"));
    assert_eq!(
        h.go(Input::Reply(0, reply(&[]))).effects,
        vec![Effect::Ask(1)]
    );
}
#[test]
fn harness_notes_come_after_the_person() {
    let mut h = H::new(L);
    h.go(user("a"));
    h.go(Input::Reply(0, reply(&["1"])));
    h.go(ran(1, Some(vec!["bad".into()])));
    h.go(user("queued"));
    h.go(Input::Fault(2, Fault::Rejected("400".into())));
    let c = &h.c.state().context;
    let at = |p: &str| c.iter().position(|i| i.t().starts_with(p)).unwrap();
    assert!(at("user:queued") < at("note:[harness] your context edit was undone"));
}
#[test]
fn unreadable_command_cannot_begin() {
    let mut h = H::new(L);
    h.go(user("a"));
    let mut r = reply(&["1"]);
    r.calls[0].command = Err("bad json".into());
    let mut s = h.c.state().clone();
    s.apply(&Record::Reply(r.clone())).unwrap();
    assert!(
        s.apply(&Record::Begin {
            ticket: 1,
            out: "o".into()
        })
        .is_err()
    );
    assert_eq!(h.go(Input::Reply(0, r)).effects, vec![Effect::Ask(1)]);
}
#[test]
fn silent_loss_of_the_cache_is_noticed() {
    let mut h = H::new(L);
    let with = |ids: &[&str], input, cached| Reply {
        usage: Usage {
            input,
            cached,
            ..Default::default()
        },
        ..reply(ids)
    };
    h.go(user("a"));
    h.go(Input::Reply(0, with(&["1"], 1000, 0)));
    assert_eq!(h.c.state().missed, 0); // nothing to reuse yet
    h.go(ran(1, None));
    h.go(Input::Reply(2, with(&["2"], 1500, 1000)));
    assert_eq!(h.c.state().missed, 0);
    h.go(ran(3, None));
    h.go(Input::Reply(4, with(&["3"], 1800, 0)));
    assert_eq!(h.c.state().missed, 1500);
    h.go(ran(5, Some(vec!["short".into()])));
    h.go(Input::Reply(6, with(&["4"], 100, 0)));
    assert_eq!(h.c.state().missed, 0); // our own edit
}
#[test]
fn reformatted_transcript_is_not_an_edit() {
    let item: Json = serde_json::from_str(r#"{"role":"user","n":0.1,"text":"\u043f\n"}"#).unwrap();
    let same: Json =
        serde_json::from_str("{\n \"text\": \"п\\n\",  \"n\": 1e-1, \"role\": \"user\" }").unwrap();
    let mut h = H::new(L);
    h.go(Input::User {
        text: String::new(),
        item: item.clone(),
        human: true,
    });
    h.go(Input::Reply(0, reply(&["1"])));
    h.go(ran(1, Some(vec![same.clone()])));
    assert!(!h.c.state().edited);
    h.go(Input::Interrupt);
    let mut v = h.c.state().context.clone();
    v[0] = same;
    v.push("new".into());
    h.go(Input::Edit(v));
    assert_eq!(h.c.state().context[0].to_string(), item.to_string());
    assert!(matches!(h.j.last(), Some(Record::Edit { items, .. }) if items.len() == 1));
}
#[test]
fn identical_context_from_outside_is_ignored() {
    let mut h = H::new(L);
    let same = h.c.state().context.clone();
    let s = h.go(Input::Edit(same));
    assert!(s.ignored && s.records.is_empty());
}
#[test]
fn journal_text_is_stable() {
    // A change here means old sessions no longer open: raise VERSION and think twice.
    let r = [
        Record::Open(session("a")),
        Record::Begin {
            ticket: 1,
            out: "out/0001_x.txt".into(),
        },
        Record::Cancel,
        Record::Reply(reply(&["1"])),
        Record::Stop {
            why: Stop::Done,
            detail: String::new(),
        },
    ];
    assert_eq!(
        serde_json::to_string(&r).unwrap(),
        concat!(
            r#"[{"Open":{"version":1,"format":"a","model":"m","root":"/p","system":"s","tool":"t","parent":null}},"#,
            r#"{"Begin":{"ticket":1,"out":"out/0001_x.txt"}},"Cancel","#,
            r#"{"Reply":{"items":["text","call:1"],"text":"","calls":[{"id":"1","command":{"Ok":"x"},"timeout_s":null,"label":null}],"finish":"Complete","#,
            r#""usage":{"context":0,"input":1,"cached":0,"cache_write":0,"output":1,"cost":0.5}}},"#,
            r#"{"Stop":{"why":"Done","detail":""}}]"#
        )
    );
}
#[test]
fn harness_first_message_sets_started_without_resetting_limits() {
    let mut h = H::new(L);
    h.go(host("spawn"));
    assert_eq!(h.c.state().started, 60_000);
    h.go(Input::Reply(0, reply(&["1"])));
    h.go(ran(1, None));
    let s = h.c.handle(240_000, host("follow-up"));
    h.j.extend(s.records);
    assert_eq!(fold(&h.j).as_ref(), Ok(h.c.state()));
    assert_eq!(h.c.state().started, 60_000);
    assert!(
        h.c.state()
            .context
            .iter()
            .any(|i| i.t().contains("0 min elapsed"))
    );
}
#[test]
fn overflowing_edit_bounds_are_rejected() {
    let bad = Record::Edit {
        head: usize::MAX,
        tail: 1,
        items: vec![],
    };
    let mut state = State::default();
    state.apply(&Record::Open(session("a"))).unwrap();
    assert!(matches!(state.apply(&bad), Err(Illegal(_))));
    assert!(matches!(
        Core::recover(&[Record::Open(session("a")), bad], T, L),
        Err(Illegal(_))
    ));
}
