# Kalita

[English](README.md) | Русский

Экономный и надёжный агент для кода в терминале, написан на Rust. Проект в начале пути: готово только ядро.

## Что значит название

**Калита́** — древнерусское слово: так называли кошель для денег, который носили на поясе.
От него получил прозвище московский князь XIV века Иван Калита, известный бережливостью и собиранием земель.

Агент устроен так же: бережно тратит токены и всё своё носит с собой, в папке проекта.

## Крейты

| Крейт | Что делает | Состояние |
|---|---|---|
| [`kalita-core`](crates/kalita-core) | Автомат, формат журнала, правило выгрузки, контракты | готов |
| `kalita-host` | Журнал на диске, запуск команд, песочница, основной цикл | в планах |
| `kalita-provider` | Форматы API и транспорт | в планах |
| `kalita-tui` | Интерфейс | в планах |
| `kalita` | Бинарник | в планах |

Внутри ядра:

- [`machine.rs`](crates/kalita-core/src/machine.rs): автомат
- [`record.rs`](crates/kalita-core/src/record.rs): формат журнала
- [`plan.rs`](crates/kalita-core/src/plan.rs): когда и что выгружать из контекста
- [`ports.rs`](crates/kalita-core/src/ports.rs): контракты для остальных крейтов

## Разработка

Нужны Linux (для песочницы `bwrap` и `just docs`), Rust, Python 3.11+, [just](https://just.systems) и
[pre-commit](https://pre-commit.com).

```sh
just setup
just check
```

Все команды из [`justfile`](justfile) покажет `just` без аргументов.

## Документы

- [Архитектура](docs/architecture.html) (чтобы посмотреть, скачайте репозиторий и выполните `just docs`)
- [План развития](ROADMAP.ru.md)
- [Журнал изменений](changelog/README.md) (на английском)
- [Правила для кода](CONTRIBUTING.md) (на английском)
- [Правила для агентов](AGENTS.md) (на английском)

## Лицензия

[Apache-2.0](LICENSE) © Samvel Safaryan <samvelsafaryan1313@gmail.com>
