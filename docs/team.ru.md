# Самоуправляемые команды агентов

[English](team.md) | Русский

Спецификация бесшовной мультиагентной координации Kalita (`kalita-team`), запланированной на `v2.0.0`.
По мотивам *Self-Managing Agent Teams Achieve Collective Intelligence* (`arXiv:2612.34628v1`, Dec 2026), адаптировано
под [DOCTRINE.ru.md](../DOCTRINE.ru.md), [docs/architecture.html](architecture.html) и
[docs/memory.ru.md](memory.ru.md).

## 1. Продуктовая цель: бесшовная эластичность `1 -> N -> 1`

Пользователь **не должен думать о запуске роя** и выбирать специальные режимы вроде `--swarm`:

1. Пользователь запускает `kalita` как обычно и формулирует задачу.
2. Всегда стартует **один агент (`A1`)** в стандартной песочнице `bwrap`. На простых и последовательных задачах `A1`
   работает один: `N = 1`, нулевой оверхед по токенам, процессам, веткам и диску.
3. Системный промпт (`Session.system`, ~200 слов) **строго статичен** (Доктрина #7, неизменен для `State::can_open`):
   в 2–3 фактологических строках он описывает доступную в `bash` утилиту `kalita-team` без ролей, жёстких воркфлоу и
   **без изменяемых лимитов**. Актуальные лимиты и состояние команды агент видит в фактологическом счётчике хоста
   (`human: false`), в выводе `kalita-team peers` и в ответах брокера.
4. Если `A1` решает, что задача выигрывает от параллельной работы или независимой проверки, **агент сам вызывает
   `kalita-team recruit ...`**. Хост лениво повышает сессию до командного запуска (`1 -> N`), пиры координируются
   через редактируемую доску и прямые сообщения, уходят в `wait`/`retire`, и команда схлопывается обратно.
5. Пока `N = 1`, интерфейс идентичен `v1.0.0`. При `N > 1` в строке статуса появляется сводка команды и расход `$`.

### Сценарии жизненного цикла, завершения и продолжения диалога

- **Единый реестр состояний пира в `TeamState`:** `Active`, `Idle { stop }`, `Waiting { until }`, `Paused`, `Retired`,
  `Failed { reason }`.
- **FIFO-очередь слотов `max_active_members`:** лимит ограничивает число одновременно выполняющих `Asking`/`Running`
  пиров. Проснувшиеся из `Waiting`/`Idle` пиры ставятся в FIFO-очередь планировщика координатора и получают слот по
  мере освобождения — так пробуждение никогда не нарушает `max_active_members` и не падает ошибкой.
- **Полная таблица переходов `kalita_core::Stop -> TeamState`:**
  - `Stop::Done` -> `Idle { Done }` (пир освобождает слот исполнения, остаётся пробуждаемым через `send` или ввод
    человека; открытые `claim`-заметки помечаются как `owner_state=idle` в `board search`).
  - `Stop::Parked` (после `kalita-team wait`) -> `Waiting { until }` (освобождает слот исполнения).
  - `Stop::Parked` (после `kalita-team retire`) -> `Retired` (атомарно снимает все открытые `claim`-заметки пира в той
    же записи WAL; освобождает слот; пир необратимо завершён).
  - `Stop::Limit | Stop::Truncated | Stop::Refused` (а также достижение командных `team_budget_usd` /
    `team_max_turns` / `team_deadline_s`) -> **восстановимое** состояние `Idle { stop }` / `Paused` (открытые `claim`
    помечаются `owner_state=paused`, а живые сессии сохраняются, чтобы оператор мог продлить бюджет через
    `OperatorTurn`).
  - `Stop::Overflow` -> хост сначала выполняет штатную аварийную выгрузку (`v0.3.0`); только при невосстановимом
    переполнении пир переходит в терминальное `Failed { Overflow }` с автоснятием `claim` и фактологическим
    уведомлением ожидающих пиров.
  - `Stop::Fault` или оборванный `RecruitBegin` -> терминальное `Failed { reason }` с автоснятием `claim` и
    фактологическим уведомлением ожидающих пиров.
  - `Stop::Interrupted` -> `Paused` (после `Esc`; открытые `claim` сохраняются до продолжения или завершения запуска).
  - `Stop::Crash` (после `Core::recover` при `kill -9`) -> запуск ставится в `Paused`, оператор видит состояние пиров
    и явно выбирает продолжение.
- **Нормальное завершение запуска:** запуск завершается, когда нет ни одного `Active` и ни одного `Waiting` пира (все
  оставшиеся в `Idle`, `Paused`, `Retired` или `Failed`).
  - Если `A1` в `Waiting` и других `Active`-пиров не осталось, хост будит `A1` с фактологическим уведомлением
    `[team] no other active peers remain`, чтобы `A1` проверил итог и ответил пользователю.
  - Если `A1` ушёл в `Retired` раньше остальных, команда продолжает работать, пока не завершится последний активный
    пир; его итоговый ответ (плюс краткая сводка доски/ветки) выводится пользователю.
- **Дедлок «все спят»:** если `active == 0` и `waiting > 0` (даже при наличии `--timeout`, так как при `active == 0`
  никто не выполняет работу), хост немедленно и детерминированно будит ровно одного пира — ожидающего дольше всех
  (при равенстве — с минимальным `peer_id`) — с `human: false` заметкой `[team] deadlock: no active workers remain`.
  После 3 подряд дедлок-пробуждений без прогресса (без правок файлов, записей на доску и новых `submit`) команда
  переводится в `Paused` с уведомлением оператору.
- **Продолжение диалога (follow-up ход человека):**
  - Если есть нетерминальный (`Idle`/`Waiting`/`Paused`) корневой или последний отвечавший пир — ввод человека
    (`human: true`) доставляется ему (в TUI пользователь также может выбрать любого нетерминального пира).
  - Если **все** пиры в `Retired`/`Failed` (`N -> 0`), новый ввод человека открывает новую сессию с приложенной
    краткой `human: false` сводкой завершённого запуска (`team_run_id`, ветка, незакрытые заметки доски).
  - Новый `human: true` ход записывает в `team.jsonl` единую эпоху `OperatorTurn`, обновляя бюджет хода команды
    (`team_budget_usd` и `team_max_turns`) **один раз** на операторское сообщение; состояние доски в `team.jsonl` и
    `max_total_members` сохраняются в рамках запуска (пока оператор не начал новую сессию).
- **Прерывание человеком (`Esc`):** хост ставит `Cancel` всем активным пирам (`Asking`/`Running`), завершает все
  дочерние группы процессов (`bwrap` и брокерные `git`-подпроцессы: `SIGTERM` -> 500 мс -> `SIGKILL`), **дожидается
  завершения/отмены всех in-flight RPC брокера**, переводит все нетерминальные пиры в `Paused` и возвращает ввод
  оператору.

## 2. Примитивы SMAT поверх одного инструмента `bash`

Инвариант Доктрины #3 сохраняется полностью: `Session.tool` — единственный `bash`. Внутри песочницы смонтирована
read-only тонкая CLI-утилита `kalita-team` (отдельный бинарь/обёртка, в отличие от чистой библиотеки
`crates/kalita-team`), говорящая с хост-брокером по `0600` Unix-сокету. Операции `wake` и прямой почты SMAT объединены
в единую команду `send`, а типы доски упрощены до `claim` и `note` — меньше команд и ноль двусмысленности для модели.

Идентификаторы `run_id` и `peer_id` (`A1`, `A2`, ...) генерируются **строго хостом** в безопасном ASCII-алфавите
`[A-Za-z0-9_-]` (модель не задаёт произвольные имена).

### 2.1. Структура команды и прямые сообщения

| Команда | Эффект и семантика |
|---|---|
| `kalita-team recruit --fork\|--fresh [--workspace shared\|isolated\|ro] --note "<handoff>"` | Создаёт равноправного пира. Наниматель не блокируется. Дефолт `--workspace`: для `rw`-пира совпадает с режимом запуска (`shared` или `isolated`), для `ro`-пира — строго `ro` (`shared`/`isolated` отклоняются fail closed). Лимит `handoff <= 4 KB`. Возвращает `peer_id` или фактологический отказ (`max_total_members`, `team_budget_usd`, `team_max_turns`, `team_deadline_s`, `--no-sandbox`, конфликт режимов workspace, `Denied` политикой). |
| `kalita-team wait [--timeout <sec>] [--note "<reason>"]` | Регистрирует намерение приостановки (`--timeout` ограничен `1..=3600` с; `--note <= 1 KB`). Фактический перевод в `Waiting` фиксируется в WAL **только после чистого выхода текущего `bash` (`Exit::Code(0)`) и при пустом `inbox`**. |
| `kalita-team send <peer_id> --body "<text>"` | Объединяет `wake` и прямую почту SMAT (`<= 4 KB`, `human: false`, метка отправителя `from=<id>(rw\|ro)`). Сначала записывает `TeamRecord::PeerMessage { msg_id, .. }` в `team.jsonl` до ответа `OK` (без преждевременной записи в `journal.jsonl`, т.к. `Core::handle(Input::User)` синхронно запускает `Ask`), будит `Waiting`/`Idle` получателей с окном coalescing 200 мс в координаторе или добавляет в `inbox` `Active`-пиру. Ошибка для `Retired`/`Failed`/неизвестных пиров; watermark доставки и дедупликация по `msg_id` относительно `journal.jsonl` исключают дубли после `kill -9`; непрочитанное у ушедшего в `Retired` возвращает `human: false` отбой. |
| `kalita-team retire [--discard] [--note "<summary>"]` | Регистрирует намерение необратимого выхода (`--note <= 4 KB`). В режиме `isolated` отклоняет выход при наличии несохранённых/неотправленных правок в worktree, если не передан `--discard`. Фактический перевод в `Retired` и атомарное снятие `claim` фиксируются в WAL **только после чистого выхода `bash` (`Exit::Code(0)`)**. |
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
| `kalita-team board post --type claim\|note [--scope <rel-path>] --body "<text>"` | Публикует запись (`<= 4 KB`); возвращает `note_id` и список пересекающихся активных `claim` при `--type claim --scope`. `--scope` валидируется через `openat` + `O_NOFOLLOW` внутри корня проекта (без `..`, симлинков и `.kalita/`). |
| `kalita-team board search [<query>] [--type claim\|note] [--author ...] [--limit N]` | Ищет только среди **активных (неудалённых)** последних версий записей (0 выдач устаревших/снятых `claim`). |
| `kalita-team board edit <note_id> --body "<text>"` | Обновляет активную запись на месте; отклоняет правку удалённой записи (монотонность tombstone). |
| `kalita-team board delete <note_id>` | Помечает запись удалённой из всех будущих `search` (в WAL история сохраняется для аудита). |

**Матрица прав `ro`-пира на доске (однозначно, без исключений):**

- `ro`-пир может публиковать **только** `--type note` (никогда `claim`).
- `ro`-пир может вызывать `board edit` / `board delete` **только для своих собственных заметок**.

### 2.3. Брокерный git (только режим `isolated`)

- `kalita-team sync` и `kalita-team submit --title "<msg>"` (`<= 200 B`) — доступны только `rw`-пирам в режиме
  `isolated` (`git worktree`), см. раздел 5.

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

- **`kalita-core`**: чистый односессионный автомат (`Idle`, `Asking`, `Running`), журнал, `plan`, порты. Ничего не
  знает о командах, пирах и доске.
- **`kalita-team`** (добавляется только в `v2.0.0`): чистая библиотека (`forbid(unsafe_code)`, без `std::fs`,
  `std::process`, `std::net`, `std::env`, системных часов и `async` — проверяется расширенным
  `scripts/check_repo_rules.py`, покрытие 100% строк в `justfile`). Зависит **только** от `kalita-core`.
  - Единая чистая свёртка `TeamState::apply(&TeamRecord)` поверх одного версионированного `team.jsonl`
    (`TEAM_SCHEMA_VERSION = 1`), включающего жизненный цикл пиров, мутации доски (`BoardPosted`, `BoardEdited`,
    `BoardDeleted`, атомарное `ClaimReleased`), `PeerMessage`, `OperatorTurn` и WAL-записи (`IsolatedInit`,
    `RecruitBegin`/`Ready`, `MergeBegin`/`End`).
  - Самодостаточный лексический поиск по активным заметкам доски (токенизация + BM25/триграммы, ~100 строк без
    зависимости от `kalita-memory`).
  - Явная передача меток времени `now: Millis` снаружи; расчёт дедлайна с исключением интервалов `Paused`.
- **`kalita-host`**: однопировый рантайм, `bwrap`-песочница, `bash`-исполнитель, файловый журнал, защищённые
  git-worktree примитивы и транспорт `0600` Unix-socket брокера с тонким трейтом обработчика (не импортирует
  `kalita-team` и `kalita-memory`).
- **`kalita` (бинарник)**: единственное место, где живут мультиагентный координатор (управляет N раннерами
  `kalita-host`, FIFO-очередью исполнения и одним `TeamState` под координационным мьютексом), маршрутизатор RPC
  брокера (`mem` / `team` / `board` / `git`), резервирование бюджета и внешний UI-конверт (`UiEvent`) для
  `kalita-tui` (`ROADMAP.ru.md` `v1.0.0` «внешний конверт UI»).
- **`kalita-tui`**: рендерит внешний `UiEvent` (потоки пиров, статус команды, просмотр доски, очередь `manual`) без
  зависимости от `kalita-team` и `kalita-host`.

### 3.2. Точные минимальные изменения в `kalita-core` (в `v2.0.0`)

В `v2.0.0` `VERSION` повышается относительно замороженной схемы `v1.0.0` (`VERSION = 1` -> `VERSION = 2`), с явной
поддержкой чтения журналов `1..=VERSION` в `State::can_open` / `Core::recover` (запрещая новые записи в журналах `v1`).
С учётом лимита 500 строк ([CONTRIBUTING.md](../CONTRIBUTING.md)), `crates/kalita-core/src/machine.rs` разбивается на
подмодули с `/*! ... */` заголовками.

1. **Инициализация форка (`Record::Seed`):**
   - Новый вариант `Record::Seed { items: Vec<Json>, edited: bool, next_ticket: Ticket }` и вход `Input::Seed`
     (происхождение сессии уже хранится в предшествующем `Record::Open(Session { parent: Some(recruiter_session),
     .. })`).
   - **Законность (`is_legal`):** разрешён строго в девственной сессии новой версии после первого `Open`:
     `!items.is_empty() && session.version == VERSION && Phase::Idle && next == 0 && replies == 0 && context.is_empty()
     && tail.is_empty() && inbox.is_empty() && notes.is_empty() && !edited && !accepted_edit && last_good.is_none()`.
   - **Применение (`apply`):** устанавливает `self.context = items`, `self.edited = edited`,
     **`self.accepted_edit = edited`** (чтобы последующий `Record::Revert` не сбросил `edited` и не сломал Claude
     `drop_block`), **`self.next = next_ticket`** (исключая коллизии имён `out/<ticket>_*.txt`), `self.last_good =
     None`, `self.same_start = false`.
   - **Источник `items` для `--fork`:** строго валидированный в памяти `recruiter.state()` (никогда
     `work/transcript.json` с диска!), конкретно `last_good.as_deref().unwrap_or(&context)` с
     `edited = recruiter.state().accepted_edit` и `next_ticket = recruiter.state().next`. Текущий `tail` нанимателя
     (содержащий незакрытый `tool_use` вызова `recruit`) **не копируется**. Поддельные правки роли `user` в
     `transcript.json` в `auto` **жёстко блокируются** (`v0.3.0`). Форк разрешён только внутри одного `Endpoint` и
     формата.
   - **Безопасное наследование `work/out/`:** список разрешённых имён файлов вывода берётся **строго из хостовых
     записей `Record::Begin { out }` журнала нанимателя** (никогда не парсится из редактируемого моделью `Seed` JSON!).
     Каждый файл валидируется как одиночный basename, открывается через `openat` + `O_NOFOLLOW` (только обычный файл,
     в пределах общего дискового лимита `work/out/` команды) и пробрасывается RO по исходному пути
     `child/work/out/<ticket>_*.txt` (сохраняя все ссылки в байт-идентичном `Seed` без коллизий и не монтируя живой
     каталог `parent/work/out/`).
2. **Приостановка без лишнего хода LLM (`Stop::Parked` + `Park` enum в `Input::Ran`):**
   - В `kalita-core` остаются ровно **три устойчивых фазы** (`Idle`, `Asking`, `Running`) и единый командно-нейтральный
     `Stop::Parked` (никакого `Stop::Retired` в ядре нет).
   - `Input::Ran` принимает `park: Park` (`Park::None | Park::IfQuiet | Park::Always`).
   - **Точный порядок в `Core::handle` после `Record::End`:**
     - `Park::None` -> штатный `advance()`.
     - `Park::IfQuiet` -> **сначала** проверяется `state.inbox.is_empty()`: если пуст — оставшиеся в `state.calls`
       вызовы дренируются как `RunStatus::NotRun` и пишется `Record::Stop { why: Stop::Parked }` -> `Phase::Idle` (без
       `Effect::Ask`); если `inbox` не пуст — парковка отменяется и идёт штатный `advance()`.
     - `Park::Always` -> безусловно дренирует оставшиеся `state.calls` как `RunStatus::NotRun` и пишет
       `Record::Stop { why: Stop::Parked }` -> `Phase::Idle` (без `Effect::Ask`).
   - **Приоритет намерений на одном `ticket` в брокере:** `cancelled` (`Esc`) > `retire` (`Park::Always`) > `wait`
     (`Park::IfQuiet`), фиксируется только при `Exit::Code(0)`.
3. **Защита `Esc` от `human: false` в `inbox`:**
   - В `State` добавляется `has_human_inbox: bool` (ставится на `Record::User { human: true }`, сбрасывается в
     `settle`). В `Record::Stop`: `go_on = *why == Stop::Interrupted && self.has_human_inbox`.
4. **Атомарный допуск бюджета без ложных убийств при конкуренции резервов:**
   - Координатор под мьютексом **до** вызова `core.handle` оценивает консервативный резерв `est_cost` следующего `Ask`
     (`context_tokens` + `max_output_tokens` по прайсу `Endpoint`) с fail-closed проверкой `NaN`/`Inf`/< 0, протяжкой
     `team_cost: Option<f64>` и лимитом `team_max_turns`:
     - **Бюджет достаточен** (`team_spent + sum(active_reservations) + est_cost <= team_budget_usd`): ставит
       `peer.limits.cost = peer.state().run_cost + reservable_delta`, вызывает `core.handle` и при `Effect::Ask(ticket)`
       фиксирует резерв в памяти (списывая фактический расход на `Reply` или снимая резерв на `Fault`/`Interrupt`).
     - **Временная конкуренция резервов** (`active_reservations > 0 && team_spent < team_budget_usd`): пир **не
       убивается** `Stop::Limit`, а ставится в очередь ожидания координатора до завершения ближайшего in-flight `Ask`.
     - **Реальное исчерпание** (`team_spent >= team_budget_usd`, либо `active_reservations == 0` и не помещается даже
       один запрос): ставит `peer.limits.cost = 0.0` (что сработает даже при `human: true`, сбрасывающем
       `run_cost = 0.0`), чтобы `Core::advance` чисто записал `Stop::Limit` -> восстановимое `Idle { Limit }` **до**
       `Record::Ask`.

## 4. Хранилище в `project/.kalita/`, права доступа и `kill -9`

```text
project/.kalita/                      # 0700
  .gitignore                          # *
  config.toml                         # 0600; может только ужесточать лимиты / выключать команду
  home/                               # 0700; $HOME для A1 (не переезжает при 1 -> N!)
  memory/                             # 0700; долгосрочный граф проекта (v0.6.0)
  cache/                              # 0700; перестраиваемые индексы
  sessions/                           # 0700
    2026-12-30_task/                  # 0700; A1 остаётся здесь на всё время жизни
      session.lock                    # 0600; flock (O_CLOEXEC)
      team.ref                        # 0600; атомарная точка фиксации повышения 1 -> N
      journal.jsonl                   # 0600
      work/                           # 0700 (work/out/ — RO в bwrap)
  teams/                              # 0700
    2026-12-30_01JXYZ/                # 0700
      team.lock                       # 0600; flock (O_CLOEXEC)
      team.jsonl                      # 0600; ЕДИНЫЙ WAL состава, доски, DM, бюджетов, git (v1)
      peers/                          # 0700
        A2/                           # 0700
          journal.jsonl               # 0600
          work/                       # 0700 (work/out/ — RO в bwrap)
          home/                       # 0700
      worktrees/                      # 0700; создаётся лениво только при режиме isolated
        A1/
        A2/
```

**Рантайм-сокеты вне `project/.kalita/`** (обход лимита Linux `AF_UNIX` `sun_path` 108 байт):
`$XDG_RUNTIME_DIR/kalita/<short-run>/<peer>.sock` (`0700` каталог, `0600` сокет), монтируется в `bwrap` через
**`--ro-bind`** в фиксированный `/run/kalita/`. Если `$XDG_RUNTIME_DIR` не задан (headless SSH/CI), создаётся
приватный `mkdtemp` каталог `0700` с проверкой владельца `fstat` и `O_NOFOLLOW` (никогда фиксированный `/tmp/kalita/`).
Все ФД хоста открываются с `O_CLOEXEC`; сокеты закрываются и удаляются при завершении пира.

### Устойчивость к `kill -9` и ленивое повышение `1 -> N`

1. **Якорение `A1` без инверсии блокировок:** при первом `recruit` каталог `sessions/<id>/` и `.kalita/home/` не
   переносятся. Чтобы избежать инверсии порядка `team.lock` / `session.lock` (ведь `A1` уже держит `session.lock`),
   хост создаёт и блокирует `team.lock` во временном staging-каталоге, записывает `TeamInit`, атомарно переименовывает
   каталог в `teams/<run-id>` и атомарно записывает `sessions/<id>/team.ref` (`O_NOFOLLOW` + temp + `rename`).
   `team.ref` является точкой фиксации повышения; `kalita clean` и `--resume` используют строго неблокирующий
   `LOCK_NB` и детерминированно зачищают каталоги без `team.ref`.
2. **Единый WAL (`team.jsonl`) без split-brain:** жизненный цикл пиров, доска (включая атомарное `ClaimReleased`),
   `PeerMessage` и `OperatorTurn` пишутся атомарными пачками с цепочкой контрольных сумм и отбрасыванием оборванного
   хвоста.
3. **WAL на побочные эффекты:**
   - `RecruitBegin -> RecruitReady`: при `kill -9` между ними восстановление помечает `peer_id` как `Failed`
     (учитывается в `max_total_members`, чтобы краш-луп не обходил лимит) и удаляет недосозданный каталог, worktree и
     ref.
   - `IsolatedInit`: атомарно фиксирует `base_oid` и перевод `A1` в `worktrees/A1` после завершения `bash` с `recruit`.
   - `MergeBegin -> MergeEnd`: при падении сверяет фактический OID `refs/heads/kalita/team-<run>`; `submit`
     идемпотентен для уже закоммиченной, но не влитой ветки пира.
4. **Восстановление и очистка:** при открытии прерванного (`kill -9`) запуска хост прогоняет `Core::recover` по каждому
   пиру (`Stop::Crash`) и переводит всех ранее `Active` пиров в `Paused` в `team.jsonl` (без автозапуска в фоне).
   `kalita clean --teams` (входит в `--all`) использует `LOCK_NB`, удаляет пути через `openat` + `O_NOFOLLOW` и чистит
   осиротевшие `git worktree` тем же защищённым вызовом git, что и брокер.

## 5. Режимы workspace, переход `1 -> N` и защищённый хост-git

**Инвариант несмешивания писателей:** в одном запуске **нельзя смешивать RW-пиров `shared` и `isolated`**. Режим `ro`
совместим с любым режимом.

1. **`shared` + `ro` (бесшовный дефолт для `1 -> N`):**
   - `A1` и `rw`-пиры монтируют `project/` RW (`.git` RO), координируясь через `claim`-заметки на доске; у каждого пира
     свои `home/` и `work/` (`work/out/` RO). После найма первого `shared`-пира запрос `--workspace isolated` в этом
     запуске отклоняется.
2. **`isolated` + `ro` (выбирается на первом `recruit --workspace isolated` в git-репозитории):**
   - **Отложенный снимок без гонки хвоста `bash`:** при первом `recruit --workspace isolated` брокер валидирует
     политики и репозиторий и возвращает предварительный `peer_id`, но **снятие `base_oid` и создание `worktrees/A1` и
     `worktrees/A2` (WAL `IsolatedInit`) выполняются после чистого выхода текущего `bash` у `A1`** — так ни одна
     команда в хвосте того же `bash` не сможет изменить `project/` после снимка. На следующем `bash`-вызове `A1` уже
     смонтирован в `worktrees/A1` по пути `Session.root` (сохраняя пути в `--fork` контексте и `Record::Open.root`) и
     использует `kalita-team sync` / `submit` наравне со всеми; исходный `project/` не меняется.
   - **Снимок базы без утечки секретов и `.kalita/`:** через чистый git plumbing (без изменения `HEAD`, ветки и индекса
     пользователя), с безусловным исключением `.kalita/` и `.git`, строгим соблюдением `.gitignore`, tracked-файлами и
     ограниченными по числу/байтам и проверенными на секреты untracked-файлами.
   - **Защита хостового `git` от RCE и побега из песочницы:**
     - Все вызовы `git` на хосте идут в убиваемой группе процессов с таймаутом и изоляцией конфига:
       `GIT_CONFIG_NOSYSTEM=1`, `GIT_CONFIG_GLOBAL=/dev/null`, `-c core.hooksPath=/dev/null -c core.fsmonitor=false -c
       core.attributesFile=/dev/null -c diff.external= -c core.pager=cat -c submodule.recurse=false -c
       protocol.file.allow=never`.
     - До запуска брокер сканирует **все** локальные конфиги (`commondir/config` и `gitdir/config.worktree`, открытые с
       `O_NOFOLLOW`, с верификацией через `git config --local --list --no-includes`) и **отклоняет** `isolated` (fail
       closed) при наличии `extensions.worktreeConfig`, любых неизвестных `extensions.*`, `filter.*`, `merge.*.driver`,
       `diff.*`, `core.sshCommand`, `core.gitProxy`, `core.alternateRefsCommand`, `core.pager`, `core.editor`,
       `core.askPass`, `credential.*`, `uploadpack.*`, `include*`, `alias.*`.
     - Worktree создаются строго через `git worktree add --no-checkout` с последующим plumbing-чекаутом без фильтров
       (`hash-object --no-filters`, `update-index`, `write-tree`, `commit-tree` через `stdin`, `merge-tree
       --write-tree`).
     - Проверяется, что `<worktree>/.kalita` не является симлинком перед наложением RO-заглушки; `gitdir`/`commondir`
       валидируются через `O_NOFOLLOW` относительно проверенного `.git`; подмодули `.git` монтируются RO.
     - В `submit` отклоняются изменения `.git`, `.kalita/`, `..`, `.gitmodules`, правил фильтров/мержа в
       `.gitattributes`, gitlink (`160000`) и симлинков (`120000`), указывающих вне корня проекта.
     - При `retire` (чистом или с `--discard`) / `Failed` worktree пира удаляется (лимит `max_isolated_worktrees`).
   - **Чистый вывод в ветку (без авто-патча живого `project/`):**
     - Все отправленные коммиты пиров собираются на ветке `kalita/team-<run>` — хост никогда не переписывает живую
       папку `project/` за спиной оператора. Если в `worktrees/A1` остались незакоммиченные правки при уходе `A1` в
       `Idle`, хост будит `A1`, а не теряет их молча.
     - По завершении запуска оставшиеся worktree удаляются, а оператор получает готовую ветку `kalita/team-<run>` и
       сводку диффа для просмотра и слияния (`git diff` / `git merge`). Последующие follow-up ходы человека в
       `isolated` продолжаются на ветке `kalita/team-<run>` либо открывают новую сессию в `project/`.

## 6. Экономика токенов и KV-кэш (Доктрина #7)

1. **Одинаковый префикс команды:** `Session.system` и `Session.tool` **идентичны байт-в-байт** у всех пиров; ID пира и
   `handoff` дописываются в хвост как `User { human: false }` -> попадание в prefix cache на `--fork`.
2. **Обновление знаний через доску:** правка/удаление заметок на доске обновляет контекст всех читателей через
   append-only `search` без инвалидации KV-кэша.
3. **`wait` + `plan(cold = true)`:** если пир спал дольше `cache_ttl_s`, перед `wake` (строго пока пир в `Phase::Idle`
   и **до** доставки сообщения пробуждения) хост запускает [`kalita_core::plan`](../crates/kalita-core/src/plan.rs) с
   `cold = true`, **уважая `Endpoint.price` и `Endpoint.unload` (`Off` / `Count` / `On`)** — при `Count` лишь эмитит
   `Event::Unload { applied: false }`, не вызывая нежелательный `drop_block` на Claude.

## 7. Безопасность и модель угроз (Доктрина #6, #8, #12, #13, #17)

- **Граница доверия конфигов (`~/.config/kalita/` vs `.kalita/config.toml`):** все лимиты и политики команды
  (`max_active_members` деф. `4`, `max_total_members` деф. `16`, `max_isolated_worktrees`, `team_budget_usd` — по
  умолчанию наследует `Limits.cost`, `team_max_turns`, `team_deadline_s`, разрешённые режимы workspace, правила
  `allow`/`ask`/`deny` для `recruit`/`submit`, квоты доски/DM) живут в личном конфиге. Проектный `.kalita/config.toml`
  может **только ужесточать** их (или ставить `max_total_members = 1`).
- **Доверие к чужому `.kalita/teams/` (Доктрина #13):** `$XDG_STATE_HOME/kalita/` распространяется на `.kalita/teams/`;
  чужие командные запуски из клонированных репозиториев никогда не открываются и не продолжаются без подтверждения.
- **Шлюз `manual` / `allow`/`ask`/`deny` внутри обработчика брокера (не только в `Executor`):** политика на `recruit` и
  `submit` проверяется **в самом хост-брокере по аутентифицированному сокету пира** — её невозможно обойти через
  `sh -c`, скрипт сборки (`build.rs`, `Makefile`, `pytest`) или прямую запись в сокет. На время ожидания подтверждения
  в TUI таймер `bash` приостанавливается (с отдельным лимитом ожидания); без TTY срабатывает fail-closed `Denied`.
- **Полная монотонность привилегий при `recruit`:** пир наследует и не может ослабить профиль песочницы, режим
  `ro`/`rw`, сетевую политику (`--unshare-net` / allowlist прокси `v0.9.0`), режим `manual` и правила одобрения.
- **`--no-sandbox`:** брокер жёстко отклоняет `kalita-team recruit` (fail closed).
- **Квоты DoS, маскирование секретов и санитайзер:** лимиты на размер всех RPC-нагрузок (`<= 4 KB` заметка / `handoff`
  / `send` / `retire`, `<= 1 KB` `wait`, `<= 200 B` `submit --title`), явные **квоты частоты и количества записей на
  доску и `send` на вызов и на пира**, ограниченный размер очереди `inbox` пира (по числу сообщений и байтам с
  фактологическим backpressure-отказом), общие лимиты доски (`max_board_notes`, `max_board_bytes`) и объёма `work/out/`
  команды. Маскирование секретов применяется перед записью в `team.jsonl` (доска, `PeerMessage`, `handoff`, `retire`) и
  `submit --title`. Санитайзер ANSI/OSC/C0 очищает все строки брокера (доска, `--scope`, `handoff`, `wait`/`retire`,
  DM, `submit --title`, имена конфликтных файлов git) перед выводом в TUI/CLI.

## 8. Интерфейс (`kalita-tui` и headless CLI)

- **TUI (`kalita-tui` поверх внешнего `UiEvent` без зависимости от `kalita-team`):**
  - Пока `N = 1`, интерфейс идентичен `v1.0.0` (никаких панелей и дашбордов).
  - При `N > 1` в строке статуса появляется компактный блок команды (`team 3/4 · total 5/16 · $1.18/$5.00`) с
    приоритетным сокращением на узких окнах (никогда не скрывая `--no-sandbox` и `auto`/`manual`).
  - В основном потоке выводятся короткие маркеры ключевых событий команды (`[team] A1 recruited A2 (fork, shared)`,
    `[team] A2 retired`).
  - Компактная палитра переключения пиров (показывает состояния `Active`/`Idle`/`Waiting`/`Paused`/`Retired`/`Failed`,
    сохраняет позицию скролла и черновик ввода для каждого пира, троттлит фоновый рендер неактивных пиров) и
    просмотрщик доски (`board` с переключением в историю правок, через ANSI/OSC/C0-санитайзер).
  - Ненавязчивая очередь `manual`-подтверждений от всех пиров (команды и брокерные `recruit`/`submit`) с указанием
    `peer_id` и полной ANSI-очищенной команды, не перехватывающая фокус при непустом поле ввода.
- **Headless CLI (неинтерактивный режим):**
  - События и прогресс команды при `N > 1` идут в `stderr` с детерминированным префиксом `[peer:<id>]`, а в `stdout`
    выводится только итоговый ответ последнего завершающего пира (для чистого пайпинга и тестирования).
  - Коды возврата: `0` при штатном завершении (`Idle { Done }` / `Retired`), ненулевой код при исчерпании
    бюджета/дедлайна, отказе `Denied` или терминальном `Failed` всех пиров.
  - Любой `manual`/`ask` запрос (команда, `recruit`, `submit`) без TTY отклоняется fail closed (`Denied`).

## 9. Верификация и тесты (`v2.0.0`)

1. **`kalita-team` (100% покрытие строк в `justfile`, детерминированные property-тесты без I/O/часов):**
   - Инварианты `TeamState`: дубликаты `peer_id`, `RecruitReady` без `RecruitBegin`, `send` по `Retired`/`Failed`,
     повторный `retire`, FIFO-очередь `max_active_members`, транзиентная конкуренция резервов бюджета vs реальное
     исчерпание, `NaN`/отрицательные лимиты, `Endpoint.price == None` + `team_max_turns`, детерминированный тай-брейк
     дедлока и лимит 3 пробуждений без прогресса, `OperatorTurn`, переходы всех вариантов `kalita_core::Stop`.
   - Инварианты доски и DM: запрет правки/удаления удалённой заметки, пересекающиеся `claim`, атомарное автоснятие
     `claim` при `Retired`/`Failed`, матрица запретов `ro`-пира (только `note`, только свои), квоты `send`,
     backpressure переполненного `inbox` и дедупликация `PeerMessage` по `msg_id`.
2. **`kalita-core` (100% покрытие строк, property-тесты с падениями):**
   - `Record::Seed`: `accepted_edit == edited`, `next == next_ticket`, запрет пустого/повторного `Seed` и старой
     `session.version`, не копируется `tail`, чтение журналов `1..=VERSION` с отклонением новых записей в `v1`.
   - `Input::Ran { park: Park::None | IfQuiet | Always }`: проверка `inbox` до дренажа `calls`, дренаж `NotRun`,
     отсутствие лишнего `Effect::Ask`; `Esc` при наличии `human: false` в `inbox` (обязан остановиться).
3. **Интеграционные тесты хоста, безопасности и `kill -9` (с фиктивной моделью):**
   - Инъекция `kill -9`: повышение `1 -> 2` до/после `team.ref`, `IsolatedInit`, `RecruitBegin..RecruitReady`,
     `MergeBegin..MergeEnd`, обрыв последнего байта `team.jsonl`, дедупликация `PeerMessage`, восстановление в `Paused`
     и `kalita clean --teams` с `LOCK_NB`.
   - Негативные тесты безопасности: обход `recruit` через `sh -c` в `manual`/headless без TTY -> `Denied`, `ro` -> `rw`
     -> отказ, `--no-sandbox` -> отказ, `.kalita/config.toml` с завышенным лимитом -> отказ, враждебный `.git/config`
     и `extensions.worktreeConfig`/`config.worktree` -> отказ, симлинк-побег при `submit`, подмена путей `work/out/` в
     `Seed` JSON -> отказ (авторизация только по `Record::Begin`), чужой `.kalita/teams/` -> подтверждение,
     `0700`/`0600` права, длинный путь репозитория (> 120 байт) + fallback без `$XDG_RUNTIME_DIR`.
   - Сквозные тесты workspace: запрет смешивания `shared` и `isolated`, грязный worktree при `retire` (отказ без
     `--discard`) и при `Idle` `A1`, полный цикл `1 -> N -> 1` с чистой веткой `kalita/team-<run>` без правки
     `project/`.
4. **Автотесты TUI и headless (`PTY`/`vt100`):** поток от нескольких пиров с троттлингом фона, приоритетное сокращение
   узкого статус-бара (сохраняя `--no-sandbox`/`auto`/`manual`), ANSI/OSC/C0-инъекция через доску/DM/`submit`, очередь
   `manual` без перехвата фокуса, разделение `stderr`/`stdout` в headless CLI.
5. **Инструментарий репозитория (`v2.0.0`):** расширить `scripts/check_repo_rules.py` проверкой чистоты `kalita-team`,
   добавить `-p kalita-team` в `justfile` (`cover`), добавить `team` в `SCOPES` (`CONTRIBUTING.md`,
   `changelog/README.md`, `scripts/check_changelog.py`, `scripts/check_commit_msg.py`), оформить `breaking = true` в
   `changelog/` при повышении `VERSION`.
