<!-- markdownlint-disable MD033 MD041 -->
<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/banner-dark.svg">
  <source media="(prefers-color-scheme: light)" srcset="assets/banner-light.svg">
  <img src="assets/banner-light.svg" alt="Kalita" width="360">
</picture>

[![CI][ci-badge]][ci-url]
[![Coverage][cov-badge]](.github/workflows/ci.yml)
[![License][lic-badge]](LICENSE)
[![Rust][rust-badge]](Cargo.toml)
[![Unsafe forbidden][safe-badge]](Cargo.toml)
[![Version][ver-badge]](ROADMAP.md)
[![Platform][os-badge]](#development)

English | [Русский](README.ru.md)

</div>
<!-- markdownlint-enable MD033 MD041 -->

An economical and reliable coding agent for the terminal, written in Rust. Early stage: the core, host execution
engine and Unix-socket broker, all three API formats, project graph memory (`kalita-memory`), `manual` approval gate,
borderless Alternate Screen TUI (`kalita-tui`), and headless `kalita` CLI are ready.

> **Inspired by [Freehand](https://arxiv.org/abs/2612.02442) and [SMAT](https://arxiv.org/abs/2612.34628):** one `bash`
> tool, own memory, and a meter instead of dozens of tools and fixed workflows, plus
> [self-managing teams](docs/team.md) of equal peers that organize themselves over a shared mutable board. Built for
> isolated machines (dedicated PC, VM, or Docker), Kalita adds a crash-safe journal, cache-aware unloading, and budget
> and process discipline on top.

## The name

**Kalita** (Russian: *калита́*, ka-lee-TAH) is an Old Russian word for a money pouch worn on the belt.
Ivan I of Moscow, a 14th-century prince known for thrift and for gathering lands, was nicknamed Kalita after it.

The agent works the same way: it spends tokens carefully and carries everything it owns with it,
inside the project folder.

## Crates

| Crate | Purpose | Status |
|---|---|---|
| [`kalita-core`](crates/kalita-core) | State machine, journal format, unloading rule, sanitizer, contracts | ready |
| [`kalita-host`](crates/kalita-host) | Journal on disk, command runner, config trust, manual gate, clean, hardened git, broker | in progress (`v0.7.0` user `[tui]` config, branch lookup, replay, and `work/out` tailing ready) |
| [`kalita-provider`](crates/kalita-provider) | Anthropic, Responses, Chat formats, `portable()`, and HTTP/SSE transport | ready |
| [`kalita-memory`](crates/kalita-memory) | Project graph memory, hybrid search, and terminal graph views | ready |
| `kalita-team` | Pure self-managing team & board fold (`v2.0.0`) | planned |
| [`kalita-tui`](crates/kalita-tui) | Borderless Alternate Screen TUI, DEC 2026 renderer, composer, and 0-FPS runtime | in progress (`v0.7.0` foundation ready) |
| [`kalita`](crates/kalita) | Binary | in progress (`v0.7.0` interactive TUI, headless CLI, `kalita-mem`, `kalita mem`, and `kalita clean` ready) |

Inside the core:

- [`machine.rs`](crates/kalita-core/src/machine.rs): the state machine
- [`record.rs`](crates/kalita-core/src/record.rs): the journal format
- [`plan.rs`](crates/kalita-core/src/plan.rs): when and what to unload from the context
- [`sanitize.rs`](crates/kalita-core/src/sanitize.rs): stateful ECMA-48/BiDi terminal sanitizer and WYSIWYG escaping
- [`ports.rs`](crates/kalita-core/src/ports.rs): contracts for the other crates

## Development

Supports Linux and macOS. Requires Rust, Python 3.11+, [just](https://just.systems), and
[pre-commit](https://pre-commit.com). `just docs` opens `docs/architecture.html` via `xdg-open` on Linux or `open` on
macOS.

```sh
just setup
just check
```

Run `just` to see all commands from the [`justfile`](justfile).

## Documents

- [Doctrine](DOCTRINE.md)
- [Architecture](docs/architecture.html) (in Russian; clone the repository and run `just docs`, or
  `open docs/architecture.html` on macOS)
- [Project graph memory](docs/memory.md)
- [Terminal interface](docs/tui.md) ([interactive preview](docs/tui-preview.html))
- [Self-managing agent teams](docs/team.md)
- [Roadmap](ROADMAP.md)
- [Changelog](changelog/README.md)
- [Contributing](CONTRIBUTING.md)
- [Rules for agents](AGENTS.md)

## License

[Apache-2.0](LICENSE) © Samvel Safaryan <samvelsafaryan1313@gmail.com>

[ci-badge]: https://img.shields.io/github/actions/workflow/status/whoiam1101/kalita/ci.yml?style=flat-square&label=CI
[ci-url]: https://github.com/whoiam1101/kalita/actions/workflows/ci.yml
[cov-badge]: https://img.shields.io/badge/kalita--core_coverage-100%25-2ea44f?style=flat-square
[lic-badge]: https://img.shields.io/badge/license-Apache--2.0-4fb3e8?style=flat-square
[rust-badge]: https://img.shields.io/badge/rust-edition_2024-ff7a1a?style=flat-square&logo=rust&logoColor=white
[safe-badge]: https://img.shields.io/badge/unsafe-forbidden-0d1b2a?style=flat-square
[ver-badge]: https://img.shields.io/badge/version-0.7.0-14405f?style=flat-square
[os-badge]: https://img.shields.io/badge/platform-Linux_%7C_macOS-28415a?style=flat-square
