/*!
 * Property-based random session tests with an independent oracle checking
 * journal fold equivalence, call/result invariants, crash recovery, and cache stability.
 */
use super::super::*;
use super::support::{L, T, Text, fold, host, ran, reply, reread, session, user};
use std::collections::{HashMap, HashSet};

struct Rng(u64);
impl Rng {
    fn n(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

fn next_edit(g: &mut Rng, x: &State, nu: &mut u64) -> Vec<Json> {
    *nu += 1;
    let mut v = x.context.clone();
    v.insert(
        g.n(v.len() as u64 + 1) as usize,
        format!("model:{nu}").into(),
    );
    v.retain(|i| !i.t().starts_with("note:"));
    v
}

fn next_input(
    g: &mut Rng,
    state: &State,
    t: Ticket,
    ids: &mut u64,
    nu: &mut u64,
) -> (Input, Option<(Json, Option<Json>)>) {
    match g.n(14) {
        0 => {
            *ids += 1;
            let u = ids.to_string();
            (user(&u), Some((format!("user:{u}").into(), None)))
        }
        1 => {
            *ids += 1;
            let u = ids.to_string();
            let user_item: Json = format!("user:{u}").into();
            let note_item: Json = format!("host:n:{u}").into();
            (
                Input::UserWithNote {
                    text: u.clone(),
                    item: user_item.clone(),
                    note_text: format!("n:{u}"),
                    note_item: note_item.clone(),
                },
                Some((user_item, Some(note_item))),
            )
        }
        2 => (host("h"), None),
        3 => (Input::Interrupt, None),
        4 => (Input::Edit(next_edit(g, state, nu)), None),
        5 => (
            Input::Fault(
                t,
                match g.n(3) {
                    0 => Fault::Overflow,
                    1 => Fault::Fatal("x".into()),
                    _ => Fault::Rejected("r".into()),
                },
            ),
            None,
        ),
        6..=9 => {
            let names: Vec<String> = (0..g.n(4))
                .map(|_| {
                    *ids += 1;
                    ids.to_string()
                })
                .collect();
            let mut r = reply(
                &names
                    .iter()
                    .map(std::string::String::as_str)
                    .collect::<Vec<_>>(),
            );
            for k in &mut r.calls {
                if g.n(6) == 0 {
                    k.command = Err("bad".into());
                }
            }
            if g.n(6) == 0 {
                r.finish = Finish::Truncated;
            }
            (Input::Reply(t, r), None)
        }
        _ => {
            let e = (g.n(3) == 0).then(|| next_edit(g, state, nu));
            (ran(t, e), None)
        }
    }
}

fn check_invariants(
    j: &[Record],
    state: &State,
    users: &[Json],
    note_pairs: &[(Json, Json)],
    truth: &HashMap<String, &str>,
) {
    assert_eq!(fold(j).as_ref(), Ok(state));
    assert_ne!(state.phase, Phase::Ready);
    let all: Vec<&Json> = state
        .context
        .iter()
        .chain(&state.tail)
        .chain(&state.inbox)
        .collect();
    for u in users {
        assert_eq!(all.iter().filter(|i| **i == u).count(), 1, "lost {u}");
    }
    let ctx_inbox: Vec<&Json> = state.context.iter().chain(&state.inbox).collect();
    for (u, n) in note_pairs {
        assert_eq!(ctx_inbox.iter().filter(|i| **i == n).count(), 1, "lost {n}");
        let user_pos = ctx_inbox.iter().position(|i| *i == u).unwrap();
        let note_pos = ctx_inbox.iter().position(|i| *i == n).unwrap();
        assert!(user_pos < note_pos, "note {n} reordered before {u}");
    }
    for i in all.iter().filter_map(|i| i.t().strip_prefix("call:")) {
        let res: Vec<_> = all
            .iter()
            .filter(|r| r.t().starts_with(&format!("result:{i}:")))
            .collect();
        let open = state.calls.iter().any(|k| k.id == i);
        assert_eq!(res.len() + usize::from(open), 1, "call {i}");
        if let (Some(r), Some(want)) = (res.first(), truth.get(i)) {
            assert!(r.t().contains(&format!(":{want}:")), "{r}: must be {want}");
        }
    }
}

#[derive(Default)]
struct Oracle {
    users: Vec<Json>,
    note_pairs: Vec<(Json, Json)>,
    started: HashSet<String>,
    truth: HashMap<String, &'static str>,
    asks: u32,
    asked: Option<Vec<Json>>,
}

impl Oracle {
    fn check_step(
        &mut self,
        s: &Step,
        before: &State,
        after: &State,
        esc: bool,
        is_ran: bool,
        turns_limit: u32,
    ) {
        for e in &s.effects {
            match e {
                Effect::Run { call, .. } => assert!(
                    self.started.insert(call.id.clone()),
                    "call {} started twice",
                    call.id
                ),
                Effect::Ask(_) => {
                    self.asks += 1;
                    assert!(self.asks <= turns_limit, "limit exceeded");
                }
                Effect::Cancel(_) => {}
            }
        }
        if esc && matches!(before.phase, Phase::Running(..)) {
            assert!(after.cancelled);
        }
        if before.cancelled && is_ran && !s.ignored {
            assert!(
                !s.effects.iter().any(|e| matches!(e, Effect::Run { .. })),
                "went on after cancel"
            );
        }
        // Economy: without an edit every request begins with the previous one, byte for byte.
        if s.records
            .iter()
            .any(|r| matches!(r, Record::Edit { .. } | Record::Revert { .. }))
        {
            self.asked = None;
        }
        if s.effects.iter().any(|e| matches!(e, Effect::Ask(_))) {
            if let Some(old) = self.asked.as_deref() {
                assert!(
                    after.context.starts_with(old),
                    "the start of the request changed"
                );
            }
            self.asked = Some(after.context.clone());
        }
    }
}

/// Random sessions. The oracle tracks facts on its own, by call id and message id.
fn random(seed: u64, steps: usize) -> (usize, usize) {
    let mut g = Rng(seed * 2 + 1);
    let l = Limits {
        turns: 6,
        cost: 1e9,
        window: 9,
    };
    let mut c = Core::new(T, l);
    let mut j = c.handle(0, Input::Open(session("a"))).records;
    let (mut ids, mut nu, mut crashes) = (0u64, 0u64, 0);
    let mut oracle = Oracle::default();
    for _ in 0..steps {
        let (live, before) = (
            match c.state().phase {
                Phase::Asking(t) | Phase::Running(t, _) => t,
                _ => 0,
            },
            c.state().clone(),
        );
        let stale = g.n(8) == 0;
        let t = if stale { live.wrapping_sub(1) } else { live };
        let id = c.state().calls.front().map(|k| k.id.clone());
        let (input, fresh) = next_input(&mut g, c.state(), t, &mut ids, &mut nu);
        let (is_ran, is_reply, is_user_with_note, human, esc) = (
            matches!(input, Input::Ran { .. }),
            matches!(input, Input::Reply(..)),
            matches!(input, Input::UserWithNote { .. }),
            fresh.is_some(),
            matches!(input, Input::Interrupt),
        );
        let s = c.handle(1, input);
        if stale && (is_ran || is_reply) {
            assert!(s.ignored && s.records.is_empty(), "stale answer accepted");
        }
        if is_user_with_note && !s.ignored {
            assert!(matches!(
                s.records.as_slice(),
                [
                    Record::User { human: true, .. },
                    Record::User { human: false, .. },
                    ..
                ]
            ));
        }
        if human {
            oracle.asks = 0;
        }
        if g.n(9) == 0 && g.n(2) == 0 {
            crashes += 1; // the whole batch is lost: the journal writes it atomically
            c = Core {
                state: before,
                wire: T,
                limits: l,
            };
        } else {
            if let Some((user_item, note_item)) = fresh {
                if let Some(note_item) = note_item {
                    oracle.note_pairs.push((user_item.clone(), note_item));
                }
                oracle.users.push(user_item);
            }
            if is_ran && !s.ignored {
                oracle.truth.insert(id.unwrap(), "Ok");
            }
            oracle.check_step(&s, &before, c.state(), esc, is_ran, l.turns);
            j.extend(s.records);
        }
        if g.n(12) == 0 {
            // The process dies here.
            crashes += 1;
            if let Phase::Running(..) = c.state().phase {
                oracle
                    .truth
                    .insert(c.state().calls[0].id.clone(), "Unknown");
            }
            let (n, r) = Core::recover(&reread(&j), T, l).unwrap();
            assert_eq!(r.effects, [] as [Effect; 0]);
            assert_eq!(n.state().phase, Phase::Idle);
            if g.n(3) == 0 {
                continue_after_lost_recovery(&j, n.state());
            }
            j.extend(r.records);
            c = n;
        }
        check_invariants(
            &j,
            c.state(),
            &oracle.users,
            &oracle.note_pairs,
            &oracle.truth,
        );
    }
    (j.len(), crashes)
}
fn continue_after_lost_recovery(j: &[Record], want: &State) {
    assert_eq!(Core::recover(j, T, L).unwrap().0.state(), want);
}

#[test]
fn random_sessions_keep_invariants() {
    let (mut r, mut c) = (0, 0);
    let n = if cfg!(debug_assertions) { 300 } else { 5000 };
    for seed in 1..=n {
        let (a, b) = random(seed, 100);
        r += a;
        c += b;
    }
    println!("{n} sessions, {r} records, {c} crashes");
}
