/*!
 * Shared fixtures and test harness (`H`) used by deterministic and randomized
 * tests of the `machine` module.
 */
use super::super::*;

/// Test messages are plain JSON strings; this reads them like text.
pub(super) trait Text {
    fn t(&self) -> &str;
}
impl Text for Json {
    fn t(&self) -> &str {
        self.as_str().unwrap()
    }
}

pub(super) struct T;
impl Wire for T {
    fn result(&self, c: &Call, s: RunStatus, t: &str) -> Json {
        format!("result:{}:{s:?}:{t}", c.id).into()
    }
    fn note(&self, t: &str) -> Json {
        format!("note:{t}").into()
    }
}

pub(super) const L: Limits = Limits {
    turns: 12,
    cost: 1e9,
    window: 1000,
};

pub(super) fn session(format: &str) -> Session {
    Session {
        version: VERSION,
        format: format.into(),
        model: "m".into(),
        root: "/p".into(),
        system: "s".into(),
        tool: "t".into(),
        parent: None,
    }
}

pub(super) fn user(t: &str) -> Input {
    Input::User {
        text: t.into(),
        item: format!("user:{t}").into(),
        human: true,
    }
}

pub(super) fn host(t: &str) -> Input {
    Input::User {
        text: t.into(),
        item: format!("host:{t}").into(),
        human: false,
    }
}

pub(super) fn call(id: &str) -> Call {
    Call {
        id: id.into(),
        command: Ok("x".into()),
        timeout_s: None,
        label: None,
    }
}

pub(super) fn reply(ids: &[&str]) -> Reply {
    let mut items: Vec<Json> = vec!["text".into()];
    items.extend(ids.iter().map(|i| format!("call:{i}").into()));
    Reply {
        items,
        text: String::new(),
        calls: ids.iter().map(|i| call(i)).collect(),
        finish: Finish::Complete,
        usage: Usage {
            input: 1,
            output: 1,
            cost: Some(0.5),
            ..Default::default()
        },
    }
}

pub(super) fn ran(ticket: Ticket, edit: Option<Vec<Json>>) -> Input {
    Input::Ran {
        ticket,
        status: RunStatus::Ok,
        text: String::new(),
        edit,
    }
}

/// Through the text of the journal, exactly as after a restart.
pub(super) fn reread(j: &[Record]) -> Vec<Record> {
    let s = serde_json::to_string(j).unwrap();
    assert!(!s.contains('\n'));
    serde_json::from_str(&s).unwrap()
}

pub(super) fn fold(j: &[Record]) -> Result<State, Illegal> {
    let mut s = State::default();
    for r in j {
        s.apply(r)?;
    }
    Ok(s)
}

/// A core with its journal; checks after every step that both agree.
pub(super) struct H {
    pub(super) c: Core<T>,
    pub(super) j: Vec<Record>,
}

impl H {
    pub(super) fn new(l: Limits) -> H {
        let mut h = H {
            c: Core::new(T, l),
            j: vec![],
        };
        h.go(Input::Open(session("a")));
        h
    }
    pub(super) fn go(&mut self, i: Input) -> Step {
        let s = self.c.handle(60_000, i);
        self.j.extend(s.records.iter().cloned());
        assert_eq!(fold(&self.j).as_ref(), Ok(self.c.state()));
        s
    }
    pub(super) fn live(&self) -> Ticket {
        match self.c.state().phase {
            Phase::Asking(t) | Phase::Running(t, _) => t,
            _ => 0,
        }
    }
    pub(super) fn last_stop(&self) -> Option<Stop> {
        self.j.iter().rev().find_map(|r| {
            if let Record::Stop { why, .. } = r {
                Some(*why)
            } else {
                None
            }
        })
    }
}
