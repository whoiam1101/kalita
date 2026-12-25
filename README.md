# Kalita

English | [Русский](README.ru.md)

An economical and reliable coding agent for the terminal, written in Rust. Early stage: only the core is ready.

> **Inspired by [Freehand](https://arxiv.org/abs/2612.02442):** one `bash` tool, own memory, and a meter instead of
> dozens of tools and fixed workflows. On top of that, Kalita adds a sandbox, a crash-safe journal, and cache-aware
> unloading for local work.

## The name

**Kalita** (Russian: *калита́*, ka-lee-TAH) is an Old Russian word for a money pouch worn on the belt.
Ivan I of Moscow, a 14th-century prince known for thrift and for gathering lands, was nicknamed Kalita after it.

The agent works the same way: it spends tokens carefully and carries everything it owns with it,
inside the project folder.

## Crates

| Crate | Purpose | Status |
|---|---|---|
| [`kalita-core`](crates/kalita-core) | State machine, journal format, unloading rule, contracts | ready |
| `kalita-host` | Journal on disk, running commands, sandbox, main loop | planned |
| `kalita-provider` | API formats and transport | planned |
| `kalita-tui` | Interface | planned |
| `kalita` | Binary | planned |

Inside the core:

- [`machine.rs`](crates/kalita-core/src/machine.rs): the state machine
- [`record.rs`](crates/kalita-core/src/record.rs): the journal format
- [`plan.rs`](crates/kalita-core/src/plan.rs): when and what to unload from the context
- [`ports.rs`](crates/kalita-core/src/ports.rs): contracts for the other crates

## Development

Requires Linux (for the `bwrap` sandbox and `just docs`), Rust, Python 3.11+, [just](https://just.systems) and
[pre-commit](https://pre-commit.com).

```sh
just setup
just check
```

Run `just` to see all commands from the [`justfile`](justfile).

## Documents

- [Architecture](docs/architecture.html) (in Russian; clone the repository and run `just docs` to view it)
- [Roadmap](ROADMAP.md)
- [Changelog](changelog/README.md)
- [Contributing](CONTRIBUTING.md)
- [Rules for agents](AGENTS.md)

## License

[Apache-2.0](LICENSE) © Samvel Safaryan <samvelsafaryan1313@gmail.com>
