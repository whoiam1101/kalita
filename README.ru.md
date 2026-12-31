<!-- markdownlint-disable MD033 MD041 -->
<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/banner-dark.svg">
  <source media="(prefers-color-scheme: light)" srcset="assets/banner-light.svg">
  <img src="assets/banner-light.svg" alt="Kalita" width="360">
</picture>

[![CI][ci-badge]][ci-url]
[![Покрытие][cov-badge]](.github/workflows/ci.yml)
[![Лицензия][lic-badge]](LICENSE)
[![Rust][rust-badge]](Cargo.toml)
[![Без unsafe][safe-badge]](Cargo.toml)
[![Версия][ver-badge]](ROADMAP.ru.md)
[![Платформа][os-badge]](#разработка)

[English](README.md) | Русский

</div>
<!-- markdownlint-enable MD033 MD041 -->

Экономный и надёжный агент для кода в терминале, написан на Rust. Проект в начале пути: готовы ядро, движок
выполнения хоста и Unix-сокет брокер, все три формата API, графовая память проекта (`kalita-memory`), шлюз
подтверждения `manual`, безрамочный Alternate Screen TUI (`kalita-tui`) и headless CLI `kalita`.

> **По мотивам [Freehand](https://arxiv.org/abs/2612.02442) и [SMAT](https://arxiv.org/abs/2612.34628):** один `bash`,
> своя память и счётчик вместо десятков инструментов и жёстких воркфлоу, а также
> [самоуправляемые команды](docs/team.ru.md) равных агентов с общей редактируемой доской. Kalita рассчитана на
> изолированные машины (выделенный ПК, ВМ или Docker) и добавляет поверх этих идей журнал с восстановлением, экономию
> кэша и дисциплину бюджета и процессов.

## Что значит название

**Калита́** — древнерусское слово: так называли кошель для денег, который носили на поясе.
От него получил прозвище московский князь XIV века Иван Калита, известный бережливостью и собиранием земель.

Агент устроен так же: бережно тратит токены и всё своё носит с собой, в папке проекта.

## Крейты

| Крейт | Что делает | Состояние |
|---|---|---|
| [`kalita-core`](crates/kalita-core) | Автомат, формат журнала, правило выгрузки, санитайзер, контракты | готов |
| [`kalita-host`](crates/kalita-host) | Журнал на диске, запуск команд, доверие конфигов, `manual`, `clean`, хост-`git`, брокер | в работе (конфиг `[tui]`, ветка, реплей и тейлинг `work/out` `v0.7.0` готовы) |
| [`kalita-provider`](crates/kalita-provider) | Форматы Anthropic, Responses, Chat, `portable()` и транспорт HTTP/SSE | готов |
| [`kalita-memory`](crates/kalita-memory) | Графовая память проекта, гибридный поиск и визуализация в терминале | готов |
| `kalita-team` | Чистая свёртка самоуправляемой команды и доски (`v2.0.0`) | в планах |
| [`kalita-tui`](crates/kalita-tui) | Безрамочный Alternate Screen TUI, DEC 2026 рендер, composer и 0-FPS рантайм | в работе (основа `v0.7.0` готова) |
| [`kalita`](crates/kalita) | Бинарник | в работе (интерактивный TUI, headless CLI, `kalita-mem`, `kalita mem` и `kalita clean` `v0.7.0` готовы) |

Внутри ядра:

- [`machine.rs`](crates/kalita-core/src/machine.rs): автомат
- [`record.rs`](crates/kalita-core/src/record.rs): формат журнала
- [`plan.rs`](crates/kalita-core/src/plan.rs): когда и что выгружать из контекста
- [`sanitize.rs`](crates/kalita-core/src/sanitize.rs): потоковый ECMA-48/BiDi санитайзер и WYSIWYG-экранирование
- [`ports.rs`](crates/kalita-core/src/ports.rs): контракты для остальных крейтов

## Разработка

Поддерживаются Linux и macOS. Нужны Rust, Python 3.11+, [just](https://just.systems) и
[pre-commit](https://pre-commit.com). Команда `just docs` открывает `docs/architecture.html` через `xdg-open` на
Linux и через `open` на macOS.

```sh
just setup
just check
```

Все команды из [`justfile`](justfile) покажет `just` без аргументов.

## Документы

- [Доктрина](DOCTRINE.ru.md)
- [Архитектура](docs/architecture.html) (чтобы посмотреть, скачайте репозиторий и выполните `just docs`, или
  `open docs/architecture.html` на macOS)
- [Графовая память проекта](docs/memory.ru.md)
- [Терминальный интерфейс](docs/tui.ru.md) ([интерактивное превью](docs/tui-preview.html))
- [Самоуправляемые команды агентов](docs/team.ru.md)
- [План развития](ROADMAP.ru.md)
- [Журнал изменений](changelog/README.md) (на английском)
- [Правила для кода](CONTRIBUTING.md) (на английском)
- [Правила для агентов](AGENTS.md) (на английском)

## Лицензия

[Apache-2.0](LICENSE) © Samvel Safaryan <samvelsafaryan1313@gmail.com>

[ci-badge]: https://img.shields.io/github/actions/workflow/status/whoiam1101/kalita/ci.yml?style=flat-square&label=CI
[ci-url]: https://github.com/whoiam1101/kalita/actions/workflows/ci.yml
[cov-badge]: https://img.shields.io/badge/kalita--core_coverage-100%25-2ea44f?style=flat-square
[lic-badge]: https://img.shields.io/badge/license-Apache--2.0-4fb3e8?style=flat-square
[rust-badge]: https://img.shields.io/badge/rust-edition_2024-ff7a1a?style=flat-square&logo=rust&logoColor=white
[safe-badge]: https://img.shields.io/badge/unsafe-forbidden-0d1b2a?style=flat-square
[ver-badge]: https://img.shields.io/badge/version-0.7.0-14405f?style=flat-square
[os-badge]: https://img.shields.io/badge/platform-Linux_%7C_macOS-28415a?style=flat-square
