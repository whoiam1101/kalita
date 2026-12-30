# Doctrine

English | [Русский](DOCTRINE.ru.md)

The Zen of Kalita. Keep these invariants short enough to remember and sharp enough to settle arguments.

1. Primitives beat workflows.
2. Build for strong models: levers beat scripts.
3. One shell tool per session beats a zoo of tools.
4. Working memory stays editable; team runs share a mutable board; project memory lives as a graph.
5. Project state, sessions, team runs, and graph memory live inside `project/.kalita/`.
6. Secrets, endpoints, default policies, and repo trust live outside the repository.
7. Guard the prompt prefix; tokens and KV cache cost real money.
8. Run zero hidden LLM calls: agent-recruited peers stay visible and share the operator's budget and caps.
9. Write to the journal before acting; state is a pure fold of the log.
10. Survive `kill -9`; after a crash, report uncertainty instead of rerunning a command.
11. Bump [`VERSION`](crates/kalita-core/src/record.rs) whenever the journal format breaks compatibility.
12. Assume external machine isolation (dedicated PC, VM, or container) and embed no OS sandbox; keep process, budget,
    and secret boundaries clean; prompts do not grant trust.
13. Protect the operator: enforce spend and turn limits, scrub configured API keys from non-provider child processes,
    confirm unfamiliar `.kalita/`, and offer optional `manual` approval (`auto` by default on isolated machines).
14. Forbid `unsafe` Rust across the workspace.
15. Keep [`kalita-core`](crates/kalita-core) pure: no I/O, no clock, no async.
16. Outer crates depend on `kalita-core`, never on each other; only `kalita` wires them.
17. Show facts without commentary; mark every non-human message `human: false`.
18. Add no dead code, no unused abstractions, and no scaffolding for later.
19. When a feature or shortcut clashes with a line above, the line wins until you amend this file.
