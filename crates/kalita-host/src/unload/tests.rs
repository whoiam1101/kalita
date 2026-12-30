/*!
 * Unit tests for `kalita_host::unload::UnloadTracker`: verifies 1-to-1 record
 * folding, last-three output protection, `Edit`/`Revert` restoration, skipping
 * `RunStatus::Unknown` and `RunStatus::Denied`, and preserving untouched
 * outputs inside non-adjacent `Record::Edit` spans.
 */
use super::*;
use kalita_core::{Core, Finish, Input, Limits, Phase, Reply, Session, Usage, VERSION};
use serde_json::json;
use std::error::Error;

struct UnitWire;
impl Wire for UnitWire {
    fn result(&self, call: &Call, status: RunStatus, text: &str) -> Json {
        json!({
            "role": "tool",
            "call_id": call.id,
            "status": format!("{status:?}"),
            "content": text,
        })
    }

    fn note(&self, text: &str) -> Json {
        json!({"role": "note", "content": text})
    }
}

fn test_session() -> Session {
    Session {
        version: VERSION,
        format: "test".to_owned(),
        model: "fake".to_owned(),
        root: "/tmp/proj".to_owned(),
        system: "sys".to_owned(),
        tool: json!({"name": "bash"}),
        parent: None,
    }
}

fn run_call_turn(
    core: &mut Core<UnitWire>,
    tracker: &mut UnloadTracker,
    id: &str,
    status: RunStatus,
    output_text: &str,
) {
    let Phase::Asking(ticket) = core.state().phase else {
        panic!("expected Phase::Asking, got {:?}", core.state().phase);
    };
    let reply = Reply {
        items: vec![json!({"role": "assistant", "id": id})],
        text: String::new(),
        calls: vec![Call {
            id: id.to_owned(),
            command: Ok(format!("echo {id}")),
            timeout_s: None,
            label: Some(id.to_owned()),
        }],
        finish: Finish::Complete,
        usage: Usage::default(),
    };
    let step = core.handle(100, Input::Reply(ticket, reply));
    tracker.apply_all(&step.records);

    let Phase::Running(run_ticket, _) = core.state().phase else {
        panic!("expected Phase::Running, got {:?}", core.state().phase);
    };
    let step = core.handle(
        200,
        Input::Ran {
            ticket: run_ticket,
            status,
            text: output_text.to_owned(),
            edit: None,
        },
    );
    tracker.apply_all(&step.records);
}

fn finish_turn(core: &mut Core<UnitWire>, tracker: &mut UnloadTracker) {
    let Phase::Asking(ticket) = core.state().phase else {
        panic!("expected Phase::Asking, got {:?}", core.state().phase);
    };
    let step = core.handle(
        300,
        Input::Reply(
            ticket,
            Reply {
                items: vec![json!({"role": "assistant", "content": "done"})],
                text: "done".to_owned(),
                calls: vec![],
                finish: Finish::Complete,
                usage: Usage::default(),
            },
        ),
    );
    tracker.apply_all(&step.records);
}

fn start_core() -> (Core<UnitWire>, UnloadTracker) {
    let limits = Limits {
        turns: 20,
        cost: 100.0,
        window: 200_000,
    };
    let mut core = Core::new(UnitWire, limits);
    let mut tracker = UnloadTracker::default();
    let step = core.handle(0, Input::Open(test_session()));
    tracker.apply_all(&step.records);
    let step = core.handle(
        10,
        Input::User {
            text: "go".to_owned(),
            item: json!({"role": "user", "content": "go"}),
            human: true,
        },
    );
    tracker.apply_all(&step.records);
    (core, tracker)
}

#[test]
fn tracker_protects_last_three_outputs_and_respects_edit_revert() -> Result<(), Box<dyn Error>> {
    let (mut core, mut tracker) = start_core();
    let big = "x".repeat(40_000);
    for i in 0..5 {
        run_call_turn(
            &mut core,
            &mut tracker,
            &format!("c{i}"),
            RunStatus::Ok,
            &big,
        );
    }
    finish_turn(&mut core, &mut tracker);
    assert_eq!(tracker.len(), core.state().context.len());

    let unloaded = tracker
        .overflow_unload(&core.state().context, &UnitWire)
        .ok_or("expected overflow unload")?;
    let unloaded_count = unloaded
        .iter()
        .filter(|item| item.to_string().contains("[unloaded: full output"))
        .count();
    assert_eq!(unloaded_count, 2);

    let price = Price {
        input: 4.0,
        cached: 0.2,
        cache_write: 5.0,
        output: 20.0,
    };
    let decision = tracker
        .plan_unload(&core.state().context, &UnitWire, &price, true)
        .ok_or("expected cold plan decision")?;
    let plan_unloaded = decision
        .edited_context
        .iter()
        .filter(|item| item.to_string().contains("[unloaded: full output"))
        .count();
    assert_eq!(plan_unloaded, 2);

    let edit_step = core.handle(400, Input::Edit(unloaded));
    tracker.apply_all(&edit_step.records);
    assert_eq!(
        tracker.overflow_unload(&core.state().context, &UnitWire),
        None
    );

    let user_step = core.handle(
        500,
        Input::User {
            text: "next".to_owned(),
            item: json!({"role": "user", "content": "next"}),
            human: true,
        },
    );
    tracker.apply_all(&user_step.records);
    let Phase::Asking(t) = core.state().phase else {
        return Err(format!("expected Asking, got {:?}", core.state().phase).into());
    };
    let revert_step = core.handle(
        600,
        Input::Fault(t, kalita_core::Fault::Rejected("bad".into())),
    );
    tracker.apply_all(&revert_step.records);
    assert_eq!(tracker.len(), core.state().context.len());
    assert!(
        tracker
            .overflow_unload(&core.state().context, &UnitWire)
            .is_some()
    );
    Ok(())
}

fn unloaded_ids(ctx: &[Json]) -> Vec<&str> {
    ctx.iter()
        .filter(|v| {
            v["content"]
                .as_str()
                .is_some_and(|s| s.contains("[unloaded: full output"))
        })
        .filter_map(|v| v["call_id"].as_str())
        .collect()
}

#[test]
fn tracker_skips_unknown_denied_and_preserves_untouched_outputs_in_edit_span()
-> Result<(), Box<dyn Error>> {
    let (mut core, mut tracker) = start_core();
    let big = "y".repeat(40_000);
    // c0: Unknown, c1: Denied, c2: Ok (edited), c3: Ok (untouched), c4: Ok (edited), c5..c7: Ok (last 3)
    run_call_turn(&mut core, &mut tracker, "c0", RunStatus::Unknown, &big);
    run_call_turn(&mut core, &mut tracker, "c1", RunStatus::Denied, &big);
    for i in 2..8 {
        run_call_turn(
            &mut core,
            &mut tracker,
            &format!("c{i}"),
            RunStatus::Ok,
            &big,
        );
    }
    finish_turn(&mut core, &mut tracker);

    // Non-adjacent edit modifying c2 and c4 while leaving c3 untouched between them.
    let mut edited = core.state().context.clone();
    for item in &mut edited {
        if item["call_id"] == "c2" || item["call_id"] == "c4" {
            item["content"] = Json::String(format!("EDITED:{big}"));
        }
    }
    let edit_step = core.handle(400, Input::Edit(edited));
    tracker.apply_all(&edit_step.records);

    // Advance a few lightweight turns so a single output (`c3`) crosses `plan()`'s
    // rent-or-buy threshold while c0/c1/c2/c4 remain large non-unloadable items.
    for t in 0..8 {
        let step = core.handle(
            500 + t * 10,
            Input::User {
                text: "ping".to_owned(),
                item: json!({"role": "user", "content": "ping"}),
                human: true,
            },
        );
        tracker.apply_all(&step.records);
        finish_turn(&mut core, &mut tracker);
    }

    // Only untouched c3 (not c0 Unknown, not c1 Denied, not edited c2/c4, not last 3 c5..c7)
    // must be unloaded, and both overflow_unload and cold plan_unload agree.
    let overflow = tracker
        .overflow_unload(&core.state().context, &UnitWire)
        .ok_or("expected c3 to remain unloadable")?;
    assert_eq!(unloaded_ids(&overflow), vec!["c3"]);

    let price = Price {
        input: 4.0,
        cached: 0.2,
        cache_write: 5.0,
        output: 20.0,
    };
    let decision = tracker
        .plan_unload(&core.state().context, &UnitWire, &price, true)
        .ok_or("expected cold plan_unload to select c3")?;
    assert_eq!(unloaded_ids(&decision.edited_context), vec!["c3"]);
    Ok(())
}
