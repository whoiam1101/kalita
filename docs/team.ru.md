# Самоуправляемые команды агентов

[English](team.md) | Русский

Спецификация бесшовной мультиагентной координации Kalita (`kalita-team`), запланированной на `v2.0.0`.
По мотивам *Self-Managing Agent Teams Achieve Collective Intelligence* (`arXiv:2612.34628v1`, Dec 2026), адаптировано
под [DOCTRINE.ru.md](../DOCTRINE.ru.md), [docs/architecture.html](architecture.html) и
[docs/memory.ru.md](memory.ru.md).

## 1. Продуктовая цель: бесшовная эластичность `1 -> N -> 1`

Пользователь **не должен думать о запуске роя** и выбирать специальные режимы вроде `--swarm`:

1. Пользователь запускает `kalita` как обычно и формулирует задачу.
2. Всегда стартует **один агент (`A1`)** со стандартным исполнителем `bash`. На простых и последовательных задачах
   `A1` работает один: `N = 1`, нулевой оверхед по токенам, процессам, веткам и диску.
3. Системный промпт (`Session.system`, ~200 слов) **строго статичен** (Доктрина #7, неизменен для `State::can_open`):
   в 2–3 фактологических строках он описывает доступную в `bash` утилиту `kalita-team` и ссылается на
   `$KALITA_WORK/transcript.json` и `$KALITA_WORK/out/...` (экспортируется посессионно/попирно вместе с `$HOME` в
   `v0.2.0`) без ролей, жёстких воркфлоу и **без изменяемых лимитов**. Актуальные лимиты и состояние команды агент
   видит в выводе `kalita-team peers`, в ответах брокера и в уведомлениях `User { human: false }` от координатора (не
   меняя односессионный счётчик `kalita-core`).
4. Если `A1` решает, что задача выигрывает от параллельной работы или независимой проверки, **агент сам вызывает
   `kalita-team recruit ...`**. Хост лениво повышает сессию до командного запуска (`1 -> N`); равные пиры
   координируются через редактируемую доску и прямые сообщения, `wait` и `retire`, и команда схлопывается обратно.
5. Пока `N = 1`, интерфейс идентичен `v1.0.0`. При `N > 1` в строке статуса появляется сводка команды и расход `$`.

### Сценарии жизненного цикла, завершения и продолжения диалога

- **Единый реестр состояний пира в `TeamState`:** `Pending`, `Active`, `Idle { stop }`, `Waiting { until }`, `Paused`,
  `Retired`, `Failed { reason }`.
- **FIFO-очередь слотов (`max_active_members`) и 200 мс coalescing `send`:** `max_active_members` ограничивает число
  одновременно выполняющих `Asking`/`Running` пиров. Только что инициализированные пиры `RecruitReady` (когда
  `active == max_active_members`) и пиры, проснувшиеся из `Waiting`/`Idle { Done }`, ставятся в явную FIFO-очередь
  планировщика координатора и получают слот по мере освобождения, не нарушая `max_active_members`. Частые `send`
  объединяются в окне 200 мс перед постановкой в очередь; **завершение запуска и разрешение дедлока блокируются, пока
  есть хотя бы один `Active`, `Pending`, пир в FIFO-очереди или активный таймер coalescing**, а **любое окно coalescing
  сбрасывается немедленно при `active == 0`** (поэтому `send A1 ... && retire` никогда не теряет сообщения и не
  вызывает преждевременное завершение или дедлок).
- **Полная таблица переходов `kalita_core::Stop -> TeamState`:**
  - `Stop::Done` -> `Idle { Done }` (освобождает слот; пробуждается через `send` или ввод оператора; открытые `claim`
    показывают `owner_state=idle` в `board search`; в режиме `isolated` грязные worktree `rw`-пиров получают
    ограниченные напоминания до перехода в `Paused`, см. раздел 5).
  - `Stop::Parked` (после `kalita-team wait`) -> `Waiting { until }` (освобождает слот).
  - `Stop::Parked` (после `kalita-team retire`) -> `Retired` (атомарно снимает все открытые `claim` в той же пачке
    WAL; освобождает слот; необратимо).
  - `Stop::Limit | Stop::Truncated | Stop::Refused` (плюс командные `team_budget_usd` / `team_max_turns` /
    `team_deadline_s`, где истечение дедлайна запрещает новые `Ask`, даёт завершить текущий вызов и переводит
    удерживаемых в `Phase::Ready` пиров в `Phase::Idle` / `Paused`) -> **восстановимое** состояние `Idle { stop }` /
    `Paused` (`claim` помечаются `owner_state=paused`; живые сессии и worktree `isolated` сохраняются для инспекции,
    ручного продолжения или продления лимитов через `OperatorTurn`).
  - `Stop::Overflow` -> хост сначала выполняет штатную аварийную выгрузку (`v0.3.0`); только невосстановимое
    переполнение переводит пира в терминальное `Failed { Overflow }` с автоснятием `claim` и уведомлением ожидающих.
  - `Stop::Fault`, незавершённый `RecruitBegin` или отменённый `Pending`-пир -> терминальное `Failed { reason }` с
    автоснятием `claim` и фактологическим уведомлением ожидающих пиров.
  - `Stop::Interrupted` -> `Paused` (после `Esc`; открытые `claim` и worktree сохраняются до продолжения или чистого
    завершения).
  - `Stop::Crash` (из `Core::recover` после `kill -9`) -> пир/запуск переходит в `Paused`; оператор проверяет состояния
    и явно возобновляет работу.
- **Чистое завершение vs приостановленный запуск:**
  - **Чистое завершение** наступает только при отсутствии `Active`, `Pending`, `Waiting`, пиров в FIFO-очереди и
    ожидающих таймеров coalescing **и** когда каждый пир находится в `Idle { Done }`, `Retired` или `Failed`. Только
    при чистом завершении удаляются оставшиеся worktree режима `isolated` и оператору выдаётся итог ветки
    `kalita/team-<run>`. Если `A1` ушёл в `Retired` раньше остальных, команда работает до последнего активного пира, и
    его ответ (плюс краткая сводка доски/ветки) выводится оператору.
  - **Приостановленный запуск:** если не осталось `Active`, `Pending`, пиров в FIFO-очереди и таймеров coalescing, но
    хотя бы один пир находится в `Paused` или восстановимом `Idle { Limit | Truncated | Refused }` — **даже если другие
    пиры остаются в `Waiting`** — координатор записывает `RunPaused { at }` в `team.jsonl`, приостанавливает все
    таймеры `--timeout` у `Waiting`-пиров, **никогда не удаляет worktree пиров** и уведомляет оператора для проверки и
    возобновления (`RunResumed` / `OperatorTurn`) или продления лимитов.
- **Единое правило пробуждения единственного ожидающего и дедлока:** выполняется строго при **`!run_paused`** (никогда
  не срабатывает после `Esc`, аварийного восстановления или приостановленного запуска, например при переходе соседнего
  пира в `Paused` из-за лимита грязного `Idle`, где таймеры `--timeout` у `Waiting`-пиров также приостановлены до
  `RunResumed` / `OperatorTurn`). Когда `!run_paused`, `active == 0`, `pending == 0`, FIFO-очередь и таймеры coalescing
  пусты, нет пиров в `Paused` и восстановимом `Idle { Limit | Truncated | Refused }`, а `waiting > 0` (даже при
  заданных `--timeout`, т.к. никто не работает), хост сначала проверяет, не исчерпаны ли уже `team_budget_usd`,
  `team_max_turns` или `team_deadline_s` — если исчерпаны, он записывает `RunPaused { at }` и сразу останавливается в
  приостановленном/`Paused` состоянии без ложной записи `DeadlockWake`. Иначе хост записывает
  `DeadlockWake { peer_id, at }` в `team.jsonl` и детерминированно будит **ровно одного** пира в `Waiting`: **`A1`,
  если `A1` в `Waiting`** (с заметкой `[team] no other active peers remain`), иначе ожидающего дольше всех с
  тай-брейком по **минимальному числовому порядковому номеру `peer_id` (`A2 < A10`)**, затем по порядковому номеру WAL
  (с заметкой `[team] deadlock: no active workers remain`). Прогресс фиксируется в `team.jsonl` (`PeerProgress {
  peer_id, kind, at }` для правок файлов, а также `Board*` и `MergeEnd`). После **3 подряд пробуждений без прогресса**
  (подсчитываемых чисто в `TeamState` для всех таких пробуждений, включая `A1`) запуск записывает `RunPaused { at }`,
  переходит в `Paused` и уведомляет оператора.
- **Продолжение диалога и явное возобновление оператором:**
  - Пиры в `Paused` и восстановимом `Idle { Limit | Truncated | Refused }` **никогда** не будятся автоматически через
    `send`; оператор возобновляет их явно через выбор пира в TUI, подтверждение CLI `--resume` или новый `human: true`
    ход.
  - Если есть нетерминальный (`Idle`/`Waiting`/`Paused`) корневой или последний отвечавший пир — `human: true` ввод
    идёт ему (или любому выбранному в TUI нетерминальному пиру). Если **все** пиры в `Retired`/`Failed` (`N -> 0`),
    новый ввод открывает свежую сессию с краткой `human: false` сводкой завершённого запуска (`team_run_id`, ветка,
    оставшиеся заметки доски).
  - Каждый `human: true` ход пишет одну эпоху `OperatorTurn { at }` в `team.jsonl`, обновляя `team_budget_usd`,
    `team_max_turns` и `team_deadline_s` **один раз** на операторское сообщение (и синхронизируя `peer.limits.turns` у
    пиров, не получивших `human: true`); состояние доски и `max_total_members` сохраняются в рамках запуска до начала
    новой сессии.
- **Прерывание человеком (`Esc`):** хост ставит `Cancel` всем активным пирам (`Asking`/`Running`), завершает все
  дочерние группы процессов (`bash` и брокерные `git`-подпроцессы: `SIGTERM` -> 500 мс -> `SIGKILL`), завершает/
  отменяет все in-flight RPC брокера (включая ожидающие `manual`-одобрения по `(peer_id, ticket)`), **дожидается
  возврата всех `Running` вызовов `Executor::run` и передаёт `Input::Ran` (и `Input::Interrupt` для `Asking`/`Ready`
  пиров, плюс повторный `Input::Interrupt` для пира, вернувшегося в `Phase::Ready` через `go_on`) в `Core::handle`**,
  согласовывает прерванные `RecruitBegin`/`IsolatedInit`/`MergeBegin`/`SyncBegin` в `team.jsonl`, записывает
  `RunPaused { at }` (приостанавливая таймеры `--timeout` у `Waiting`-пиров и блокируя автопробуждение по дедлоку до
  явного возобновления оператором), переводит активных/готовых пиров в `Paused` (все зафиксированы в
  `core.state().phase == Phase::Idle`) и возвращает управление оператору.

## 2. Примитивы SMAT поверх одного инструмента `bash`

Инвариант Доктрины #3 сохраняется полностью: `Session.tool` — единственный `bash`. Тонкие CLI-клиенты `kalita-team` и
`kalita-mem` (`v0.6.0`) живут внутри `crates/kalita` (через multicall по `argv[0]` или доп. `[[bin]]`-цели,
единообразно обслуживаемые `install.sh`, `kalita update` и `kalita uninstall` — без 8-го крейта) и общаются с
хост-брокером по попирному `0600` Unix-сокету. Операции `wake` и прямой почты SMAT объединены в `send`, а типы доски
упрощены до `claim` и `note` — меньше команд и ноль двусмысленности для модели.

Идентификаторы `run_id` и `peer_id` (`A1`, `A2`, ...) генерируются **строго хостом** как ограниченные одиночные
компоненты пути `[A-Za-z0-9_-]+`, никогда не выбираемые моделью. `TeamState::apply` и все загрузчики хоста (`--resume`,
`kalita clean --teams`) валидируют каждый прочитанный `run_id`, `peer_id` и `session_id` по этому правилу и отклоняют
`u64::MAX` через `checked_add` для порядковых номеров WAL, сообщений и заметок.

### 2.1. Структура команды и прямые сообщения

| Команда | Эффект и семантика |
|---|---|
| `kalita-team recruit --fork\|--fresh [--workspace shared\|isolated\|ro] --note "<handoff>"` | Создаёт равноправного пира без блокировки нанимателя. Дефолт `--workspace`: совпадает с режимом писателей запуска (`shared` или `isolated`) для `rw`, строго `ro` для `ro` (`shared`/`isolated` fail closed). Лимит `handoff <= 4 KB`. При первичном отложенном `IsolatedInit` резервирует `Pending`-пира до чистого выхода `bash` нанимателя (раздел 5). Возвращает `peer_id` или фактологический отказ (`max_total_members`, `max_isolated_worktrees`, `team_budget_usd`, `team_max_turns`, `team_deadline_s`, конфликт workspace включая `shared` в том же `bash` при ожидающем `isolated`, или `Denied`). |
| `kalita-team wait [--timeout <sec>] [--note "<reason>"]` | Регистрирует намерение приостановки (`--timeout` ограничен `1..=3600` с; `--note <= 1 KB`; повторные `wait` в одном тикете идемпотентны, побеждает последний). Фиксируется в `Waiting` **только после чистого выхода `bash` (`Exit::Code(0)`), отсутствия отмены и пустого `inbox`**; не запускает дедлок при наличии `Pending`-пиров. |
| `kalita-team send <peer_id> --body "<text>"` | Объединяет `wake` и прямую почту SMAT (`<= 4 KB`, `human: false`, канонический префикс хоста `[team msg=<msg_id> from=<id>(rw\|ro)]` в `Record::User.text`). Записывает `TeamRecord::PeerMessage { msg_id, .. }` в `team.jsonl` до ответа `OK`. Автоматически будит строго `Waiting` и `Idle { Done }` (окно coalescing 200 мс, немедленный сброс при `active == 0`), добавляет в `inbox` для `Active` и буферизует в `team.jsonl` для `Pending` до `RecruitReady`. Возвращает фактологический отказ для `Paused`, `Idle { Limit \| Truncated \| Refused }`, `Retired`, `Failed`, `send` самому себе и неизвестных пиров. Различает `delivered` (`Record::User` в `inbox`) и `consumed` (зафиксировано в `Record::Ask`): непотреблённые сообщения при уходе в `Retired` или отмене `Pending` отбиваются отправителю заметкой `human: false`, записываемой в той же атомарной пачке WAL `team.jsonl`, что и `PeerRetired` + `ClaimReleased` (в обход backpressure `inbox`; no-op для `Retired`/`Failed` отправителя). Watermark доставки и дедупликация по `msg_id` относительно `journal.jsonl` исключают дубли после `kill -9`. |
| `kalita-team retire [--discard] [--note "<summary>"]` | Регистрирует намерение необратимого выхода (`--note <= 4 KB`). В режиме `isolated` отклоняет грязный/неотправленный worktree как при RPC, так и при повторной проверке после выхода `Executor::run`, если не передан `--discard`. Фиксируется в `Retired` с атомарным снятием `claim` **только после чистого выхода `bash` (`Exit::Code(0)`)** без отмены. |
| `kalita-team peers` | Фактологическая сводка: `id \| state \| tier(rw/ro) \| workspace \| open_claims \| budget_left \| caps`. |

### 2.2. Оперативная общая доска — Board (4 операции SMAT)

Доска **строго отделена** от долгосрочной графовой памяти проекта (`kalita-memory`, [docs/memory.ru.md](memory.ru.md)):

- `project/.kalita/memory/` — долговечный граф проекта (`decision`, `invariant`, `pitfall`, `episode`, файловые якоря,
  цепочки `supersedes`).
- Оперативная доска запуска — часть единого версионированного журнала `project/.kalita/teams/<run-id>/team.jsonl` с
  двумя типами записей: `claim` (автоснятие при `Retired`/`Failed`, предупреждения о пересечении `--scope`) и `note`
  (находки, интерфейсы, статусы, блокеры).

| Команда | Эффект и семантика |
|---|---|
| `kalita-team board post --type claim\|note [--scope <rel-path>] --body "<text>"` | Публикует запись (`<= 4 KB`); возвращает `note_id`, `rev` и пересекающиеся активные `claim` при `--type claim --scope`. `--scope` лексически нормализуется (запрет пустых, абсолютных путей, `..`, `.git`, `.kalita/`), разрешается от `project/` (`shared`) или `worktrees/<peer>` (`isolated`), отклоняя симлинки, выходящие за пределы корня workspace, и допуская ещё не созданные хвостовые сегменты; пересечение покомпонентное (`src` пересекает `src/lib.rs`, не `src2`). |
| `kalita-team board search [<query>] [--type claim\|note] [--author ...] [--limit N]` | Ищет только среди **активных (неудалённых)** последних версий (0 выдач снятых `claim`); каждая запись содержит `author=<id>(rw\|ro)` и `rev=<n>` в явной рамке недоверенных данных пира. |
| `kalita-team board edit <note_id> [--rev <n>] --body "<text>"` | Обновляет активную запись на месте с опциональным оптимистичным CAS `--rev` (отклоняя устаревшие ревизии и удалённые записи), учитывая дельту байтов в `max_board_bytes` и общих лимитах мутаций WAL. |
| `kalita-team board delete <note_id>` | Помечает запись удалённой из всех будущих `search` (в WAL история сохраняется для аудита). |

**Однозначная матрица прав на доске:**

- **`rw`-пиры:** могут публиковать `claim` и `note`, править/удалять любую активную `note` (с опциональным `--rev` CAS
  против потери правок), и править/удалять **только свои собственные `claim`** (сохраняя ответственность владельца и
  атомарное снятие `claim` при `Retired`/`Failed`).
- **`ro`-пиры:** могут публиковать **только** `--type note` (никогда `claim`) и вызывать `board edit` / `board delete`
  **только для своих собственных заметок**.

### 2.3. Брокерный git (только режим `isolated`)

- `kalita-team sync` — обновляет worktree режима `isolated` из `kalita/team-<run>` (3-way слияние для `rw`-пиров;
  read-only обновление снимка для `ro`-пиров, раздел 5).
- `kalita-team submit --title "<msg>"` (`<= 200 B`) — строго только для `rw`-пиров в режиме `isolated` (раздел 5).

## 3. Архитектура крейтов и точные контракты (Доктрина #15–16)

```text
                             ┌────────────┐
                             │   kalita   │  бинарник: конфиг, координатор команды,
                             └─────┬──────┘  маршрутизация брокера, склейка крейтов
        ┌──────────────┬───────────┼───────────┬──────────────┐
        ▼              ▼           ▼           ▼              ▼
┌──────────────┐ ┌───────────┐ ┌────────┐ ┌──────────┐ ┌────────────┐
│kalita-provider│ │kalita-host│ │ memory │ │kalita-team│ │ kalita-tui │
└──────┬───────┘ └─────┬─────┘ └───┬────┘ └────┬─────┘ └─────┬──────┘
       └───────────────┴───────────┴─────┬─────┴─────────────┘
                                         ▼
                                 ┌──────────────┐
                                 │ kalita-core  │  чистый автомат (без I/O/часов/async)
                                 └──────────────┘
```

### 3.1. Строгие границы крейтов (Доктрина #16)

- **`kalita-core`**: чистый односессионный автомат (`Idle`, `Ready`, `Asking`, `Running`), журнал, `plan`, порты.
  Ничего не знает о командах, пирах и доске.
- **`kalita-team`** (добавляется только в `v2.0.0`): чистая библиотека (`forbid(unsafe_code)`, без `std::fs`,
  `std::process`, `std::net`, `std::env`, системных часов и `async` — проверяется `scripts/check_repo_rules.py`,
  покрытие 100% строк в `justfile`). Зависит **только** от `kalita-core`.
  - Единая чистая свёртка `TeamState::apply(&TeamRecord)` поверх одного версионированного `team.jsonl`
    (`TEAM_SCHEMA_VERSION = 1`): жизненный цикл пиров (`Pending`..`Failed`), мутации доски (`BoardPosted`,
    `BoardEdited`, `BoardDeleted`, атомарное `ClaimReleased`), `PeerMessage`, `PeerSpend`, `PeerProgress`,
    `DeadlockWake`, `OperatorTurn`, записи паузы/возобновления (`RunPaused`, `RunResumed`) и WAL побочных эффектов
    (`IsolatedInit`, `WorktreeAttached`, `RecruitBegin`/`Ready`, `SyncBegin`/`End`, `MergeBegin`/`End`).
  - Самодостаточный лексический поиск на safe Rust по активным заметкам доски (токенизация + BM25/триграммы, ~100 строк
    без зависимости от `kalita-memory`).
  - Явные метки `now: Millis` и `at: Millis` на записях; учёт активного дедлайна исключает интервалы `Paused` через
    `saturating_sub` (защита от скачков часов назад).
- **`kalita-host`**: однопировый рантайм, переносимый `bash`-исполнитель, файловый журнал, примитивы `git worktree` и
  транспорт `0600` Unix-socket брокера с тонким трейтом обработчика (не импортирует `kalita-team` и `kalita-memory`).
- **`kalita` (бинарник)**: единственное место для мультиагентного координатора (N раннеров `kalita-host`, FIFO-очередь
  исполнения, таймеры coalescing, допуск бюджета/ходов и `TeamState` под координационным мьютексом), маршрутизатора RPC
  брокера (`mem` / `team` / `board` / `git`), тонких точек входа CLI пиров (`kalita-team`, `kalita-mem`) и маппинга
  состояния `kalita-host` и `kalita-team` в `kalita_tui::UiEvent`.
- **`kalita-tui`**: определяет и владеет типом `UiEvent` (обёртка над `kalita_core::Event` плюс плоские DTO отображения
  потоков пиров, статуса команды, доски и очереди `manual`) и рендерит его; зависит **только** от `kalita-core` (не от
  `kalita-team` или `kalita-host`).

### 3.2. Точные минимальные изменения в `kalita-core` (в `v2.0.0`)

В `v2.0.0` `VERSION` повышается относительно замороженной схемы `v1.0.0` (`VERSION = 1` -> `VERSION = 2`) со строгими
правилами воспроизведения и апгрейда:

- **Воспроизведение vs живой `Input::Open` и защита `v1`:** живой `Input::Open` принимает **только
  `s.version == VERSION`**, тогда как воспроизведение журнала (`State::apply` / `Core::recover`) принимает
  `1..=VERSION`. `State::can_open` требует монотонности `s.version >= old.version` (запрещая даунгрейд `2 -> 1`) при
  совпадении `format`, `system` и `tool`. `State::is_legal` отклоняет **и `Record::Seed`, и `Record::Stop { why:
  Stop::Parked }`** внутри `v1`-журналов (`session.version < 2`). Поскольку `Record::Open` законен только в
  `Phase::Idle`, а ленивое повышение `1 -> N` происходит внутри `bash` (`Phase::Running`), при `--resume` `v1`-сессии
  хост выполняет монотонный апгрейд `1 -> 2` через `Input::Open(Session { version: VERSION, .. })` в `Phase::Idle`
  **до** первого живого `Input::User`, если найм разрешён (`max_total_members > 1`); read-only инспекция и сессии с
  `max_total_members == 1` остаются на `v1`. Брокер отказывает fail closed на `recruit` при
  `A1.state().session.version < VERSION`, а `Core::handle` сохраняет защитную проверку `session.version < 2` для `Park`
  (трактуя любой `Park` как `Park::None`, чтобы `Core::put` никогда не паниковал).
- `crates/kalita-core/src/machine.rs` разбивается на подмодули `<= 500` строк с заголовками `/*! ... */` по
  [CONTRIBUTING.md](../CONTRIBUTING.md).

1. **Инициализация форка без потерь (`Record::Seed`):**
   - Новый вариант `Record::Seed { items: Vec<Json>, edited: bool, next_ticket: Ticket }` и вход `Input::Seed`
     (происхождение сессии уже хранится в предшествующем `Record::Open(Session { parent: Some(recruiter_session),
     .. })`).
   - **Законность (`is_legal`):** строго девственная сессия после `Open` версии `v2+`:
     `!items.is_empty() && session.version >= 2 && next_ticket < u64::MAX && Phase::Idle && next == 0 &&
     replies == 0 && context.is_empty() && tail.is_empty() && inbox.is_empty() && notes.is_empty() && !edited &&
     !accepted_edit && last_good.is_none()` (сохраняя воспроизведение `v2`-журналов в будущих `VERSION > 2`).
   - **Применение (`apply`):** устанавливает `self.context = items`, `self.edited = edited`,
     **`self.accepted_edit = edited`** (чтобы последующий `Record::Revert` не сбросил `edited` и не сломал Claude
     `drop_block`), **`self.next = next_ticket`** (исключая коллизии `out/<ticket>_*.txt`), `self.last_good = None`,
     `self.same_start = false`.
   - **Источник для `--fork`:** строго валидированный в памяти `recruiter.state()` (никогда `work/transcript.json` с
     диска!), конкретно `last_good.as_deref().unwrap_or(&context)` с `edited = recruiter.state().accepted_edit` и
     `next_ticket = recruiter.state().next`. `recruiter.state().tail` (содержащий незакрытый `tool_use` вызова
     `recruit`) **не копируется**. Поддельные правки роли `user` в `transcript.json` в `auto` **блокируются**
     (`v0.3.0`). Форк требует одного `Endpoint`/формата.
   - **Транзитивное наследование `work/out/` без утечки живого вывода:** разрешённые имена берутся **строго из
     зафиксированных до `tail` записей `Record::Begin { out }`** (исключая открытый файл текущего `Phase::Running` и
     любые незафиксированные вызовы `tail`, никогда не парсятся из редактируемого моделью `Seed` JSON) и объединяются
     **транзитивно по хостовой линии наследования** через сохранённый в `RecruitReady` манифест `inherited_out` (чтобы
     цепочки `A1 -> A2 -> A3` и `--resume` наследовали точное зафиксированное объединение). Каждый basename проверяется
     как одиночный компонент через `openat(O_NOFOLLOW | O_RDONLY | O_NONBLOCK)` + `fstat(S_ISREG)` из `dirfd`
     родительского `work/out/` и **всегда копируется** в свежий файл `O_CREAT | O_EXCL | O_WRONLY | O_NOFOLLOW` (`0600`)
     `child/work/out/<ticket>_*.txt` (без жёстких ссылок на общий записываемый inode) с проверкой лимитов файлов и
     байтов `work/out/` команды. В `bash` каждого пира экспортируется `$KALITA_WORK` на собственный каталог `work/` (а
     в режиме `isolated` дополнительно доставляется уведомление `User { human: false }` о смене `cwd`, см. раздел 5).
2. **Приостановка без лишнего хода LLM (`Stop::Parked` + `Park` в `Input::Ran`):**
   - `kalita-core` сохраняет существующие фазы (`Idle`, `Ready`, `Asking`, `Running`) и добавляет командно-нейтральный
     `Stop::Parked` (никакого `Stop::Retired` в ядре нет).
   - `Input::Ran` принимает `park: Park` (`Park::None | Park::IfQuiet | Park::Always`).
   - **Точный порядок в `Core::handle` при `Input::Ran`:**
     1. Записать `Record::End { status, item }`.
     2. **Сначала** проверить `self.state.cancelled`: если отменён — пропустить `edit` и `Park`, чтобы `advance()`
        дренировал оставшиеся `calls` как `RunStatus::NotRun` и записал `Record::Stop { why: Stop::Interrupted }`
        (`Esc` всегда побеждает внутри `kalita-core`).
     3. Иначе применить `Input::Ran.edit` (выпустив `Record::Edit` при изменениях), затем оценить `Park` (трактуя
        `Park` как `Park::None` при `session.version < 2`):
        - `Park::None` -> штатный `advance()`.
        - `Park::IfQuiet` -> **сначала** проверить `state.inbox.is_empty()`: если пуст — дренировать оставшиеся
          `state.calls` как `RunStatus::NotRun` и записать `Record::Stop { why: Stop::Parked }` -> `Phase::Idle` (без
          `Effect::Ask`); если `inbox` не пуст — отменить парковку и продолжить `advance()`.
        - `Park::Always` -> безусловно дренировать оставшиеся `state.calls` как `RunStatus::NotRun` и записать
          `Record::Stop { why: Stop::Parked }` -> `Phase::Idle` (без `Effect::Ask`).
   - **Приоритет намерений на одном `ticket` в брокере:** `cancelled` (`Esc`) > `retire` (`Park::Always`) > `wait`
     (`Park::IfQuiet`), фиксируется только при `Exit::Code(0)`.
3. **Защита `Esc` от `human: false` в `inbox` (с сохранением воспроизведения `v1`):**
   - В `State` добавляется `has_human_inbox: bool` (ставится на `Record::User { human: true }`, сбрасывается в
     `settle`). В `State::apply(Record::Stop)` при `session.version < 2` сохраняется прежнее `go_on = *why ==
     Stop::Interrupted && !self.inbox.is_empty()` (точная совместимость `v1`), а при `session.version >= 2` требуется
     прерывание активной операции: `go_on = *why == Stop::Interrupted && self.has_human_inbox &&
     (matches!(self.phase, Phase::Asking(_)) || self.cancelled)`. Сообщения пиров `human: false` не перебивают `Esc`,
     а прерывание удерживаемого в `Phase::Ready` пира (`!self.cancelled`) всегда переводит его в `Phase::Idle`.
4. **Командно-нейтральное удержание до `Ask` для долговечной фиксации (`hold_ask` + `Input::Admit`):**
   - В `Core` добавляются `pub hold_ask: bool` (по умолчанию `false`, сохраняя поведение одиночного агента) и
     `Input::Admit`, а `(Input::Interrupt, Phase::Ready)` обрабатывается записью `Record::Stop { why:
     Stop::Interrupted }`.
   - При `hold_ask == true` `Core::advance` выполняет проверки `cancelled`, `calls` (`Begin`/`NotRun`) и `Finish`, а
     затем останавливается в `Phase::Ready` прямо перед шагом `limits`/`Record::Ask`.
   - Благодаря этому `Record::End`, `Record::Revert`, `Record::Reply` и `Record::User` **всегда немедленно и долговечно
     записываются в `journal.jsonl`**, даже когда пир ждёт снятия временной конкуренции по бюджету, ходам или слотам
     `max_active_members` (завершённая команда никогда не остаётся незаписанной в `Phase::Running` при `kill -9`).
   - Когда хост выделяет слот и резерв бюджета/ходов (либо фиксирует реальное исчерпание и обнуляет `limits`),
     `Core::handle(now, Input::Admit)` выполняет проверку `limits` и атомарно выдаёт `Record::Stop { why: Stop::Limit }`
     либо `Record::Ask` + `Effect::Ask(ticket)`.

### 3.3. Допуск бюджета и ходов в координаторе

Выполняется в бинарнике `kalita` под координационным мьютексом перед вызовом `Core::handle(now, Input::Admit)` для
пира, удерживаемого в `Phase::Ready`:

- **Допуск по USD-бюджету (`team_budget_usd`):**
  - Требуется `team_budget_usd > 0.0` (конечный положительный лимит; fail closed при `NaN`/`Inf`/`<= 0.0`).
  - При `Option<kalita_core::Price>` == `Some(price)`: оценивается консервативный `est_cost` по входным/контекстным
    токенам по ставке `price.cache_write.max(price.input)` плюс `max_output_tokens` (включая лимиты reasoning/thinking
    вывода) по `price.output`, с fail-closed проверкой `NaN`/`Inf`/< 0.
  - При `Option<kalita_core::Price>` == `None`: USD-резервирование пропускается, применяются `team_max_turns` +
    `team_deadline_s`, а `team_cost: Option<f64>` протягивается как `None` (никогда молча не `0.0`) в `TeamState`,
    `kalita-team peers` и UI.
  - **Строгий порядок проверки** (исключая перекрытие бесплатных `$0` эндпоинтов с исчерпанным бюджетом):
    1. **Реальное исчерпание** (`team_spent >= team_budget_usd` либо `active_usd_reservations == 0` и
       `team_spent + est_cost > team_budget_usd`): ставится `peer.limits.cost = 0.0` (сработает даже после
       `human: true`, сбрасывающего `run_cost = 0.0`), чтобы `Input::Admit` выдал `Stop::Limit` -> восстановимое
       `Idle { Limit }` до `Record::Ask`.
    2. **Помещается** (`team_spent + sum(active_usd_reservations) + est_cost <= team_budget_usd`): устанавливается
       `peer.limits.cost = f64::INFINITY` (никогда `peer.state().run_cost + 0.0`, избегая граничного условия
       `run_cost >= limits.cost` в `Core::advance` на бесплатных `$0` эндпоинтах или точной границе).
    3. **Временная конкуренция** (`active_usd_reservations > 0 && team_spent < team_budget_usd`): пир остаётся в
       `Phase::Ready` в очереди координатора до завершения ближайшего in-flight `Ask` (без ложного `Stop::Limit`).
- **Симметричный допуск по ходам (`team_max_turns`):**
  - Резервируется 1 ход на каждый in-flight `Ask` (`team_turns_used + active_turn_reservations + 1 <= team_max_turns`).
  - **Помещается:** ставится `peer.limits.turns = peer.state().turns.saturating_add(remaining_team_turns)` (строго
    больше `peer.state().turns`); после `OperatorTurn` значение `peer.limits.turns =
    peer.state().turns.saturating_add(remaining_team_turns)` синхронизируется для всех пиров, не получивших
    `human: true`.
  - **Временная конкуренция** (`active_turn_reservations > 0 && team_turns_used < team_max_turns`): пир удерживается в
    `Phase::Ready` до завершения in-flight `Ask` (на случай ошибки/отмены без списания хода).
  - **Реальное исчерпание** (`team_turns_used >= team_max_turns`): ставится `peer.limits.turns = 0`, и `Input::Admit`
    выдаёт `Stop::Limit` -> восстановимое `Idle { Limit }`.
- **Контроль дедлайна (`team_deadline_s`):** активное прошедшее время (исключая `Paused`, через `saturating_sub`)
  проверяется до `Input::Admit`; при истечении текущие in-flight `Asking`/`Running` вызовы завершаются без запуска
  новых `Ask`, а каждый удерживаемый в `Phase::Ready` пир явно останавливается в `Phase::Idle` через `Input::Interrupt`
  (`Stop::Interrupted` -> восстановимое `Paused`, обновляется на `OperatorTurn`), гарантируя инвариант
  `core.state().phase == Phase::Idle` для всех `Paused`-пиров.
- **Идемпотентный учёт в WAL (`PeerSpend`):** резервы в памяти фиксируются только если `Step.effects` от `Input::Admit`
  содержит `Effect::Ask(ticket)`, и снимаются на `Reply`/`Fault`/`Interrupt`. `TeamInit` сохраняет `a1_start_ticket`
  (и базовый расход/ходы текущего запуска до повышения), а на каждом `Reply` координатор пишет в `team.jsonl`
  идемпотентный `TeamRecord::PeerSpend { peer_id, ticket, cost: Option<f64>, turns: 1 }` по ключу `(peer_id, ticket)`.
  При восстановлении дозаполнение `PeerSpend` ограничивается записями `Record::Reply`, чей предшествующий
  `Record::Ask.ticket >= peer_start_ticket`, поэтому `team_spent` и `team_turns_used` переживают `kill -9` без двойного
  счёта исторических одиночных ходов в `journal.jsonl` у `A1`.

## 4. Хранилище в `project/.kalita/`, права доступа и `kill -9`

```text
project/.kalita/                      # 0700
  .gitignore                          # *
  config.toml                         # 0600; может только ужесточать лимиты / выключать команду
  memory/                             # 0700; долгосрочный граф проекта (v0.6.0)
  cache/                              # 0700; перестраиваемые индексы
  sessions/                           # 0700
    2026-12-30_task/                  # 0700; A1 остаётся здесь на всё время жизни
      session.lock                    # 0600; flock (O_CLOEXEC)
      team.ref                        # 0600; атомарная точка фиксации повышения 1 -> N
      journal.jsonl                   # 0600
      work/                           # 0700; экспортируется как $KALITA_WORK (transcript.json и work/out/)
      home/                           # 0700; посессионный $HOME для A1 (не переезжает при 1 -> N)
  teams/                              # 0700
    2026-12-30_01JXYZ/                # 0700
      team.lock                       # 0600; flock (O_CLOEXEC)
      team.jsonl                      # 0600; ЕДИНЫЙ WAL состава, доски, DM, бюджетов, git (v1)
      peers/                          # 0700
        A2/                           # 0700
          journal.jsonl               # 0600
          work/                       # 0700; экспортируется как $KALITA_WORK (transcript.json и work/out/)
          home/                       # 0700
      worktrees/                      # 0700; создаётся лениво только при режиме isolated
        A1/
        A2/
```

**Попирные рантайм-сокеты вне `project/.kalita/`** (переносимо между Linux и macOS, без переполнения `AF_UNIX`
`sun_path` и с привязкой личности пира к непредсказуемому эндпоинту):

- У каждого пира свой выделенный `0700` каталог с **непредсказуемым попирным nonce** (а не предсказуемым именем
  `<peer>`) и сокетом `0600`: `$XDG_RUNTIME_DIR/kalita/<short-run>/<peer-nonce>/broker.sock`, передаваемый в окружение
  `bash` этого пира (например, через `KALITA_TEAM_SOCK`). Брокер определяет вызывающего пира строго по подключённому
  сокету, никогда не доверяя переданным клиентом идентификаторам.
- Соблюдается переносимый предел `sun_path <= 103` полезных байт (`< 104` байт для лимита 104 Б на macOS и 108 Б на
  Linux). `$XDG_RUNTIME_DIR` валидируется **даже когда задан** (`openat` + `O_NOFOLLOW`, `fstat` проверяет
  `uid == host_euid` и права `0700`, а полный `sun_path <= 103` полезных байт); при отсутствии, небезопасных правах или
  длинном пути используется приватный `mkdtemp` `0700` (`kalita-*`, никогда фиксированный `/tmp/kalita/`), причём
  `O_NOFOLLOW` применяется именно к созданному конечному каталогу и его потомкам (а не к системным симлинкам вроде
  `/tmp -> /private/tmp` на macOS), либо срабатывает отказ fail closed.
- На каждом `accept()` переносимо проверяются **и** UID пира (`SO_PEERCRED` на Linux; `getpeereid`/`LOCAL_PEERCRED` +
  `LOCAL_PEERPID` на macOS с проверкой `uid == host_euid`), **и** группа процессов подключающегося клиента
  (`getpgid(peer_pid) == peer_active_pgid`, совпадающая с активным PGID `bash` пира). В условиях внешней изоляции с
  общим UID эти попирные сокеты и политики `ro` служат барьерами координации и целостности WAL, а не состязательной
  изоляцией ОС.
- Протокол провода: ограниченные по длине JSON-фреймы с жёстким лимитом размера, явной обработкой частичных
  read/write/EOF, короткими `SO_RCVTIMEO`/`SO_SNDTIMEO` на хост-брокере для чтения RPC-запросов (при этом таймаут
  ответа CLI-клиента `kalita-team` превышает таймаут одобрения `manual`), попирным лимитом конкурентности (1 активный
  RPC + небольшой ограниченный backlog вне координационного мьютекса) и допуском только при активном
  `Phase::Running(ticket)` и `!cancelled`. Каждое ожидающее одобрение `manual` привязано к `(peer_id, ticket)`, поэтому
  выход `bash`, таймаут, `Cancel` или EOF немедленно отменяют его, а фиксация требует повторной проверки
  `Phase::Running(same_ticket) && !cancelled` под координационным мьютексом.
- Все ФД хоста открываются с `O_CLOEXEC`. Сокеты закрываются и удаляются при выходе пира; при `--resume` после
  `kill -9` проверенные осиротевшие сокеты удаляются после захвата `team.lock`/`session.lock` (либо выделяется свежий
  подкаталог с invocation nonce); `kalita clean --teams` / `--all` выметает осиротевшие рантайм-каталоги.

### Устойчивость к `kill -9` и ленивое повышение `1 -> N`

1. **Якорение `A1` без инверсии блокировок и гонок staging:** при первом `recruit` каталоги `sessions/<id>/` и
   `sessions/<id>/home/` не переносятся. Поскольку `A1` уже держит `session.lock`, хост создаёт `.staging-<nonce>`
   (`0700`) внутри `teams/`, создаёт и блокирует `team.lock` (`O_CLOEXEC`), записывает `TeamInit`, атомарно
   переименовывает каталог в `teams/<run-id>` и атомарно записывает `sessions/<id>/team.ref` (`O_NOFOLLOW` + temp +
   `rename`). `team.ref` — точка фиксации повышения; `kalita clean --teams` и `--resume` берут строго неблокирующий
   `LOCK_NB` на `team.lock` до очистки `.staging-*` или каталогов без `team.ref` (исключая гонку с параллельным
   повышением). Все загрузчики валидируют `run_id`/`peer_id`/`session_id` (`[A-Za-z0-9_-]+`) и открывают `team.ref` и
   потомков исключительно через `openat` + `O_NOFOLLOW`.
2. **Единый WAL (`team.jsonl`) без split-brain:** жизненный цикл пиров, доска (включая атомарное `ClaimReleased`),
   `PeerMessage`, `PeerSpend`, `PeerProgress`, `DeadlockWake`, `OperatorTurn`, пауза/возобновление и WAL побочных
   эффектов пишутся атомарными пачками с цепочкой контрольных сумм и усечением оборванного хвоста.
3. **Порядок коммитов двух WAL и записи побочных эффектов:**
   - `RecruitBegin -> RecruitReady`: `RecruitBegin` долговечно сохраняет стартовый `handoff` (с детерминированным
     `msg_id`, доставляемым через `Input::User { human: false }` с дедупликацией по `msg_id` до первого `Ask`, чтобы
     падение до первого `Ask` не теряло `handoff`), а `RecruitReady` сохраняет валидированный хостом манифест
     `inherited_out`. При восстановлении незафиксированные `Pending`-пиры помечаются `Failed` (в счёт
     `max_total_members`), буферизованные сообщения отбиваются, а частичные каталоги/worktree/ref удаляются.
   - `IsolatedInit`: фиксирует `base_oid` и стартовые worktree (`worktrees/A1`, `worktrees/A2`, ...) после чистого
     выхода `bash` нанимателя; падение или ошибка до `IsolatedInit` помечает ожидающих пиров `Failed` и оставляет режим
     писателей незаданным.
   - Порядок двух WAL для `retire` vs `wait`: при `retire` (терминальном) сначала пишутся `PeerRetired`, атомарное
     `ClaimReleased` и все отбои непрочитанных сообщений в **той же атомарной пачке WAL `team.jsonl`** **до** коммита
     `Record::End` + `Stop::Parked` в `journal.jsonl`; при `wait` сначала под координационным мьютексом коммитятся
     `Record::End` + `Stop::Parked` в `journal.jsonl`, затем пишется `PeerWaiting` в `team.jsonl`.
   - `SyncBegin -> SyncEnd` и `MergeBegin -> MergeEnd`: до изменения `worktrees/<peer>` `sync` снимает исходное
     состояние пира в `pre_sync_tree` (через временный `GIT_INDEX_FILE` + `git write-tree`) и записывает
     `SyncBegin { peer_id, old_base, target_tip, pre_sync_tree }`, а затем фиксирует `SyncEnd { peer_id, base_oid:
     target_tip, conflicts }`, продвигая `peer.base_oid = target_tip` даже при записи маркеров конфликтов (чтобы
     последующий `submit` после разрешения конфликтов прошёл строгий CAS `old_tip == peer.base_oid`). При восстановлении
     прерванного `SyncBegin` выполняется детерминированное восстановление по `(old_base, pre_sync_tree, target_tip)` —
     либо чистое завершение слияния с записью `SyncEnd`, либо чистое восстановление `worktrees/<peer>` из
     `pre_sync_tree` без сдвига `peer.base_oid` и перевод пира в `Paused`. Поскольку `submit` требует строгого
     fast-forward CAS (`old_tip == peer.base_oid`), при восстановлении `MergeBegin` сверяется фактический OID
     `refs/heads/kalita/team-<run>` — если `actual == new_tip`, записывается `MergeEnd` и сдвигается
     `peer.base_oid = new_tip` (последующие проверки грязного дерева привязаны строго к `peer.base_oid`, без утверждения
     `worktrees/<peer> == new_tip` и без `git reset --hard`); если `actual != new_tip`, `peer.base_oid` не меняется
     (`submit` чисто отказывает или требует `sync`, если ветку продвинул другой пир).
4. **Восстановление и очистка:** при `--resume` проверяются доверие и идентификаторы, `Core::recover` прогоняется по
   **всем нетерминальным пирам** (`Active`, `Waiting`, `Pending` и т.д.), в `team.jsonl` записывается
   `RunPaused { at }` (приостанавливая таймеры `--timeout` у `Waiting`-пиров и блокируя разрешение дедлока условием
   `!run_paused` до явного возобновления оператором), пиры с `Stop::Crash`, ранее `Active` или несопоставленным
   `Stop::Parked` переводятся в `Paused` в `team.jsonl`, незафиксированные `Pending` — в `Failed`, удаляются оставшиеся
   принадлежащие Kalita worktree для пиров, уже имеющих статус `Retired` или `Failed` в `team.jsonl`, недостающие
   `PeerSpend` дозаполняются только для `Record::Reply` с предшествующим `Record::Ask.ticket >= peer_start_ticket` (по
   `TeamInit.a1_start_ticket` для `A1`), и фоновый автозапуск не выполняется. `kalita clean --teams` (входит в `--all`)
   использует `LOCK_NB`, удаляет пути через `openat` + `O_NOFOLLOW`, выметает осиротевшие рантайм-каталоги сокетов и
   чистит **только worktree, принадлежащие Kalita** (проверяя, что метаданные указывают в
   `project/.kalita/teams/<run-id>/worktrees/`, никогда не запуская общий `git worktree prune`).

## 5. Режимы workspace, переход `1 -> N` и хост-git

**Инвариант несмешивания писателей:** в одном запуске **нельзя смешивать RW-пиров `shared` и `isolated`**. Режим `ro`
совместим с любым режимом.

1. **`shared` + `ro` (бесшовный дефолт для `1 -> N`):**
   - `A1` и `rw`-пиры работают напрямую в `project/` и координируются через `claim`-заметки на доске; `ro`-пиры также
     читают `project/` с правами только на чтение на уровне брокера (без `claim`, без `submit`, без записи в
     `kalita-mem`); у каждого пира свои каталоги `home/` и `work/` внутри `.kalita/`. После найма первого `shared`-пира
     запрос `--workspace isolated` в этом запуске отклоняется.
2. **`isolated` + `ro` (выбирается на первом `recruit --workspace isolated` в git-репозитории):**
   - **Отложенный `IsolatedInit` и пакетная семантика `Pending`:** на первом `recruit --workspace isolated` брокер
     проверяет политики/репозиторий (учитывая `A1`, всех ожидающих `isolated`/`ro` и всех ранее нанятых нетерминальных
     `ro`-пиров в лимите `max_isolated_worktrees >= 2`, отказывая fail closed при нехватке слотов), пишет `RecruitBegin`
     и возвращает зарезервированный `Pending` `peer_id`. Несколько вызовов `recruit --workspace isolated` (и
     `--workspace ro`) в одном `bash` инициализируются вместе в одном `IsolatedInit` (`worktrees/A1`, `worktrees/A2`,
     ..., в пределах `max_isolated_worktrees`). Пока `IsolatedInit` находится в ожидании, **все** вызовы
     `recruit --workspace ro` по всему запуску (от любого пира) проверяются против ожидаемого счёта
     `max_isolated_worktrees` и включаются в барьер `IsolatedInit` (либо отклоняются/откладываются до завершения
     `IsolatedInit`), исключая переподписку слотов и немигрированных `ro`-пиров. Как только `isolated` ожидает в батче,
     `recruit --workspace shared` в том же вызове отклоняется сразу; `send <pending>` буферизуется в `team.jsonl` до
     `RecruitReady`; `wait` не вызывает дедлок при наличии `Pending`-пиров. При ненулевом коде выхода, таймауте,
     `OutputLimit` или отмене (`Esc`) `bash` у `A1` ожидающий `IsolatedInit` отменяется, `Pending` `peer_id` переходят
     в `Failed` (в счёт `max_total_members`), буферизованные сообщения отбиваются, а режим писателей остаётся
     незаданным. При `Exit::Code(0)` `IsolatedInit` фиксирует `base_oid` и worktree пиров; `Session.root`
     (`Record::Open.root`) остаётся `project/`, а на следующем `bash` рабочий каталог (`cwd`) `A1` переключается на
     `worktrees/A1` (`project/` не меняется), с доставкой `User { human: false }` уведомления для `A1` (и для
     форкнутых через `--fork` `isolated`-пиров) о том, что их `cwd` находится в `worktrees/<peer>`, чтобы прежние
     абсолютные пути к `project/` в контексте не вели к прямой записи в `project/`.
   - **`ro`-пиры в режиме `isolated`:** работают в detached worktree-снимке `refs/heads/kalita/team-<run>` (`project/`
     не меняется, учитываются в `max_isolated_worktrees`, с правами `ro` на уровне брокера — без `submit`, `claim` и
     записи в `kalita-mem`), обновляемом при спавне/пробуждении или по запросу `kalita-team sync`. Любой нетерминальный
     `ro`-пир, нанятый до первого `recruit --workspace isolated`, учитывается в `IsolatedInit`, переводится на
     worktree-снимок `kalita/team-<run>` на коммите `T` на своём следующем `bash` или `sync` и атомарно записывает
     `WorktreeAttached { peer_id, base_oid: T }` (или `SyncEnd`) в `team.jsonl`, продвигая `peer.base_oid = T`.
   - **Дисциплинированные операции хост-`git` и очищенные окружения дочерних процессов:**
     - Очищать все настроенные переменные `key_env` в **каждом** непровайдерном дочернем процессе хоста (`bash`,
       хост-`git`, `$EDITOR`), и запускать каждый хостовый подпроцесс `git` (`IsolatedInit`, `sync`, `submit`,
       `kalita clean --teams`) в убиваемой группе процессов с таймаутом, `GIT_TERMINAL_PROMPT=0` и защитными флагами
       CLI: `--no-pager -c core.hooksPath=/dev/null -c core.fsmonitor=false -c core.sshCommand=false -c
       protocol.ext.allow=never -c gc.auto=0` плюс нейтрализованные драйверы `filter.*`/`diff.*`/`merge.*` (либо
       plumbing без фильтров вроде временного `GIT_INDEX_FILE` + `git write-tree` / `git merge-tree`), чтобы хуки и
       драйверы репозитория никогда не исполнялись дочерними процессами хоста или до одобрения `manual`.
     - Создавать worktree пиров через `git worktree add --detach` в `project/.kalita/teams/<run-id>/worktrees/<peer>/`,
       не изменяя пользовательские `HEAD`, индекс и рабочее дерево в `project/`.
     - При `IsolatedInit` фиксировать начальное состояние на ветке `refs/heads/kalita/team-<run>` (при нерождённом
       `HEAD` создавая корневой orphan-коммит без изменения пользовательского `HEAD`), безусловно исключая `.kalita/` и
       соблюдая `.gitignore` и `<commondir>/info/exclude`, чтобы игнорируемые локальные секреты (`.env`, `.npmrc`,
       ключи) никогда не попадали в коммиты. Сканировать изменённые и untracked-файлы рабочего дерева на секреты до
       коммита через привязанный к ФД обход (`openat(O_NOFOLLOW | O_NONBLOCK)`), `fstat(S_ISREG)` и ограничение размера
       файла (чтобы FIFO, устройства, слишком крупные файлы и выходящие за корень симлинки не могли повесить брокер или
       прочитать файлы вне workspace), отказывая в `IsolatedInit` при обнаружении секретов.
     - Удалять при выходе пира, чистом завершении, очистке уже `Retired`/`Failed` пиров на `--resume` или
       `kalita clean --teams` только worktree, принадлежащие Kalita (проверяя путь внутри
       `project/.kalita/teams/<run-id>/worktrees/`).
   - **`kalita-team sync`:** до изменения `worktrees/<peer>` вычисляет и сохраняет `pre_sync_tree` (через временный
     `GIT_INDEX_FILE` + `git write-tree`) в `SyncBegin { peer_id, old_base, target_tip, pre_sync_tree }`. Для
     `rw`-пиров выполняет 3-way слияние `refs/heads/kalita/team-<run>` (`target_tip`) относительно `old_base`, обновляя
     файлы или выставляя стандартные маркеры конфликтов с сохранением `.gitignore` и неконфликтующих untracked-файлов,
     и затем фиксирует `SyncEnd`, продвигая **`peer.base_oid = target_tip` даже при записи маркеров конфликтов**
     (чтобы последующий `submit` после разрешения конфликтов прошёл строгий CAS `old_tip == peer.base_oid`). Для
     `ro`-пиров выполняет read-only fast-forward обновление снимка до `target_tip` и фиксирует `SyncEnd`, продвигая
     `peer.base_oid = target_tip`.
   - **`kalita-team submit` (неизменяемый снимок, прямое сканирование блобов и строгий fast-forward CAS):** **сначала**
     снимает `worktrees/<peer>` в неизменяемый git tree/commit OID (через временный `GIT_INDEX_FILE`, `git write-tree`
     и `git commit-tree` с родителем `peer.base_oid`, безусловно исключая `.kalita/` и соблюдая
     `.gitignore`/`info/exclude`), затем сканирует на секреты непосредственно блобы этого коммита (исключая TOCTOU
     между сканированием и снимком) **до** запроса одобрения в TUI. Привязывает ожидающее одобрение к
     `(peer_id, ticket)`, освобождает координационный мьютекс на время ожидания, а после одобрения повторно проверяет
     `Phase::Running(same_ticket) && !cancelled` под координационным мьютексом до продвижения
     `refs/heads/kalita/team-<run>` через **строгий fast-forward `git update-ref` CAS с требованием
     `old_tip == peer.base_oid`** (`MergeBegin`/`MergeEnd`). Если `kalita/team-<run>` ушла вперёд до или во время
     одобрения (`old_tip != peer.base_oid`), `submit` возвращает фактологический отказ и требует сначала выполнить
     `kalita-team sync` — гарантируя точное соответствие диффа одобрения `manual` влитому коммиту. Все проверки
     грязного дерева (`retire`, грязный `Idle`, `sync`) привязаны строго к `peer.base_oid` (без утверждения
     `worktrees/<peer> == new_tip` и без `git reset --hard`).
   - **Чистый вывод в ветку, защита грязного `Idle` и ленивое пересоздание worktree:**
     - Все отправленные коммиты пиров собираются на ветке `kalita/team-<run>` без правки `project/`.
     - **Защита грязного `Idle { Done }` (для всех `rw`-пиров):** если любой `rw`-пир переходит в `Idle { Done }` с
       правками относительно `peer.base_oid` в worktree, хост будит его фактологическим напоминанием (не более
       **2 повторов**; если после 2 напоминаний worktree всё ещё грязен, пир переходит в `Paused` с уведомлением
       оператору).
     - Чистый `retire` (с повторной проверкой после выхода `Executor::run` относительно `peer.base_oid`, либо с
       `--discard`) / `Failed` удаляет только принадлежащий этому пиру worktree Kalita.
     - При **чистом завершении** (никогда при приостановленном/паузированном запуске) оставшиеся worktree Kalita
       удаляются, а оператор получает ветку `kalita/team-<run>` и сводку диффа (`git diff` / `git merge` по выбору).
     - **Ленивое пересоздание worktree:** когда follow-up ход или `send` будит пира в `Idle { Done }`, чей worktree
       был удалён, хост проверяет, что `refs/heads/kalita/team-<run>` всё ещё совпадает с последним записанным OID `T`
       в `team.jsonl` (отказывая fail closed при удалении или внешней правке ветки), проверяет `max_isolated_worktrees`,
       лениво пересоздаёт `worktrees/<peer>` через `git worktree add --detach` на `T` и атомарно записывает
       `WorktreeAttached { peer_id, base_oid: T }` (или `SyncEnd`) в WAL, продвигая `peer.base_oid = T`.

## 6. Экономика токенов и KV-кэш (Доктрина #7)

1. **Одинаковый префикс команды:** `Session.system` и `Session.tool` **идентичны байт-в-байт** у всех пиров; ID пира и
   `handoff` дописываются в хвост как `User { human: false }` -> попадание в prefix cache на `--fork`.
2. **Обновление знаний через доску:** правка/удаление заметок на доске обновляет контекст всех читателей через
   append-only `search` без инвалидации KV-кэша.
3. **`wait` + `plan(cold = true)`:** если пир спал дольше `cache_ttl_s`, перед пробуждением (строго пока пир в
   `Phase::Idle` и **до** доставки сообщения пробуждения) хост запускает
   [`kalita_core::plan`](../crates/kalita-core/src/plan.rs) с `cold = true`, **уважая `Endpoint.price` и
   `Endpoint.unload` (`Off` / `Count` / `On`)** — при `Count` лишь эмитит `Event::Unload { applied: false }`, не
   вызывая нежелательный `drop_block` на Claude.

## 7. Политики, лимиты и безопасность (Доктрина #6, #8, #12, #13, #17)

Изоляцию ОС и хоста обеспечивает внешняя среда (выделенный ПК, VM, контейнер Docker/Podman, devcontainer или
CI-раннер), а не встроенная песочница. В условиях внешней изоляции с общим UID попирные сокеты и политики `ro` служат
барьерами координации и целостности WAL, а не состязательной изоляцией ОС. Внутри этой среды хост-брокер и координатор
обеспечивают политики, лимиты, границы доверия и гигиену данных:

- **Граница доверия конфигов (`~/.config/kalita/` vs `.kalita/config.toml`):** все лимиты и политики команды
  (`max_active_members` деф. `4`, `max_total_members` деф. `16`, `max_isolated_worktrees`, `team_budget_usd` наследует
  `Limits.cost`, `team_max_turns`, `team_deadline_s`, разрешённые режимы workspace, правила `allow`/`ask`/`deny` для
  `recruit`/`submit`, квоты доски/DM/WAL) живут в личном конфиге со строгими нижними границами
  (`max_total_members >= 1`, `max_active_members >= 1`, `max_active_members <= max_total_members`,
  `max_isolated_worktrees >= 2` для режима `isolated`, `team_budget_usd > 0.0`). Проектный `.kalita/config.toml` может
  **только ужесточать** их (или ставить `max_total_members = 1`).
- **Доверие к чужому `.kalita/teams/` (Доктрина #13):** `$XDG_STATE_HOME/kalita/` распространяется на `.kalita/teams/`;
  чужие командные запуски из клонированных репозиториев никогда не открываются и не продолжаются без подтверждения и
  **отказывают fail closed в неинтерактивных запусках без TTY и CI**.
- **Шлюз политик в брокере:** режим `manual` по умолчанию переводит `recruit` и `submit` в `ask` (без TTY срабатывает
  fail-closed отказ). Проверки выполняются **внутри обработчика RPC хост-брокера** (по непредсказуемому попирному
  сокету `<peer-nonce>/broker.sock` с переносимой проверкой UID пира и активного PGID `bash`), исключая случайный обход
  через обёртки shell или скрипты. Запрос одобрения показывает полную очищенную от ANSI/OSC/C0 нагрузку RPC (флаги и
  `handoff` для `recruit`; заголовок и сводку затронутых файлов/диффа для `submit`). Каждое ожидающее одобрение
  привязано к `(peer_id, ticket)`, поэтому выход `bash`, таймаут, `Cancel` или EOF немедленно отменяют его, а фиксация
  требует повторной проверки `Phase::Running(same_ticket) && !cancelled` под координационным мьютексом. Таймаут команды
  `bash` продолжает идти во время ожидания одобрения `manual` наряду с отдельным ограниченным таймаутом одобрения
  (меньшим, чем таймаут ответа CLI `kalita-team`): если `bash` завершается по таймауту во время ожидания одобрения,
  запрос отменяется и ни `submit`, ни `recruit` не фиксируются. Для `submit` неизменяемый OID снимка, прямое
  сканирование его блобов на секреты и строгий fast-forward CAS гарантируют, что одобренный дифф точно совпадает с
  влитым коммитом.
- **Монотонность привилегий при `recruit`:** нанятые пиры наследуют и не могут ослабить режим `ro`/`rw`, режим `manual`
  и правила одобрения.
- **Валидация ID, квоты DoS, маскирование секретов и санитайзер:** генерируемые хостом идентификаторы (`run_id`,
  `peer_id`, `session_id`) строго проверяются по шаблону `[A-Za-z0-9_-]+`. Лимиты размера нагрузок (`<= 4 KB` заметка/
  `handoff`/`send`/`retire`, `<= 1 KB` `wait`, `<= 200 B` `submit --title`), квоты частоты и числа вызовов на **все**
  RPC-глаголы (включая `recruit`, `submit`, `sync`, `board`, `send`, `wait`, `retire`, `peers`), ограниченный по
  сообщениям и байтам `inbox` с фактологическим backpressure (обходится только отбоями непрочитанного при `retire`),
  лимиты активной доски (`max_board_notes`, `max_board_bytes` с учётом дельт `edit`), общий лимит мутаций WAL за запуск
  (`max_team_wal_records`/`max_team_wal_bytes`) и лимиты файлов/байтов `work/out/` команды защищают состояние
  координатора. Маскирование секретов до записи в `team.jsonl` покрывает доску, логируемый `--scope`, `PeerMessage`,
  `handoff`, `wait --note`, `retire --note` и `submit --title`, дополняя файловый сканер секретов в
  `IsolatedInit`/`submit`. Санитайзер ANSI/OSC/C0 очищает все строки брокера и имена конфликтных файлов git до вывода в
  TUI/CLI.

## 8. Интерфейс (`kalita-tui` и headless CLI)

- **TUI (`kalita-tui` определяет и рендерит `UiEvent`, не зависит от `kalita-team` и `kalita-host`):**
  - Пока `N = 1`, интерфейс идентичен `v1.0.0` (никаких панелей и дашбордов).
  - При `N > 1` в строке статуса появляется компактный блок команды (`team 3/4 · total 5/16 · $1.18/$5.00`) с
    приоритетным сокращением на узких окнах (никогда не скрывая `auto`/`manual`).
  - В основном потоке выводятся короткие маркеры ключевых событий команды (`[team] A1 recruited A2 (fork, shared)`,
    `[team] A2 retired`).
  - Компактная палитра переключения пиров (все состояния `Pending`/`Active`/`Idle`/`Waiting`/`Paused`/`Retired`/
    `Failed`, явное возобновление `Paused`-пиров, сохранение позиции скролла и черновика ввода для каждого пира,
    троттлинг фонового рендера) и просмотрщик доски (с переключением в историю правок, через санитайзер ANSI/OSC/C0).
  - Ненавязчивая очередь `manual`-подтверждений от всех пиров (команды и брокерные `recruit`/`submit`) с указанием
    `peer_id` и полной ANSI/OSC/C0-очищенной команды или нагрузки/сводки диффа RPC, не перехватывающая фокус при
    непустом поле ввода.
- **Headless CLI (неинтерактивный режим):**
  - События и прогресс команды при `N > 1` идут в `stderr` с детерминированным префиксом `[peer:<id>]`, а в `stdout`
    выводится только итоговый ответ последнего завершающего пира (для чистого пайпинга).
  - Коды возврата: `0` при чистом завершении (`Idle { Done }` / `Retired`), ненулевой код при исчерпании
    бюджета/дедлайна, отказе `Denied`, остановке в `Paused` или терминальном `Failed` всех пиров.
  - Любой незнакомый каталог `.kalita/teams/` или `manual`/`ask` запрос (команда, `recruit`, `submit`) без TTY
    отклоняется fail closed (`Denied`).

## 9. Верификация и тесты (`v2.0.0`)

1. **`kalita-team` (100% покрытие строк в `justfile`, чистые детерминированные property-тесты):**
   - Инварианты `TeamState`: дубликаты `peer_id`, невалидные ID, отклонение переполнения `u64::MAX`, коммит/отмена
     `Pending`, `RecruitReady` без `RecruitBegin`, отказ `send` по `Paused`/`Idle { Limit|Truncated|Refused }`
     /`Retired`/`Failed`/себе, повторный `retire`, FIFO-очередь `max_active_members` (включая как `RecruitReady`, так
     и проснувшихся пиров) + сброс coalescing при `active == 0`, транзиентная конкуренция резервов бюджета/ходов vs
     реальное исчерпание, `NaN`/отрицательные лимиты, `Option<kalita_core::Price> == None` + `team_max_turns`,
     идемпотентность `PeerSpend`, детерминизм `DeadlockWake`/`PeerProgress` (числовой порядок `A2 < A10`, учёт `A1` в
     лимите 3 пробуждений, ограничение `!run_paused` после `Esc`/падения/приостановки запуска с паузой таймеров
     `Waiting`), обновления `base_oid` через `WorktreeAttached`, `saturating_sub` при скачке часов назад,
     `OperatorTurn`, переходы всех вариантов `kalita_core::Stop`.
   - Инварианты доски и DM: запрет правки/удаления удалённой заметки, `--rev` CAS, покомпонентное пересечение `claim`,
     атомарное снятие `claim` при `Retired`/`Failed`, правила `rw` (свои `claim` vs общие `note`), матрица `ro`
     (только `note`, только свои), лимиты активной доски и общих мутаций WAL, квоты `send`, backpressure `inbox`
     (обходится отбоями непрочитанного) и дедупликация `PeerMessage` по `msg_id`.
2. **`kalita-core` (100% покрытие строк, property-тесты с падениями):**
   - Совместимость `VERSION = 1 -> 2`: живой `Input::Open` ограничен `VERSION`, воспроизведение `1..=VERSION` отклоняет
     даунгрейд `2 -> 1` и запрещает `Record::Seed` и `Stop::Parked` в `v1`-логах, апгрейд `1 -> 2` в `Phase::Idle` при
     `--resume` (с fail-closed отказом брокера при `A1.session.version < VERSION`) и защита `Park` на `v1`.
   - `Record::Seed`: `accepted_edit == edited`, `next == next_ticket`, `next_ticket < u64::MAX`, `session.version >= 2`
     (совместимость будущих воспроизведений), запрет пустого/повторного `Seed`, исключение `tail`.
   - `Input::Ran { park }` и `hold_ask` / `Input::Admit`: приоритет `cancelled` над `edit` и `Park`, применение `edit`
     до `Stop::Parked`, проверка `inbox` до дренажа `calls` как `NotRun`, отсутствие лишнего `Effect::Ask`,
     долговечность `Phase::Ready` при `kill -9`, совместимость `v1` `go_on` vs `v2` `go_on` (`has_human_inbox &&
     (Asking || cancelled)`), перевод удерживаемых в `Phase::Ready` пиров в `Phase::Idle` через `Input::Interrupt`
     (включая `Esc` и `team_deadline_s`) и `Esc` при `human: false` в `inbox`.
3. **Интеграционные тесты хоста, политик и `kill -9` (с фиктивной моделью):**
   - Инъекция `kill -9` в WAL: повышение `1 -> 2` до/после `team.ref` (плюс гонка staging с `kalita clean`),
     коммит/отмена/падение `IsolatedInit`, `RecruitBegin..Ready` (долговечный `handoff`), `SyncBegin..End`
     (восстановление из `pre_sync_tree` и сдвиг `peer.base_oid = target_tip` в `SyncEnd` даже при маркерах конфликтов),
     `MergeBegin..End` (строгий fast-forward CAS со сдвигом `peer.base_oid` при `actual == new_tip` и отказом при
     устаревшей базе с требованием `sync`), обрыв хвоста `team.jsonl`, дозаполнение `PeerSpend` по watermark (`ticket
     >= peer_start_ticket`), атомарная пачка `PeerRetired`+`ClaimReleased`+отбой непрочитанных и дедупликация `msg_id`,
     восстановление `RunPaused` + `Paused` по всем нетерминальным пирам (блокирующее автопробуждение `Waiting` по
     дедлоку и удаляющее оставшиеся worktree уже `Retired`/`Failed` пиров), очистка осиротевших сокетов при
     `--resume` и `kalita clean --teams` с `LOCK_NB` (удаление только worktree Kalita).
   - Тесты политик, брокера и гигиены: непредсказуемый `<peer-nonce>/broker.sock` + переносимая аутентификация по
     UID/PGID, предел `sun_path <= 103` байт и fallback при невалидном/длинном `$XDG_RUNTIME_DIR` (`O_NOFOLLOW` на
     конечном каталоге `mkdtemp`), обход RPC брокера через `sh -c` в `manual`/headless -> `Denied`, отмена ожидающего
     одобрения `(peer_id, ticket)` при выходе/таймауте/`Cancel`/EOF `bash` плюс повторная проверка после одобрения,
     отказ `ro -> rw`, завышение лимитов в `.kalita/config.toml` -> отказ, отклонение `board post --scope` с обходом
     пути/`.git`/`.kalita/`/выходящими симлинками, маскирование секретов при записи в `team.jsonl` (`board`, `--scope`,
     `PeerMessage`, `handoff`, `wait --note`, `retire --note`) и `submit --title`, очистка `key_env` и защитные флаги
     хост-`git` (хуки репозитория не запускаются), исключение игнорируемых `.gitignore` секретов и FD-привязанное
     `IsolatedInit` / прямое по блобам `submit` отклонение секретов (ноль секретов в `kalita/team-<run>`), транзитивное
     наследование `A1 -> A2 -> A3` зафиксированных `work/out/` копированием в свежие файлы (без жёстких ссылок, утечки
     живого вывода и подмены путей), чужой `.kalita/teams/` (fail closed без TTY), права `0700`/`0600` и длинный путь
     репозитория (> 120 байт).
   - Сквозные тесты workspace: запрет смешивания `shared` и `isolated` (включая `Pending` в одном батче и
     общезапусковой контроль `ro` пока `IsolatedInit` в ожидании), миграция ранее нанятых `ro`-пиров (`WorktreeAttached`
     со сдвигом `peer.base_oid`) и учёт слотов в `IsolatedInit`, `isolated` + `ro` снимок и `sync`, уведомление о `cwd`
     при `IsolatedInit`/`--fork` при сохранении `Session.root == project/`, нерождённый `HEAD`, прохождение строгого
     CAS у `submit` после разрешения конфликтов, повторная проверка грязного worktree при `retire` после выхода
     относительно `peer.base_oid` без `--discard`, защита грязного `Idle` (лимит 2 повтора -> `Paused`) для всех
     `rw`-пиров (плюс `RunPaused` приостановленного запуска, блокирующий автопробуждение `Waiting`-соседа), сохранение
     worktree в приостановленных запусках, очистка при чистом завершении + ленивое пересоздание worktree (с отказом
     при удалении/внешней правке ветки и записью `WorktreeAttached`) и полный цикл `1 -> N -> 1` с чистой веткой
     `kalita/team-<run>` без правки `project/`.
4. **Автотесты TUI и headless (`PTY`/`vt100`):** поток от нескольких пиров с троттлингом фона, приоритетное сокращение
   узкого статус-бара (сохраняя `auto`/`manual`), ANSI/OSC/C0-инъекция через доску/DM/`submit`, очередь `manual`
   (команды + `recruit`/`submit`) без перехвата фокуса, разделение `stderr`/`stdout` в headless CLI.
5. **Инструментарий репозитория (`v2.0.0`):** расширить `scripts/check_repo_rules.py` проверкой чистоты `kalita-team`,
   добавить `-p kalita-team` в `justfile` (`cover`), добавить `team` в `SCOPES` (`CONTRIBUTING.md`,
   `changelog/README.md`, `scripts/check_changelog.py`, `scripts/check_commit_msg.py`), оформить `breaking = true` в
   `changelog/` при повышении `VERSION`.
