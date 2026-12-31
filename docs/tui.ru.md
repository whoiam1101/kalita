# Спецификация терминального интерфейса (`kalita-tui` и Headless CLI)

[English](tui.md) | Русский

Спецификация интерфейса Kalita для этапов `v0.5.0` (headless CLI), `v0.7.0` (базовый TUI), `v0.8.0` (контроль
оператора и инспекция), `v0.9.0` (ежедневная эргономика, онбординг и навыки), `v0.10.0` (маскирование секретов),
`v1.0.0` (заморозка и верификация) и `v2.0.0` (мониторинг самоуправляемых команд `1 -> N -> 1`). Это живой ориентир
проектирования: в ходе реализации детали раскладки и хоткеев могут уточняться при сохранении инвариантов безопасности и
границ крейтов. Интерактивное визуальное превью: [tui-preview.html](tui-preview.html).

Согласовано с [DOCTRINE.ru.md](../DOCTRINE.ru.md), [ROADMAP.ru.md](../ROADMAP.ru.md),
[docs/architecture.html](architecture.html), [docs/memory.ru.md](memory.ru.md) и
[docs/team.ru.md](team.ru.md).

## 1. Философия: спокойный минимализм без аскетизма

Интерфейс Kalita строится вокруг двух правил: **никакого лишнего хрома** и **никакой слепоты оператора**.

- **Один безрамочный поток в Alternate Screen**: вся площадь терминала отдана диалогу и результатам работы, без
  постоянных боковых панелей, многооконных дашбордов и ASCII-рамок вокруг каждого сообщения.
- **Факты без комментариев (Доктрина #17)**: UI показывает состояние автомата, затраты, кэш, команды и диффы как есть.
  Каждое нечеловеческое сообщение (`human: false`: `[team]`, `[memory]`, заметки харнесса) визуально отличается от ввода
  человека.
- **Ноль лишнего для `N = 1` (Доктрина #18)**: пока работает один агент, на экране нет командных элементов. При росте
  до команды (`1 -> N`) интерфейс добавляет компактный слой наблюдения и снова схлопывается при завершении (`N -> 1`).
- **Поэтапная реализация без задела «на потом» (Доктрина #18)**: документ описывает целевой дизайн целиком, но каждый
  этап (`v0.5.0`, `v0.7.0`, `v0.8.0`, `v0.9.0`, `v2.0.0`) добавляет в код только те варианты `UiEvent`/`UiAction`,
  модули и экраны, которые нужны именно этому этапу.
- **Граница согласования с `ROADMAP.md`**: инспектор изменённых файлов (`ChangedFiles` / `DiffLoaded`, раздел 7.1)
  входит в `v0.8.0`; интерактивный граф-браузер `kalita-memory` в TUI не добавляется — для него уже существует CLI
  `kalita mem graph` ([docs/memory.ru.md](memory.ru.md)), а в TUI остаются только свёрнутые маркеры прикреплённых
  заметок `[memory]`.
- **Стабильность важнее эффектов**: предсказуемый рендер без мерцания, строгая защита от злонамеренного вывода в TTY,
  ограниченное потребление памяти при шторме `stdout`, гарантированное восстановление терминала при выходе, сигналах и
  панике.

## 2. Границы крейта и контракты (Доктрина #15–16)

`kalita-tui` зависит **только** от `kalita-core`. Крейт не импортирует `kalita-host`, `kalita-provider`,
`kalita-memory` и `kalita-team`, не вызывает `git`, не читает `project/.kalita/` и `~/.config/kalita/` и не держит
сетевых соединений. Всю связку выполняет бинарник `kalita`.

```text
kalita-core::Event ──┐
хост (tail, git,     ├──▶ [оркестратор kalita] ──▶ UiEvent ──▶ [kalita-tui] (UiState + рендер)
      broker, trust) │                                              │
team / memory DTO ───┘◀─────────────────────────── UiAction ◀───────┘
```

### 2.1. Конфигурация запуска (`TuiOptions`)

Поскольку `kalita-tui` не читает конфиги сам, оркестратор `kalita` передаёт при старте плоскую структуру `TuiOptions`,
собранную строго из личного конфига (`~/.config/kalita/`, секция `[tui]`; проектный `.kalita/config.toml` не может
менять настройки терминала, `osc52` или выбор `$EDITOR`):

| Ключ `[tui]` | Тип / по умолчанию | Назначение |
|---|---|---|
| `mouse_capture` | `bool` (`true`) | Захват колеса мыши (переключается на лету по `F2` / `/mouse`) |
| `osc52` | `bool` (`true`) | Разрешить write-only копирование в буфер через `OSC 52` |
| `subtle_tint` | `bool` (`false`) | Опциональная мягкая тонировка diff и поля ввода при `COLORTERM=truecolor|24bit` |
| `max_prose_width` | `u16` (`100`) | Мягкий предел ширины прозы на широких экранах (`width > 110`) |
| `notify` (`v0.9.0+`) | `"off" \| "bell" \| "osc9"` (`"off"`) | Опциональный сигнал терминала при завершении хода или ожидании `manual` |
| `notify_after_s` (`v0.9.0+`) | `u64` (`10`) | Минимальная длительность хода (сек) для сигнала завершения (`manual` сигналит сразу) |

Также учитываются стандартные переменные окружения `NO_COLOR` (отключает цвета ANSI, оставляя структурные атрибуты
`Bold`/`Dim`/`Underline`) и `TERM=dumb` (принудительный headless-режим без TUI).

### 2.2. Входной поток `UiEvent` (строго по этапам)

`kalita-tui` владеет enum `UiEvent` и плоскими display-DTO:

- **Этап `v0.7.0` (базовый цикл и минимальный `manual` из `v0.5.0`):**
  - `SessionLoaded { meta: SessionMetaDto, replay: Vec<Record> }` — явная граница инициализации или `--resume`:
    сбрасывает `UiState`, проигрывает сохранённые записи журнала без запуска живых анимаций и выставляет метаданные.
  - `Core(kalita_core::Event)` — `Saved(Vec<Record>)`, `Live(Ticket, Live)`, `Unload { plan, applied }`,
    `Problem(String)`.
  - `CommandOutput { ticket, chunk, truncated_bytes }` — инкрементальный поток вывода активной `bash`-команды.
  - `CommandFinished { ticket, exit_summary, elapsed_ms, total_lines }` — живые метаданные завершившейся команды (при
    повторе из `journal.jsonl` на `--resume` отсутствуют, и блок чисто деградирует до `Record::End { status }`).
  - `Meta(SessionMetaDto)` — модель, политика `auto`/`manual`, `branch: Option<String>` (`None` вне git-репозитория и
    до подтверждения доверия), лимиты `turns`/`cost`/`window`/`timeout_s`.
  - `TrustPrompt(TrustPromptDto)` — экран подтверждения чужого `.kalita/`: канонический путь репозитория, список
    найденных файлов и поддиректорий (`config.toml`, `sessions/`, `memory/`, `teams/`, включая неожиданные симлинки),
    сводка ограничений из `.kalita/config.toml` и выбор `trust once` / `trust repo` / `abort`.
  - `ApprovalRequested(ApprovalPromptDto)` — минимальный запрос `manual` (`approval_id`, `ticket`, очищенный с видимым
    экранированием текст команды, причина, признак обрезки); в `v0.7.0` доступны решения `AllowOnce | Deny`.
  - `ApprovalResolved { approval_id, outcome }` — мгновенное снятие карточки при ответе, таймауте, отмене или закрытии
    процесса.
  - `ResumedFromSuspend` — сигнал оркестратора после `SIGCONT` для полного восстановления режимов TTY, повторного
    взведения флага сброса и `terminal.clear()`.
- **Этап `v0.8.0` (контроль оператора и инспекция):**
  - Расширение `SessionMetaDto` полем `read_only: bool` (режим `ro` брокера) и расширение `ApprovalPromptDto` полем
    `allow_rule_preview: Option<RulePreviewDto>` (точный шаблон правила и путь `~/.config/kalita/`).
  - `ChangedFiles(ChangedFilesDto)` — сводка изменённых файлов (`status`, путь, `+ins/-del`), вычисляемая хостом строго
    после `End` (и в `v2.0.0` после `submit`/`sync`), только в git-репозитории.
  - `DiffLoaded { path, unified_diff, truncated }` — ленивая выдача unified diff по запросу.
  - `OutputFileLoaded { out_path, offset, content, total_bytes, truncated }` — постраничное ленивое чтение `work/out/`
    с эхом `offset`.
  - `TranscriptDiff(TranscriptDiffDto)` — ограниченный читаемый diff при `Record::Edit` с указанием источника правки
    (`Model | Plan | Operator`) и явной подсветкой затронутых ролей (`user` / `human: true`).
  - `SessionList(Vec<SessionSummaryDto>)` — список сессий для палитры переключения/возобновления.
  - `EditorFinished(EditorResultDto)` — завершение синхронного `$EDITOR` handoff (возврат черновика в composer либо
    результат `Input::Edit` по `transcript.json`).
- **Этап `v0.9.0` (ежедневная эргономика, онбординг и навыки):**
  - Расширение `SessionMetaDto` и `SessionSummaryDto` полем `title: Option<String>` (хранится в sidecar-файле `0600`
    `O_NOFOLLOW` внутри `sessions/<id>/`, сохраняя `journal.jsonl` на `VERSION = 1`).
  - `OnboardingPrompt(ConfigSetupDto)` — экран первичной настройки (срабатывает строго при `NotFound` для дефолтного
    личного конфига `$XDG_CONFIG_HOME/kalita/config.toml` / `~/.config/kalita/config.toml`, никогда для повреждённых
    или симлинковых конфигов) и просмотр/правка `/config`: пресеты провайдеров, произвольный `base_url`, настроенные
    эндпоинты, флаги наличия `key_env` в окружении (разрешён пустой `key_env` для локальных loopback-эндпоинтов; сырые
    секреты никогда не передаются) и ошибки валидации.
  - `OptionsUpdated(TuiOptions)` — живое обновление пользовательских настроек `[tui]` (`notify`, `notify_after_s`,
    `subtle_tint`, `max_prose_width`) после `SaveConfig`.
  - `PathCandidates(Vec<String>)` — собранные хостом относительные пути проекта для `@path` автокомплита (после
    подтверждения доверия к репо, привязанный к ФД `openat(O_DIRECTORY | O_NOFOLLOW)` с пропуском симлинков,
    регистронезависимым исключением `.git`/`.kalita`, учётом `.gitignore`/`info/exclude`, DoS-лимитами и однострочной
    санитайзинг-очисткой).
  - `LocalCommandOutput { id, chunk, truncated_bytes }` / `LocalCommandFinished { id, exit_summary, elapsed_ms }` —
    санитизированный ограниченный вывод локальной команды `! <cmd>` (вне `journal.jsonl`, `work/out/` и контекста
    провайдера; ноль ходов LLM).
  - `ModelList(Vec<ModelOptionDto>)` и `SkillList(Vec<SkillSummaryDto>)` — списки настроенных эндпоинтов/моделей
    того же формата (`/model`) и навыков `SKILL.md` пользователя/проекта в раздельных пространствах имён (`/skill`).
  - `ContextReport(ContextReportDto)` — хостовая детализация `UnloadTracker` и пошаговой разбивки, дополняющая итоги
    из `State` для `/cost` и `/context`.
- **Этап `v2.0.0` (команды `1 -> N -> 1`):**
  - Попирная маршрутизация: `PeerCore { peer_id, event: kalita_core::Event }` и добавление `peer_id: String` во все
    попирные события (`CommandOutput`, `CommandFinished`, `OutputFileLoaded`, `TranscriptDiff`, `ApprovalPromptDto`), а
    также `scope: DiffScope` (`TeamBranch | PeerWorktree(peer_id)`) в `DiffLoaded` и `RequestDiff`. При ленивом
    повышении `1 -> N` текущее состояние одиночного агента бесшовно переходит в `peer_id = "A1"`, сохраняя активный
    `Ticket` и буфер предпросмотра `A1`.
  - `SessionLoaded` расширяется попирными журналами `peer_replays: Vec<(String, Vec<Record>)>`, опциональным
    `team_snapshot: Option<TeamSnapshotDto>` и начальной лентой `team_feed: Vec<TeamFeedItemDto>` (чтобы `--resume` и
    `SwitchSession` после `kill -9` восстанавливали историю и `RunStatus::Unknown` всех пиров `A1..AN`).
  - `TeamSnapshot(TeamSnapshotDto)` — полный снимок состояния роя, 1:1 согласованный с
    [docs/team.ru.md](team.ru.md):
    - список пиров: `peer_id`, `TeamState` (`Pending | Active | Idle(Stop) | Waiting { rem_s: Option<u64>,
      timer_suspended: bool } | Paused | Retired | Failed(String)`), подсостояние ядра при `Active` (`Phase`:
      `Asking | Running(label) | Ready`), `tier (rw/ro)`, `workspace (shared/isolated)`, `dirty: bool`, `open_claims`,
      `cost_usd: Option<f64>`;
    - счётчики и лимиты: `active_members`, `max_active_members`, `total_members`, `max_total_members`, `fifo_queued`,
      `team_cost_usd: Option<f64>`, `team_budget_usd`, `team_turns_used`, `team_max_turns`,
      `team_deadline_rem_s: Option<u64>`, `run_paused: bool`, `team_branch: Option<String>` (`None` в режиме `shared`).
  - `TeamFeed(TeamFeedItemDto)` — хронологические маркеры (`recruit`, `send`, `board`, `submit`, `sync`, `retire`,
    `resumed`, `failed`, `deadlock_wake`, `paused`).
  - `BoardSnapshot(BoardSnapshotDto)` — активные `claim` (`scope`, `owner`, `owner_state: active|idle|paused`,
    `overlap: bool`) и `note` (`author`, `tier`, `rev`, опциональная история правок из WAL).
  - Расширение `ApprovalPromptDto` полями `peer_id` и типом запроса:
    - `Bash { command }`
    - `Recruit { mode: Fork | Fresh, workspace, tier, handoff }`
    - `Submit { snapshot_oid, title, diff_summary, truncated }`
    (все запросы в брокере привязаны к `(peer_id, ticket)` и `approval_id`).

### 2.3. Выходной поток `UiAction` (строго по этапам)

- **Этап `v0.7.0`:**
  - `SubmitText { text: String }` — отправка сообщения человека (`human: true`); при занятом агенте сразу фиксируется
    через `Input::User` в `kalita_core::State.inbox` (см. раздел 5.1).
  - `Interrupt` (`Esc`) — прерывание текущего шага/команды.
  - `Approve { approval_id, decision: AllowOnce | Deny }` — ответ по `manual`-запросу.
  - `TrustDecision(TrustOnce | TrustPersist | Abort)` — решение по чужому `.kalita/`.
  - `Suspend` — синхронный запрос приостановки (`Ctrl+Z`) после освобождения TTY.
  - `Quit` — штатный выход.
- **Этап `v0.8.0`:**
  - Расширение `Approve` вариантом `AllowRule` (только при `allow_rule_preview.is_some()` и явном подтверждении).
  - `RequestDiff { path }` / `RequestOutputFile { out_path, offset }` / `RequestSessions`.
  - `OpenEditor { target: Composer { draft } | Transcript }` — синхронный handoff во внешний `$EDITOR` (вариант
    `Transcript` допускается только при `Phase::Idle`; в `Asking`/`Running` UI отклоняет его с понятной подсказкой).
  - `EditContext(ContextEditAction)` — структурированный `Input::Edit` (откат хода, выгрузка вывода; только в
    `Phase::Idle`).
  - `UpdateLimits(LimitsPatchDto)` — изменение лимитов одиночной сессии (`turns: Option<u32>`, `cost: Option<f64>`,
    `timeout_s: Option<u32>`); хост проверяет конечные положительные значения (`is_finite() && > 0`) и не позволяет
    превысить верхние потолки личного конфига.
  - `SwitchSession(session_id)` — переключение сессии (требует подтверждения/остановки активного шага; конфликты
    `session.lock`/`team.lock`, недоверенный `.kalita/` и ошибки апгрейда `v1 -> v2` возвращаются через
    `Event::Problem`).
- **Этап `v0.9.0`:**
  - `RequestConfig` (`/config`, доступен во время хода) и `SaveConfig(ConfigPatchDto)` — валидирует и атомарно
    записывает дефолтный личный конфиг (`0700`/`0600` temp + `renameat` + `fsync`, проверяя родительский каталог и
    существующий файл через `O_NOFOLLOW`, игнорируя `.kalita/config.toml`, сохраняя только имена `key_env` либо `None`
    для локальных loopback-эндпоинтов, без сырых API-ключей). Отмена первичного `OnboardingPrompt` по `Esc`/`Ctrl+C`
    чисто завершает запуск, ничего не создавая и не меняя; внутри сессии `/config` закрывает оверлей.
  - `NewSession` (`/new`, `/clear`) и `ForkSession` (`/fork`, клонирование зафиксированного проверенного хостом
    `journal.jsonl` + `O_NOFOLLOW`/`S_ISREG` файлов `work/out/` в новые `0600`-файлы +
    `Record::Open { parent: Some(..) }`) — только в `Phase::Idle`; `RenameSession { title }` (`/rename`, однострочный
    санитизированный sidecar-файл метаданных, доступен во время хода).
  - `RequestModels`, `SwitchModel { endpoint, model }` (`/model`, смена модели в рамках того же формата API через
    `Record::Open` + подмену `Endpoint`, только в `Phase::Idle`; кросс-форматная конвертация `portable()` переносится
    на `Record::Seed` в `v2.0.0`), `SetMode(UiMode)` (плоский DTO внутри `kalita-tui` для `/mode`, доступен во время
    хода в пределах ограничений `.kalita/config.toml`, никогда не автоодобряет уже ожидающие карточки
    `ApprovalRequested`) и `RequestContextReport` (`/cost`, `/context`, доступен во время хода).
  - `RequestPathCandidates { query }` (`@path`, только после доверия к репо), `RunLocalCommand { command }` (`! <cmd>`,
    только в `Phase::Idle`, не более одной активной локальной команды, без `manual`-запроса т.к. запущена оператором, с
    инвариантами `BashRunner` и очисткой `key_env`, без `active_pgids`/инъекции сокетов брокера агента и без записи в
    `work/out/`), `CancelLocalCommand { id }` (`Esc` отменяет активную локальную команду) и `RequestSkills` /
    `InvokeSkill { namespace, name, args }` (`/skill`, прикладывает `SKILL.md` как недоверенную заметку `human: false`
    через `Input::UserWithNote` — запускается сразу в `Idle` или встаёт в `State.inbox` при занятости, никогда не
    автозапускает вспомогательные скрипты на хосте).
- **Этап `v2.0.0`:**
  - Попирная маршрутизация: `SubmitText { target_peer: Option<String>, text }` (исключает `Pending`, `Retired`,
    `Failed`), `scope: DiffScope` в `RequestDiff`, `peer_id` в `RequestOutputFile`, `OpenEditor`, `EditContext`.
  - `RequestBoard { include_history: bool }`.
  - `ResumePeer(peer_id)` — явное возобновление `Paused` или восстановимого `Idle { Limit | Truncated | Refused }`
    пира.
  - `ResumeRun` — явное снятие `RunPaused` (`RunResumed` в `team.jsonl`, возобновление приостановленных таймеров
    `Waiting` после `Esc`/аварии).
  - Расширение `LimitsPatchDto` командными лимитами (`team_budget_usd`, `team_max_turns`, `team_deadline_s`) в рамках
    политики личного конфига.

## 3. Выбор стека, зависимостей и раскладка модулей

Выбор подчинён [deny.toml](../deny.toml) (`all-features = true`, лицензии `Apache-2.0`/`MIT`/`Unicode-3.0`/`Zlib`,
`multiple-versions = "deny"`), `forbid(unsafe_code)` и минимальному графу сборки. Перед принятием любого нового
крейта обязателен прогон `cargo deny check` и `default-features = false`:

| Задача | Выбор | Почему именно это (и от чего отказались) |
|---|---|---|
| Движок рендера | `ratatui` (`default-features = false`, фича `crossterm`) | Двойная буферизация с diff-выводом, `TestBackend`, безрамочный рендер. Используем реэкспорт `ratatui::crossterm` ради единой версии `crossterm`. Отказались от `cursive` и `iocraft`. |
| Терминальный I/O | `crossterm` (через `ratatui::crossterm`) | Raw mode, Alternate Screen, `BracketedPaste`, Kitty keyboard flags, `Resize` на Linux/macOS. |
| Сигналы и POSIX PTY | `rustix` (`default-features = false`, фичи `process`, `termios`, `event`, `pipe`; в `dev-dependencies` — `pty`) + `signal-hook` | Безопасные (без `unsafe` в workspace) `SIGTSTP`/`SIGCONT`/`SIGTERM`/`SIGHUP`, `poll` для `tty_reader` и Linux/macOS PTY-тесты. Отказались от `portable-pty`, так как он тянет `serial2` (`BSD-2-Clause`, запрещён `deny.toml`) и Windows-транзитивы (`winapi`/`bitflags` 1.x). |
| Ширина и графемы | `unicode-width` (`^0.2`), `unicode-segmentation` | Точный перенос строк и движение курсора по графемным кластерам (кириллица, CJK, эмодзи ZWJ). |
| Многострочный ввод | Свой модуль `composer` | Отказались от `tui-textarea` из-за рассинхронов версий с `ratatui` (`multiple-versions = "deny"`) и полного контроля над ЙЦУКЕН, paste-чипами и графемами. |
| Markdown и diff | `pulldown-cmark` (`default-features = false`) + свой unified diff | Минимальный чистый safe Rust парсер без `html`-фичи. Отказались от `syntect` и `tree-sitter` (тяжёлая сборка и лишние зависимости). |
| Виртуальный терминал | `vt100` (`>= 0.16`, только `dev-dependencies`, `unicode-width ^0.2`) | Детерминированная проверка реального буфера экрана PTY в тестах; сверяется через `cargo deny check`. |

### Архитектура цикла и 0 FPS в `Idle`

Внутри `kalita-tui` нет `tokio` и async-рантайма. Чтобы гарантировать **истинные 0 FPS и 0% CPU в `Idle`** без
задержки входящих `UiEvent` (и без гонки на `stdin` во время `$EDITOR`/`Ctrl+Z`), цикл разделён на два потока:

1. **Выделенный паркуемый поток чтения TTY** (`tty_reader`): ждёт готовности через `rustix::event::poll` на
   `[tty_fd, wake_pipe_rd]` (0% CPU в ожидании) и только при готовности `tty_fd` вычитывает неблокирующие события
   `crossterm`, пересылая их в единый канал `LoopMsg::Input(...)` вместе с `LoopMsg::Ui(UiEvent)` и
   `LoopMsg::Signal(...)`. Запись байта в `wake_pipe_wr` мгновенно выводит поток из `poll` (включая внешние сигналы
   `SIGTSTP`), позволяя безопасно припарковаться и подтвердить освобождение `stdin` до запуска `$EDITOR` или `SIGTSTP`.
2. **Главный поток UI**:
   - в спокойном `Idle` (нет спиннеров, таймеров и отложенных кадров) **блокирующе ждёт** `rx.recv()` -> 0 FPS;
   - при активном стриминге / спиннере / коалесинге кадров использует `rx.recv_timeout(frame_budget)` на 30–60 FPS;
   - при `Waiting` с обратным отсчётом — `rx.recv_timeout(1s)`.

### Размещение общего санитайзера и модули (`<= 500` строк на файл)

- **Общий чистый санитайзер (`v0.5.0+`):** headless CLI (`v0.5.0`), `kalita mem graph` (`v0.6.0`) и `kalita-tui`
  (`v0.7.0`) нуждаются в одном и том же чистом ECMA-48/BiDi-санитайзере, а внешние крейты не могут зависеть друг от
  друга (Доктрина #16). Чистый модуль `kalita_core::sanitize` (без I/O, без новых зависимостей, 100% покрытие строк)
  добавляется в `v0.5.0` и переиспользуется всеми тремя крейтами; `kalita-tui` строит поверх него только SGR->`Style`
  адаптер для `ratatui`.
- **Поэтапная структура `crates/kalita-tui/src/`** (подмодули разбиваются на директории до приближения к лимиту 500
  строк вместе с тестами по [CONTRIBUTING.md](../CONTRIBUTING.md)):
  - `v0.7.0`: `lib.rs`, `events.rs`, `terminal.rs`, `sgr.rs`, `composer.rs`, `markdown.rs`, `state/` (`mod.rs`,
    `stream.rs`, `approval.rs`), `render/` (`mod.rs`, `stream.rs`, `status.rs`, `composer.rs`).
  - `v0.8.0`: добавляются `overlay/` (`mod.rs`, `palette.rs`, `diff.rs`, `inspector.rs`).
  - `v0.9.0`: `overlay/` дополняется `onboarding.rs`, `completion.rs` и `help.rs` (плюс `notify.rs`).
  - `v2.0.0`: добавляются `team/` (`mod.rs`, `state.rs`, `strip.rs`, `overlay.rs`).

## 4. Визуальный язык, читаемость и мелочи

### 4.1. Семантическая палитра ANSI-16

По умолчанию используется только стандартная палитра ANSI-16 с прозрачным фоном (`Color::Reset`), чтобы интерфейс
читался на любой светлой и тёмной теме (включая Solarized Light и macOS Terminal.app, где `Color::DarkGray` часто
сливается с фоном — поэтому для вторичного текста используется **`Color::Reset` + `Modifier::DIM`**, а не
`DarkGray`):

| Семантика | Цвет / атрибут ANSI-16 | Где применяется |
|---|---|---|
| Основной текст | `Reset` | Ответы модели, содержимое diff/кода |
| Ввод человека | `Cyan` + `Bold` (маркер `❯` / `▎`) | Сообщения `human: true`, активный фокус |
| Служебные сообщения (`human: false`) | `Reset` + `Dim` + тег `[team]`/`[memory]`/`[harness]` | Никогда не путаются с текстом человека |
| Успех и кэш | `Green` | `RunStatus::Ok`, `+` строки diff, хороший KV-кэш, активный пир |
| Внимание и ожидание | `Yellow` | `MANUAL`, `Waiting`, `Paused`, `[stale]`, `State.missed`, `Event::Problem` |
| Ошибка и опасность | `Red` | `Error`/`Denied`, `-` строки diff, `Failed`, `Stop::Crash`/`Fault`/`Overflow` |
| Координация и память | `Magenta` | `Unload`, `Record::Edit`, `Record::Revert`, `claim` на доске, `1 -> N` |
| Вторичные метаданные | `Reset` + `Dim` | Таймстемпы, токены, свёрнутые команды, тонкие линейки `─` |

*Опция:* при `COLORTERM=truecolor|24bit` и `tui.subtle_tint = true` допускается мягкая тонировка фона diff и composer;
вся читаемость обязана работать в чистом ANSI-16 и при `NO_COLOR`.

Все служебные иконки выбираются **строго однозначной ширины 1** (избегаем неоднозначных 1-vs-2 глифов вроде `⚡` или
`⏸`), чтобы правый край однострочных панелей никогда не «плыл» между терминалами.

### 4.2. Отображение событий `kalita-core` и блоков потока

Каждое событие и вариант `kalita-core` имеет явное отображение:

- **Стриминг ответа и ретраи (`Live`):**
  - `Live(ticket, Live::Text(s))` — дописывается в текущий потоковый блок ответа только если `ticket` совпадает с
    активным `Phase::Asking(ticket)` (устаревшие тикеты отбрасываются).
  - `Live(ticket, Live::Reset)` — полностью очищает накопленный незафиксированный текст для данного тикета (при ретрае
    провайдера ответ никогда не дублируется) и показывает краткий приглушённый маркер `↻ retry`.
- **Блоки `bash` (`Record::Begin` / `CommandOutput` / `Record::End`):**
  - *Выполняется (`Phase::Running`)*: braille-спиннер + `label` (или первая строка команды) + прошедшее время + до
    `min(6, viewport_rows / 3)` последних строк вывода с левой полосой `│`.
  - *Завершён (`Record::End { status }` + опциональный `CommandFinished`)*:
    - `RunStatus::Ok`: сворачивается в 1 строку: `✓ cargo test -p kalita-core · 1.8s · 64L` (при `--resume` из журнала
      без `CommandFinished`: `✓ cargo test -p kalita-core`).
    - `RunStatus::Error` / `Denied`: остаётся раскрытым (до `min(12, viewport_rows / 2)` последних строк) с красным
      маркером `✗` и статусом (`error` / `timeout` / `output limit` / `denied`).
    - `RunStatus::Interrupted`: свёрнутая строка с жёлтым `⊘ interrupted`.
    - `RunStatus::NotRun`: приглушённая строка `· not run` (пропущенные вызовы после прерывания/остановки).
    - `RunStatus::Unknown` (после `kill -9`, Доктрина #10): жёлто-красный маркер `? unknown (crash — not rerun)`.
  - Встроенные подсказки клавиш (`[Ctrl+X: обзор]`) не повторяются на каждой строке; показывается только компактная
    подсказка на выбранном или последнем блоке.
- **Правки памяти, кэш и проблемы:**
  - `Event::Unload { plan, applied }`: `↳ unload: -14.2k tok (~$0.03)` + `(applied)` или `(dry-run)`.
  - `Record::Edit` (`v0.8.0` `TranscriptDiff`): `↳ transcript [model|plan|operator]: -2 / +1 items` (при правке
    `user`-сообщений — жёлтое предупреждение `[! role: user]`).
  - `Record::Revert`: жёлтый маркер `↺ transcript edit reverted by provider`.
  - `Event::Problem(msg)`: видимый санитизированный жёлтый блок `! <msg>` (включая предупреждение о `State.missed`).
  - `Record::User { human: false }` от `kalita-memory`: свёрнутая строка `[memory] 3 nodes attached (1 stale)`.
  - `Record::Stop { why, detail }`: для `Done` и `v2.0.0` `Parked` лишний шум не выводится; для `Truncated`,
    `Refused`, `Interrupted`, `Limit`, `Overflow`, `Fault`, `Crash` выводится чёткая строка статуса с `detail`.
- **Ширина прозы:** при ширине терминала `> 110` колонок проза мягко переносится по `tui.max_prose_width` (~100), а
  код, таблицы, вывод `bash` и diff используют полную ширину.
- **DEC 2026:** каждый кадр (`CSI ? 2026 h` + diff `ratatui` + `CSI ? 2026 l`) отправляется одним буферизованным
  `write_all` + `flush`.

### 4.3. Макет основного экрана (`N = 1`, ширина >= 80)

```text
❯ Исправь таймаут teardown в runner и прогони тесты

  Проверю обработку SIGTERM -> SIGKILL в crates/kalita-host/src/runner.rs.

  ✓ rg -n "SIGTERM" crates/kalita-host · 0.1s · 14L
  ✓ cargo test -p kalita-host · 2.4s · 48L
  ↳ [memory] 2 nodes attached (0 stale)
  ↳ unload: -8.4k tok (~$0.02, applied)

  Поправил ожидание группы процессов перед SIGKILL и добавил регрессионный тест
  на зависшего потомка с открытым pipe. Все 48 тестов прошли.
───────────────────────────────────────────────────────────────────────────────
AUTO · Idle · $0.19/$5.00 · 4/40t · ctx 34k/200k (17%) · c:94% · Δ 2 (+38 -11) · claude · main
❯ _
```

*(Сегмент `Δ 2 (+38 -11)` появляется с `v0.8.0` и скрывается вне git-репозитория; при неизвестной цене эндпоинта
`Usage.cost == None` вместо `$0.19/$5.00` выводится `$—` — никогда `$0.00`.)*

### 4.4. Приоритетное усечение строки статуса и деградация малых окон

Статус-бар всегда занимает ровно 1 строку. Сегменты расположены строго в порядке убывания приоритета `P0 -> P4` слева
направо и отбрасываются справа налево — **`AUTO`/`MANUAL` и текущая фаза никогда не скрываются**:

| Приоритет | Содержимое (`N = 1`) | Содержимое (`N > 1`, `v2.0.0`) |
|---|---|---|
| **P0** (всегда) | `AUTO`/`MANUAL` (`[!N]`) · `Phase` (`Idle`/`Ask`/`Run 12s`) | `AUTO`/`MANUAL` (`[!N]`) · `A2` · `Phase` |
| **P1** | `$0.19/$5 · 4/40t` (или `$— · 4/40t`) + `[miss!]` при `State.missed > 0` | `team 3/4 · total 5/16 · $1.18/$5` (или `$—`) |
| **P2** | `ctx 17% · c:94%` | `ctx 17% · c:94%` |
| **P3** (`v0.8.0+`) | `Δ 2 (+38 -11)` (только в git-репо) | `Δ 4 (+128 -31)` (только в git-репо) |
| **P4** (первый на вылет) | `claude · main` (`branch` опционален) | `claude · kalita/team-...` (опционален) |

Пример на 58 колонках (`N = 1` и `N > 1`):

```text
MANUAL [!1] · Run 12s · $0.19/$5 · 4/40t · ctx 17% · c:94%
AUTO · A2 Run 8s · team 3/4 · total 5/16 · $1.18/$5.00
```

**Деградация малых окон (`height < 20` или `width < 40`):**

- При `height < 20`: опускаются декоративные разделительные строки `─`, высота composer зажимается в
  `1..=max(1, min(8, height * 30 / 100))`, живой/ошибочный предпросмотр `bash` режется до оставшихся строк потока,
  оверлей diff (`Alt+D` / `F3`) переключается из split-режима в однопанельный (`Tab`: список <-> diff).
- Ниже минимально пригодного окна (`width < 24` или `height < 6`): не паникует и не ломает кадр — показывает одну
  информативную строку статуса (`AUTO · Run · window too small`) с сохранённым `Esc` и `Ctrl+C`.

## 5. Удобства, ввод, режимы фокуса и хоткеи

### 5.1. Многострочный composer и очередь сообщений

- **Отправка и перенос:** `Enter` отправляет сообщение; `Shift+Enter` (если активен Kitty keyboard protocol) и
  переносимые `Alt+Enter` / `Ctrl+J` вставляют перенос строки во всех терминалах (включая `tmux`/SSH).
- **Очередь сообщений (`[queued: N]`):** ввод во время `Asking`/`Running` отправляется через `UiAction::SubmitText` и
  сразу коммитится хостом как `Input::User { human: true }` в `kalita_core::State.inbox` (сохраняя долговечность при
  `kill -9` и защиту `has_human_inbox` при `Esc` из [docs/team.ru.md](team.ru.md)). В строке над composer виден
  счётчик `[queued: 1]` и превью последнего сообщения в `inbox`.
- **Bracketed Paste (`CSI ? 2004 h`):** вставка никогда не срабатывает как `Enter`, жёстко ограничена по размеру
  (`<= 1 МБ` на вставку), проходит санитайзер (удаление ESC/C0/C1/BiDi, нормализация `\r\n`/`\r` -> `\n`) и **полностью
  игнорируется** на экранах `Approval` и `TrustPrompt` (защита от pastejacking `\x1b[201~`). Внутри
  `OnboardingPrompt`/`/config` вставка проходит однострочный санитайзер в активное поле и никогда не подтверждает форму
  автоматически. Вставленный текст и свёрнутые чипы `[pasted N lines]` **никогда** не запускают `/`-команды, `@path`
  или `! <cmd>`. Вставка `> 12` строк или `> 1 КБ` сворачивается в чип `[pasted 64 lines]`, который можно раскрыть
  (`Enter` на выбранном чипе, `Alt+E` или через `$EDITOR` по `Ctrl+G`), просмотреть или удалить одним `Backspace`.
- **Slash-команды, `@path` и `! <cmd>` (`v0.8.0` / `v0.9.0`):**
  - `/` в колонке 0 первой строки открывает единый автокомплит/палитру команд с поддержкой аргументов (`/config`,
    `/new`, `/clear`, `/resume`, `/rename <title>`, `/fork`, `/model`, `/mode`, `/cost`, `/context`, `/rewind`,
    `/unload`, `/skill <ns>:<name> [args]`, `/diff`, `/mouse`, `/copy`, `/help`, `/quit`); неизвестная команда `/...`
    показывает фактическую подсказку без отправки модели, а ведущий пробел или `//` отправляет буквальный `/`.
  - `@path` срабатывает строго в начале ввода или после пробела (`(^|\s)@`, никогда внутри слова вроде `foo@bar.com`)
    после подтверждения доверия к репо; `Tab` или `Enter` вставляет только нормализованный относительный путь (пока
    открыт список, `Tab` выбирает `@path` вместо цикла пиров `v2.0.0`, а `Esc` закрывает список без прерывания хода).
  - `! <cmd>` (или `!<cmd>`) срабатывает строго в колонке 0 первой строки в `Phase::Idle` (пустой `!` игнорируется;
    ведущий пробел отправляет буквальный `!`); одновременно выполняется не более одной локальной команды с индикатором
    `P0` `Local` и отменой через `Esc` (`CancelLocalCommand { id }`).
- **Редактирование и история:** стандартные readline-комбинации в composer работают без конфликтов (`Ctrl+A`/`Ctrl+E`,
  `Ctrl+U`/`Ctrl+K`, `Ctrl+W`, `Home`/`End`, `Alt+←/→`), строго по графемным кластерам. Стрелки `↑`/`↓` на
  первой/последней строке листают историю промптов, формируемую из памяти текущей сессии и `journal.jsonl` (отдельный
  нешифрованный файл истории на диске не создаётся).
- **Кириллическая раскладка (ЙЦУКЕН -> QWERTY):** нормализация физических клавиш применяется ко всем `Ctrl+`/`Alt+`
  аккордам **и** ко всем однобуквенным командам навигации/подтверждения в модальных экранах (Stream Browse, `Approval`,
  `Roster`/`Feed`/`Board`, `Diff`, `OnboardingPrompt`/`/config`, `/model`, `/skill`, `/help`), не затрагивая ввод
  текста в текстовых полях. `OnboardingPrompt`/`/config` и `/cost`/`/context` поддерживают прокрутку на узких/низких
  окнах (`40..=60` кол., `height < 20`) и бесцветные маркеры для `NO_COLOR` (`[ok]`/`[missing]` + `Bold`/`Underline`).
  `Ctrl+P` (`Ctrl+З`) работает независимо от раскладки.

### 5.2. Синхронный `$EDITOR` handoff (безопасность и TTY)

По `Ctrl+G` (черновик composer) или `/edit transcript` (только в `Phase::Idle`, `v0.8.0`):

1. `kalita-tui` паркует поток `tty_reader`, выполняет полный сброс режимов терминала (раздел 8.2) и передаёт
   управление оркестратору (`UiAction::OpenEditor`).
2. Оркестратор разрешает `$EDITOR`/`$VISUAL` строго из окружения хоста или личного конфига `~/.config/kalita/`
   (никогда из `.kalita/config.toml`), очищает `key_env` (Доктрина #13), создаёт временный файл в приватном каталоге
   `0700` с `O_CREAT | O_EXCL | O_NOFOLLOW` и правами `0600` и запускает редактор **напрямую через `argv`** (без
   `sh -c` интерполяции пути).
3. После выхода редактора хост читает файл через `openat(O_NOFOLLOW)` + `fstat(S_ISREG)` с лимитом размера, удаляет
   временный файл, валидирует JSON (для `transcript.json`) и шлёт `UiEvent::EditorFinished`.
4. `kalita-tui` восстанавливает активные режимы TTY, повторно взводит `AtomicBool` процедуры сброса, заново
   запрашивает размер окна, вызывает `terminal.clear()` и возобновляет `tty_reader`.

### 5.3. Безопасная очередь подтверждений `manual` (без перехвата фокуса)

Безопасность оператора в `manual`/`ask` режиме (Доктрина #13, `v0.7.0` база, `v0.8.0` правила, `v2.0.0` рой):

- **Никакого автоматического взведения `y`/`a`:** при поступлении `ApprovalRequested` фокус клавиатуры **никогда не
  перехватывается автоматически** (даже если composer пуст — это исключает гонку, когда пользователь начинает печатать
  слово на `y`/`a` в момент прихода запроса). Над строкой статуса появляется жёлтый баннер (усекаемый на узких
  экранах):
  `[APPROVAL 1/2] A2(rw): bash "rm -rf build/" · Ctrl+R открыть`
- **Защита от подмены карточки в очереди:** если при открытой карточке `ApprovalResolved` снимает текущий запрос
  (таймаут/отмена/выход процесса) и очередь сдвигается на следующий запрос (а также при переключении карточек по
  `←`/`→`), любое активное подсостояние подтверждения `AllowRule` (`Enter`) **немедленно отменяется**, а горячие
  клавиши `y`/`a`/`n` сбрасываются в безопасное состояние на защитное окно (400 мс + перерисовка заголовка новой
  карточки), исключая случайное подтверждение чужого `(peer_id, ticket)`.
- **Просмотр и решения (после явного `Ctrl+R`):**
  - Показывается полная команда / payload `recruit` / `submit` diff с **видимым экранированием** всех управляющих,
    BiDi и невидимых символов (раздел 8.1), вертикальной прокруткой для длинных команд и явным индикатором обрезки.
  - `y` (`н`) -> `AllowOnce`;
  - `a` (`ф`, `v0.8.0+`) -> `AllowRule` (доступно только когда `allow_rule_preview` не `None`: карточка сначала
    показывает точный шаблон правила и путь `~/.config/kalita/` и требует повторного явного подтверждения `Enter`);
  - `n` (`т`) -> `Deny` (`Exit::Denied` для `bash`, отказ RPC для `recruit`/`submit`);
  - `Esc` -> **сворачивает карточку обратно в баннер** без отказа, позволяя спокойно посмотреть поток или diff;
  - `←`/`→` -> переключение между запросами очереди.
- **Строгие ограничения `AllowRule`:** правило пишется **исключительно** в личный конфиг `~/.config/kalita/` (`0600`,
  никогда в `.kalita/config.toml`), не может ослаблять `deny`-правила или режим `ro`, и **запрещено**
  (`allow_rule_preview = None`) для `recruit`/`submit` и любой команды с шелл-метасимволами, цепочками, подстановками,
  перенаправлениями, переносами строк, переопределением env или обёртками (`;`, `&&`, `||`, `|`, `$(`, `` ` ``, `>`,
  `<`, `\n`, `VAR=... cmd`, `sh -c`, `eval`).

### 5.4. Скролл, Stream Browse Mode, мышь и копирование (`OSC 52`)

- **Два явных режима фокуса:**
  1. **Composer (по умолчанию):** ввод текста, readline-редактирование, `PgUp`/`PgDn` прокручивают поток без выхода из
     ввода.
  2. **Stream Browse Mode (`Ctrl+X` / выход по `Esc` или `i`):** выделение конкретного блока потока (команда, ответ,
     `[memory]`, `transcript` diff) с навигацией `j`/`k`, `u`/`d`, `g`/`G`, раскрытием/свёртыванием `e`, открытием
     `work/out/` или diff `o`, копированием блока `y`.
- **Умный авто-скролл:** прилипание к низу отключается при любом скролле вверх (появляется плашка `↓ new output`) и
  возвращается при достижении низа.
- **Мышь и `OSC 52`:**
  - По умолчанию `mouse_capture = true` (скролл колесом, клик по блокам и пирам); нативное выделение мышью работает
    через `Shift+drag` (Linux/`tmux`) или `Option+drag`/`Fn+drag` (macOS). Переключение на лету — **`F2`** (или
    `/mouse` в палитре).
  - Копирование через `OSC 52` (`Ctrl+Y` / `y` в Stream Browse / `/copy`) строго **write-only** (никогда не шлёт
    запрос чтения `OSC 52;c;?`), принимает только санитизированный и (с `v0.10.0`) очищенный от секретов текст,
    ограничено размером `<= 64 КБ` (с обёрткой DCS passthrough при обнаружении `tmux` и предупреждением в статус-баре,
    если лимит превышен или в macOS Terminal.app без поддержки `OSC 52`) и отключается личной настройкой
    `tui.osc52 = false`.
  - **Сигналы завершения и ожидания `manual` (`v0.9.0+`, `tui.notify` = `"off" | "bell" | "osc9"`):** по умолчанию
    `"off"`. В режиме `"osc9"` отправляет **только фиксированную статичную ASCII-нагрузку** (например, `Kalita: ready`
    / `Kalita: approval required` — без интерполяции недоверенных имён репо, веток, заголовков, команд или текста
    модели и без последовательностей прогресса `OSC 9;4;...`), завершённую BEL и обёрнутую в DCS passthrough под `tmux`
    (`\x1bPtmux;\x1b\x1b]9;...\x07\x1b\\`). Подавляется в headless/`TERM=dumb`, при повторе журнала `SessionLoaded`,
    при прерывании оператором `Esc` (`Stop::Interrupted`) и при ходах короче `notify_after_s` (если
    `notify_after_s > 0`; пачки `manual` коалесируются по переходу очереди `0 -> 1` и сбрасывают таймер ожидания при
    действии оператора; `! <cmd>` сигнал `notify` не вызывает).

### 5.5. Непротиворечивая карта хоткеев

| Хоткей (латиница / ЙЦУКЕН) | Область | Действие |
|---|---|---|
| `Enter` / `Shift+Enter` (`Alt+Enter`, `Ctrl+J`) | Composer | Отправить (в очередь при занятости) / новая строка |
| `Ctrl+A`/`E`/`U`/`K`/`W`, `Home`/`End`, `Alt+←/→` | Composer | Стандартное графемное редактирование (без коллизий) |
| `PgUp` / `PgDn` | Везде | Постраничная прокрутка потока |
| `Ctrl+X` (`Ctrl+Ч`) | Глобально | Войти/выйти из **Stream Browse Mode** (`j/k/u/d/g/G/e/o/y`) |
| `Ctrl+P` (`Ctrl+З`) или `/` (строка 1, кол. 0) | Глобально (`v0.8.0+`) | Командная палитра / slash-команды (`v0.8.0`: сессии, лимиты, rewind, `work/out`, `/diff`, `/mouse`, `/copy`; `v0.9.0`: `/config`, `/new`, `/clear`, `/resume`, `/rename`, `/fork`, `/model`, `/mode`, `/cost`, `/context`, `/unload`, `/skill`, `/help`, `/quit`) |
| `@` (начало или после пробела) / `! <cmd>` (строка 1, кол. 0) | Composer (`v0.9.0+`) | Нечёткий автокомплит `@path` / локальный shell в `Phase::Idle` |
| `Ctrl+R` (`Ctrl+К`) | Глобально | Открыть очередь подтверждений `manual` |
| `Ctrl+O` (`Ctrl+Щ`) | Глобально (`v0.8.0+`) | Инспектор `work/out/` и диффов `transcript.json` |
| `Alt+D` или `F3` (или `/diff`) | Глобально (`v0.8.0+`) | Оверлей изменённых файлов и unified diff |
| `Ctrl+G` (`Ctrl+П`) | Composer (`v0.8.0+`) | Открыть черновик в `$EDITOR` |
| `Ctrl+Y` (`Ctrl+Н`) | Глобально | Копировать последний ответ / выбранный блок (`OSC 52`) |
| `Ctrl+T` (`Ctrl+Е`) / `Tab` / `Shift+Tab` | `N > 1` (`v2.0.0`) | Оверлей роя (Roster/Feed/Board) / цикл пиров (плюс `Alt+1..9`) |
| `F2` (или `/mouse`) | Глобально | Переключить `mouse_capture` (не `Ctrl+M`!) |
| `Ctrl+L` (`Ctrl+Д`) | Глобально | Принудительный полный redraw (`terminal.clear()`) |
| `Esc` | Контекстно | Закрыть оверлей / свернуть карточку `manual` / прервать шаг (в `N > 1` с 500 мс защитой после закрытия оверлея или двойным `Esc` для остановки всей команды) |
| `Ctrl+C` (x2 за 2 с) / `Ctrl+Z` (`Ctrl+Я`) | Глобально | Одиночный очищает непустой composer или показывает `Press Ctrl+C again to exit` / `Suspend` |

## 6. Мониторинг роя агентов (`1 -> N -> 1`, `v2.0.0`)

Дизайн строго следует [docs/team.ru.md](team.ru.md): рой прорастает из `A1` без отдельного режима запуска и
схлопывается обратно.

### 6.1. Полоска пиров и фокусный режим (Focus View)

При `N > 1` в верхней строке экрана (1 строка, без рамок) появляется адаптивная полоска пиров:

```text
[A1 ●]  A2*◐  A3 ◷42s  A4!||  ✓×2   │  Ctrl+T: рой  Tab: пир
───────────────────────────────────────────────────────────────────────────────
  [team] A1 recruited A2 (fork, isolated) — "implement parser tests"
  [team] A2 -> A1: "parser tests green, submitted to kalita/team-01J9"
```

- **Иконки `TeamState` (фиксированная предсказуемая ширина, без неоднозначных 1-vs-2 глифов) и индикаторы:**
  - `TeamState`: `.` `Pending`, `●` `Active` (при фокусе/списке детализируется фазой ядра `◐` `Asking` / `▸`
    `Running`), `○` `Idle`, `◷` `Waiting` (с опциональным `42s`, если задан `--timeout` и таймер не приостановлен),
    `||` `Paused` (детерминированный 2-колоночный ASCII), `✓` `Retired`, `✗` `Failed`.
  - Модификаторы чипа: `*` — dirty `isolated` worktree; `!` — активный `manual`-запрос или `Paused`/`Limit`/`Crash`.
- **Переполнение полоски при `N = 10..16`:**
  1. На окнах `< 90` колонок правая подсказка скрывается.
  2. Терминальные `Retired` сворачиваются в компактный счётчик `✓×N`.
  3. Всегда закрепляются сфокусированный пир и пиры, требующие внимания (`!` — `Approval` или `Paused`); остальные
     показываются горизонтальным окном вокруг сфокусированного с маркерами `<+K` / `+M>`.
- **Изоляция состояния и троттлинг:** у каждого пира сохраняется свой якорь скролла и черновик ввода. Отправка `Enter`
  идёт выбранному нетерминальному, не-`Pending` пиру (если все пиры `Retired`/`Failed` — создаётся новая сессия).
  Фоновые пиры обновляют статусы батчем раз в 250 мс и хранят ограниченные кольцевые буферы предпросмотра.

### 6.2. Оверлей роя (`Ctrl+T`): три вкладки

Один переключаемый оверлей (`1` Roster · `2` Feed · `3` Board), закрываемый по `Esc`:

1. **Roster:** таблица всех пиров (`id`, `TeamState`, `Phase`/команда, `rw`/`ro`, `shared`/`isolated` + `dirty`,
   `open_claims`, расход `$` или `$—`), очередь FIFO (`queued: 1/4`), общие лимиты (`team_turns_used/max`,
   `team_budget_usd`, `team_deadline_rem_s`). Клавиши: `Enter` — перейти в поток пира; `r` (`к`) — `ResumePeer` для
   `Paused` и восстановимого `Idle { Limit | Truncated | Refused }`; `R` — `ResumeRun` при `run_paused = true`.
2. **Feed:** хронологическая лента событий всего роя (`recruit`, `claim`, `send`, `submit`, `sync`, `resumed`,
   `retire`, `failed`, `deadlock_wake`, `paused`).
3. **Board:** активные `claim` (`scope`, `owner`, `owner_state`, жёлтый `[overlap]`) и `note` (`author(rw|ro)`,
   `rev=N`). Клавиша `h` (`р`) переключает показ истории правок из WAL.

## 7. Инспекция изменённых файлов, `transcript.json` и `work/out/` (`v0.8.0+`)

### 7.1. Изменённые файлы и unified diff (`Alt+D` / `F3` / `/diff`)

- **Защитная сборка на стороне хоста:** сводка пересчитывается строго после `End` (и в `v2.0.0` после `submit`/`sync`)
  и только если рабочая папка — git-репозиторий. Хостовые вызовы `git` обязаны:
  - очищать `key_env` и выставлять `GIT_TERMINAL_PROMPT=0`;
  - передавать `--no-pager -c core.hooksPath=/dev/null -c core.fsmonitor=false -c core.sshCommand=false -c
    protocol.ext.allow=never -c gc.auto=0 --no-ext-diff --no-textconv`, нейтрализовать `diff.*`/`merge.*` и
    использовать filter-free plumbing (либо явную нейтрализацию `filter.<name>.clean` для недоверенных репо-конфигов),
    отделяя пути разделителем `--`;
  - безусловно исключать `.kalita/` и уважать `.gitignore` + `<commondir>/info/exclude` (чтобы секреты из
    игнорируемых `.env` не попадали в UI/буфер);
  - для неотслеживаемых файлов (включая вложенные пути) обходить каталоги покомпонентно через
    `openat(..., O_DIRECTORY | O_NOFOLLOW)` и открывать конечный файл через `openat(O_NOFOLLOW | O_NONBLOCK)` +
    `fstat(S_ISREG)` с лимитом размера (защита от промежуточных симлинков и TOCTOU);
  - выполняться в убиваемой группе процессов с таймаутом и лимитом байт вывода;
  - принимать в `RequestDiff` только пути из актуального белого списка `ChangedFilesDto` и прогонять результат через
    маскирование секретов (`v0.10.0+`).
- **Отображение:** при ширине `>= 90` — список файлов слева и unified diff справа; на узких/низких окнах —
  переключение одной панелью (`Tab`). В `v2.0.0` (`isolated`) файлы группируются на ветку `kalita/team-<run>` и
  локальные `worktree` пиров (с пометкой `unsubmitted` и открытых `claim`).

### 7.2. Инспектор `transcript.json` и `work/out/` (`Ctrl+O`)

- **Диффы `transcript.json` (`v0.8.0`):** `TranscriptDiffDto` показывает источник правки (`Model` / `Plan` /
  `Operator`), затронутые роли (`user`/`assistant`/`tool`, выделяя правки `user`), и ограниченный diff с видимым
  экранированием управляющих/BiDi-символов и маскированием секретов (`v0.10.0+`).
- **Безопасное чтение `work/out/`:** `RequestOutputFile { out_path, offset }` принимает **только** однокомпонентные
  имена из зафиксированных журналом `Record::Begin { out }` текущей сессии (или указанного `peer_id` в `v2.0.0`),
  открывает файл через `openat(work_out_dirfd, name, O_NOFOLLOW | O_RDONLY | O_NONBLOCK)` + `fstat(S_ISREG)`,
  читает ограниченную страницу от `offset`, применяет маскирование секретов (`v0.10.0+`) и строгий санитайзер.

## 8. Безопасность терминала, отказоустойчивость и производительность

*Примечание о модели угроз (Доктрина #12):* Kalita опирается на внешнюю изоляцию машины (отдельный ПК, ВМ, контейнер).
Санитайзер терминала, `manual`-очередь и маркеры `ro` являются защитными барьерами оператора и UI, а не встроенной
песочницей ОС.

### 8.1. Потоковый санитайзер ECMA-48 и BiDi

Все внешние строки проходят через детерминированный **потоковый (stateful) автомат ECMA-48** (по одному экземпляру на
поток `CommandOutput`, `LocalCommandOutput` и `Live`, с ограниченным буфером незавершённой последовательности
`<= 256` байт, чтобы разрыв `\x1b]52;...` или CSI по границе чанков не мог обойти фильтр или раздуть память).

Обрабатываемые и блокируемые классы: 7-битные `ESC` (`CSI`, `OSC` включая `OSC 52`/`OSC 8`/`OSC 0,2`, `DCS`, `APC`,
`PM`, `SOS`, а также 2-байтовые и nF `ESC` вроде `ESC c`, `ESC ( 0`, `ESC 7`/`8`), 8-битные `C1` (`0x80..=0x9F`,
включая `0x90`, `0x98`, `0x9B`, `0x9D`, `0x9E`, `0x9F`), `C0` (`0x00..=0x1F`), `0x7F` (`DEL`), символы управления
направлением Unicode BiDi (`U+202A..=U+202E`, `U+2066..=U+2069`, `U+200E..=U+200F`, `U+061C`) и невидимые форматирующие
`Cf`/Tag-символы (`U+200B..=U+200D`, `U+FEFF`, `U+E0000..=U+E007F`).

Четыре строгих режима:

1. **Однострочный строгий** (пути `git`, `PathCandidates`, `label`, `submit --title`, `board --scope`,
   `Failed(reason)`, заголовки сессий, `SkillSummaryDto`, `ModelOptionDto`): дополнительно заменяет `\n`, `\r`, `\t` на
   пробелы — исключена подделка строк в таблицах, заголовках и списках.
2. **Многострочный строгий** (Markdown, `board`, `PeerMessage`, `memory`, `OutputFileLoaded`, `Event::Problem`,
   headless `stderr` и headless `stdout` при TTY): сохраняет `\n` и табуляцию (пробелами), вырезает все запрещённые
   последовательности. Рендерер `pulldown-cmark` **никогда не генерирует `OSC 8`**.
3. **Видимое экранирование (WYSIWYG)** (`ApprovalPromptDto`, `TranscriptDiff`, `DiffLoaded`): вместо тихого удаления
   показывает скрытые ESC/C0/`\r`/`0x7F`/C1/BiDi/Tag явными токенами (`\x1b`, `\r`, `\u{202E}`) с предупреждением
   `[! hidden chars]`, исключая расхождение между увиденным и исполняемым.
4. **Парсер `CommandOutput` / `LocalCommandOutput` в `ratatui::style::Style`:** нормализует прогресс-бары с
   `\r`/`\r\n` и преобразует исключительно белый список базовых SGR (`0`, `1`, `2`, `30..=37`, `39`, `90..=97`;
   запрещены `7` inverse, `8` conceal, двоеточия `:`, приватные маркеры `?`/`>` и любые составные коды с неразрешённым
   параметром) в типизированные `Span` со сбросом стиля в конце каждой строки. **В `ratatui::Buffer` не попадает ни
   один сырой байт `ESC`.**

Потоковое маскирование секретов (`v0.10.0+`) работает на стороне хоста с построчной буферизацией / перекрытием хвоста,
чтобы секрет, разорванный границей чанка `CommandOutput` / `LocalCommandOutput`, не просочился в UI; маскирование также
обязательно для `DiffLoaded`, `OutputFileLoaded`, `TranscriptDiff`, `BoardSnapshot`, `TeamFeed` и заметок `[memory]`
(`Record::User { human: false }`).

### 8.2. Гигиена терминала, сигналы и паники

- **Единая идемпотентная процедура сброса TTY** (защищена `AtomicBool` — повторно взводится при возврате из
  `$EDITOR` и `SIGCONT`, состояния `kitty_enabled` и `mouse_capture` также хранятся атомарно; выполняется без блокировок
  мьютексов и с игнорированием ошибок записи на случай закрытого fd):
  1. `CSI ? 2026 l` (завершить синхронизированный блок первым);
  2. `PopKeyboardEnhancementFlags` **только если** флаг `kitty_enabled == true` (подтверждён при старте);
  3. выключить `mouse_capture` (если включён);
  4. выключить Bracketed Paste (`CSI ? 2004 l`);
  5. выйти из Alternate Screen и показать курсор;
  6. выполнить `stdout.flush()`;
  7. выключить raw mode.
- **Panic hook и сигналы:** panic hook сначала вызывает единый сброс TTY, затем **санитизирует, маскирует и ограничивает
  по длине** текст паники перед печатью в `stderr` (исключая проброс сырых ESC или секретов на восстановленный экран).
  `Drop`-guard при раскрутке стека видит выставленный `AtomicBool` и не делает повторный pop Kitty. `SIGTERM` и
  `SIGHUP` также вызывают сброс TTY до завершения.
- **`Ctrl+Z` (`SIGTSTP`/`SIGCONT`) и `SIGWINCH`:** в raw mode `Ctrl+Z` (`Ctrl+Я`) перехватывается как событие клавиши,
  паркует `tty_reader`, сбрасывает TTY и шлёт `UiAction::Suspend` (оркестратор отправляет `SIGTSTP` через `rustix`).
  После `SIGCONT` (`ResumedFromSuspend`) восстанавливаются все активные режимы, запрашивается размер, вызывается
  `terminal.clear()` и возобновляется `tty_reader`. `SIGWINCH` коалесируется к ближайшему кадру с ленивым пересчётом
  высот и якорением скролла по `(block_id, line_offset)`.

### 8.3. Ограничение памяти и backpressure

- Кольцевой буфер предпросмотра на каждый блок команды (агентский `bash` и `! <cmd>` из `v0.9.0`) ограничен
  (`<= 256` строк / `<= 64 КБ`); полный вывод агентских команд хранится в `work/out/` и подгружается постранично.
- Поток виртуализирован: раскладываются только видимые блоки, кэш высот инвалидируется лениво при изменении ширины.
- Канал `UiEvent` коалесирует потоки `CommandOutput`/`LocalCommandOutput`/`Live`, никогда не задерживая критические
  события (`Saved`, `ApprovalRequested`, `Problem`, `Interrupt`, `SessionLoaded`).

### 8.4. Критические экраны: онбординг, чужой репозиторий и восстановление после `kill -9`

- **Приоритет стартовых экранов (`v0.9.0+`):** `OnboardingPrompt` (отсутствие дефолтного личного конфига `NotFound`)
  -> `TrustPrompt` (чужие `.kalita/`, `AGENTS.md` или проектные `SKILL.md`) -> активная сессия.
- **Первичный `OnboardingPrompt` (`v0.9.0`):** показывается только при `NotFound` дефолтного пути личного конфига в
  интерактивном TTY (повреждённые/симлинковые конфиги и запуски без TTY завершаются fail-closed с кодом `1`). Игнорирует
  `.kalita/config.toml`; отмена по `Esc`/`Ctrl+C` чисто выходит, не создавая и не изменяя файлы.
- **Чужой `.kalita/` или инструкции репо (`v0.4.0` / `v0.7.0` TUI / `v0.9.0` / `v2.0.0`):** сканируется строго через
  `O_NOFOLLOW`; до решения оператора конфиг, сессии, память, команды, git-ветка и (`v0.9.0+`) `AGENTS.md`, проектные
  `SKILL.md` и автокомплит `@path` не загружаются (включая свежие клоны без `.kalita/`, содержащие `AGENTS.md` или
  проектные `SKILL.md`). Даже после подтверждения доверия **чужие сессии, командные запуски и dotfiles никогда не
  возобновляются автоматически** — для этого требуется явный выбор оператора, `--resume` или (в уже доверенном репо)
  `-c`/`--continue`.
- **Восстановление после `kill -9` (`Stop::Crash`):** вверху потока отображается явный баннер с прерванной командой
  (`RunStatus::Unknown`, не перезапускалась — Доктрина #10, включая запуск через `-c`/`--continue`) и переходом к
  `work/out/`; при `N > 1` отображается баннер `RunPaused` со списком `Paused`-пиров и явным действием `ResumeRun` (`R`
  в Roster или кнопка в баннере).

## 9. Headless CLI (неинтерактивный режим, `v0.5.0+`, `v0.9.0` и `v2.0.0`)

Headless-режим включается, если `stdin` **или** `stdout` не является TTY, если `TERM=dumb`, либо по явному флагу
`--non-interactive` (`-p` / `--print`):

- **Потоки:** `stdout` получает **только** финальный ответ завершающего агента (пропущенный через многострочный строгий
  санитайзер, **если `stdout` является TTY**, и без изменений при пайпе, чтобы не ломать машинную обработку); `stderr`
  получает детерминированные санитизированные строки прогресса, `Event::Problem` и ошибок (при `N > 1` с префиксом
  `[peer:<id>]`). В headless и `TERM=dumb` сигналы `BEL` и `OSC 9` **никогда** не выводятся.
- **Fail closed без TTY:** отсутствие или повреждение дефолтного личного конфига завершается fail-closed с кодом `1`
  (без запуска онбординга); любой запрос `manual`/`ask` (`bash`, `recruit`, `submit`) и любой неподтверждённый
  `.kalita/` / `AGENTS.md` / проектный `SKILL.md` без TTY немедленно завершаются отказом с кодом `2`, никогда не
  зависая. `-c`/`--continue` (взаимоисключающий с `--resume`/`--session`) сначала проверяет доверие к репо, в headless
  возвращает код `1`, если предыдущей сессии нет, и код `4` при `Stop::Crash` без перезапуска.
- **Детерминированные коды возврата:**

| Код | Значение (`N = 1` и `N > 1`) |
|---|---|
| `0` | Чистое завершение (`Stop::Done`; в `v2.0.0` — чистое завершение команды: все пиры `Idle { Done }` / `Retired` / часть `Failed` при успешном завершении остальных, см. [docs/team.ru.md](team.ru.md)) |
| `1` | Общая ошибка конфигурации, журнала, ввода-вывода или `Stop::Fault` |
| `2` | Отказ политики (`Exit::Denied`, fail-closed `manual`/`ask` или чужой `.kalita/` без TTY, `Stop::Refused`) |
| `3` | Исчерпание бюджета, ходов, окна или дедлайна (`Stop::Limit`, `Stop::Truncated`, `Stop::Overflow`, `team_budget_usd` / `team_max_turns` / `team_deadline_s`) |
| `4` | Незавершённое приостановленное или аварийное состояние (`Stop::Crash`, `Paused` / `RunPaused` без завершения, либо все пиры `Failed` в `v2.0.0`) |
| `130` | Прерывание пользователем (`Stop::Interrupted` / `SIGINT`) |

## 10. Поэтапная разбивка и план верификации

### 10.1. Соответствие этапам [ROADMAP.ru.md](../ROADMAP.ru.md)

| Этап | Что реализуется в `kalita-core`, `kalita-tui` и CLI |
|---|---|
| `v0.5.0` | Чистый `kalita_core::sanitize`; headless CLI (`--non-interactive`/`-p`, `stdout`/`stderr`, коды возврата, fail-closed `manual` и `.kalita/` без TTY). |
| `v0.7.0` | Крейт `kalita-tui`: `TuiOptions`, `SessionLoaded`, Alternate Screen, безрамочный поток, DEC 2026, 0 FPS idle (`tty_reader`), `SIGWINCH` reflow, panic/`SIGTERM`/`Ctrl+Z` restore, `TrustPrompt`, базовый неперехватывающий `manual` (`AllowOnce`/`Deny`), composer (Bracketed Paste, графемы, ЙЦУКЕН, `State.inbox` queue), Stream Browse Mode, Markdown без `OSC 8`, SGR->`Style`, статус-бар ANSI-16, `OSC 52`. |
| `v0.8.0` | `AllowRule` (строго в `~/.config/kalita/` + preview), `ro` в метаданных, инспектор изменённых файлов и unified diff (`Alt+D`/`F3`), диффы `transcript.json` и постраничный `work/out/` (`Ctrl+O`), палитра (`Ctrl+P`), `SwitchSession`, `Input::Edit` и синхронный `$EDITOR` handoff, `UpdateLimits`, маркеры `[memory]`. |
| `v0.9.0` | Первичная настройка конфига в TUI (только при `NotFound`) и `/config` (атомарно `0700`/`0600`, локальный пустой `key_env` допустим, ноль сырых ключей), CLI `-c`/`--continue`, `/new` (`/clear`), `/resume`, `/rename`, `/fork`, `/model` того же формата, `/mode`, `/cost`/`/context`, `/rewind`, `/unload`, `/help`, `/quit`, `@path` автокомплит, `! <cmd>` локальный shell в `Phase::Idle` с отменой по `Esc`, опциональные статичные сигналы `bell`/`OSC 9`, доверенные `AGENTS.md` и ленивые `SKILL.md` (`/skill`) через `Input::UserWithNote`. |
| `v0.10.0` | Потоковое хост-маскирование секретов в `CommandOutput`, `LocalCommandOutput`, `DiffLoaded`, `OutputFileLoaded`, `TranscriptDiff`, `OSC 52`, памяти и журнале. |
| `v1.0.0` | Заморозка контрактов `UiEvent`/`UiAction`, схемы `[tui]` и кодов CLI; полная верификация одиночного агента. |
| `v2.0.0` | Попирная маршрутизация (`peer_id`, `1 -> N` промоция `A1`), адаптивная полоска пиров (`N = 1..16`), троттлинг фона, оверлей роя (Roster / Feed / Board), `ResumePeer` / `ResumeRun`, worktree-группировка diff, мультипирная очередь `manual` (`bash`/`recruit`/`submit`), headless `[peer:<id>]`. |

### 10.2. Трёхуровневая матрица автотестов

Все тесты детерминированы (без сети, зависимости от порядка и настенных часов; в unit-тестах инжектируется виртуальное
время `now: Millis`, в PTY-тестах фиксируются `TERM=xterm-256color`, размеры окна, барьеры синхронизации вместо
`sleep`, жёсткие таймауты и уборка дочерних процессов по [CONTRIBUTING.md](../CONTRIBUTING.md)):

1. **Уровень 1 — чистые unit/snapshot-тесты (`TestBackend` + `now: Millis`):**
   - `kalita_core::sanitize` и SGR->`Style`: 7-bit ESC, 8-bit C1, `0x7F`, `OSC 52`/`OSC 8`, BiDi/Tag, запрет SGR 7/8 и
     разрыв ESC/UTF-8 по границе чанков; 4 режима (однострочный `\n`-escape, многострочный, WYSIWYG-экранирование,
     SGR-спаны без сырых ESC в `ratatui::Buffer`).
   - Ядро в UI: `Live::Reset` и отброс устаревших тикетов, `Event::Problem`, `Record::Revert`, все `RunStatus` и
     `Stop`, `Usage.cost == None` (`$—`, никогда `$0.00`), `SessionLoaded` сброс состояния.
   - Приоритетное усечение статус-бара на 40 / 60 / 80 / 140 колонках (`AUTO`/`MANUAL` и `State.missed` сохраняются),
     деградация малых окон (`50x15` и `< 24x6` без паники).
   - Composer и фокус: графемы (кириллица, ZWJ), Bracketed Paste (лимит, чип, раскрытие, игнор в `Approval`/`Trust`),
     ЙЦУКЕН в аккордах и модальных клавишах, `/` только в колонке 0, Stream Browse Mode (`Ctrl+X`), `State.inbox`
     очередь.
   - `v0.7.0` безопасность и режимы: прибытие `ApprovalRequested` на пустой и непустой composer не взводит `y`/`a`;
     `ApprovalResolved` queue-swap и `←`/`→` сбрасывают фокус и отменяют pending `AllowRule`; `Esc` сворачивает
     карточку без `Deny`; `TrustPrompt`, `Stop::Crash` (`RunStatus::Unknown`) и `NO_COLOR`.
   - `v0.8.0`: `AllowRule` запрещён для метасимволов/`recruit`/`submit`, `ChangedFiles`/unified diff (узкий/широкий
     режим, `[truncated]`, non-git `branch: None`), `TranscriptDiff` (источник правки и подсветка `role: user`),
     постраничный `OutputFileLoaded`, палитра `Ctrl+P`, `SwitchSession`, `Phase::Idle` guard для
     `EditContext`/`OpenEditor(Transcript)`, `UpdateLimits` bounds.
   - `v0.9.0`: валидация онбординга/`/config` (запрет сырых секретов и невалидных имён env при разрешении пустого
     `key_env` на локальных loopback-эндпоинтах, узкие/низкие окна, ЙЦУКЕН, `NO_COLOR`, чистая отмена по `Esc`),
     `/new`/`/clear`/`/rename`/`/fork`/`/model`/`/mode`/`/cost`/`/context`/`/rewind`/`/unload`/`/help`/`/quit` и
     ограничения `Phase::Idle` (плюс сохранение ожидающих `manual`-карточек при `SetMode`), граница `@path` (игнор
     `foo@bar.com`) и несрабатывание `/`/`!`/`@` при Bracketed Paste, санитизированные ограниченные блоки `! <cmd>` +
     `CancelLocalCommand`, вызов `/skill` в раздельных пространствах имён и отправка/подавление статичных сигналов
     `notify` `OSC 9`/`bell` (`now: Millis`, короткие ходы, `Esc`, `SessionLoaded` replay, коалесинг `manual`).
   - `v0.10.0`: потоковое хост-маскирование секретов при разрыве по границе чанков в `CommandOutput`,
     `LocalCommandOutput`, `DiffLoaded`, `OutputFileLoaded`, `TranscriptDiff` и `OSC 52`.
   - `v2.0.0`: `N = 1` (0 хрома) -> промоция `A1` -> `N = 16` переполнение полоски пиров на 60 кол., `SessionLoaded`
     попирный replay (`A1..AN`), сохранение скролла и черновика на пира, `Waiting(None)` vs `Waiting(Some)` +
     `timer_suspended`, `ResumePeer` (`Paused` + `Idle { Limit }`) и `ResumeRun`, `Board` overlap/`owner_state`,
     250 мс троттлинг фона по `now: Millis`.
2. **Уровень 2 — интерактивные PTY-тесты (`rustix::pty` + `vt100`):**
   - шторм `SIGWINCH` (140x40 -> 50x15 -> 20x5 -> 120x35) во время стриминга без артефактов и ручного `Ctrl+L`;
   - реальный Bracketed Paste (`\x1b[200~...\x1b[201~`) и проверка отсутствия pastejacking в `Approval`/`TrustPrompt`;
   - шторм `bash` (мегабайты `stdout` + разорванные ESC-инъекции) при отзывчивом `Esc` и ограниченной RAM;
   - восстановление терминала (DEC 2026 end, Alternate Screen, raw mode, отсутствие двойного Kitty pop) при выходе,
     двойном `Ctrl+C`, `Ctrl+Z` (`SIGTSTP`/`SIGCONT`), `SIGTERM` и искусственной панике с проверкой санитайзинга паники;
   - синхронный `$EDITOR` handoff (подменный скрипт-редактор: освобождение TTY, `0600` temp file, возврат и redraw);
   - (`v0.9.0`) атомарное сохранение онбординга `0700`/`0600` и чистая отмена `Esc`/`Ctrl+C` с восстановлением TTY,
     стриминг `! <cmd>` + teardown PGID по `Esc` + очищенные `key_env`, реальная отправка/подавление `BEL`/статичного
     `OSC 9` (и `tmux` DCS), а также интерактивный `-c`/`--continue` с `TrustPrompt`/`Stop::Crash`;
   - (`v2.0.0`) многопирный флуд с троттлингом, санитайзингом `board`/`DM`/`submit` и фокусом `manual`-очереди.
3. **Уровень 3 — неинтерактивные pipe-тесты без PTY (`std::process::Command`):**
   - (`v0.5.0` и `v2.0.0`) разделение `stdout` (чистый ответ) и `stderr` (`[peer:<id>]` и `Event::Problem`),
     санитайзинг `stdout` при TTY-флаге `--non-interactive`, принудительный headless при `TERM=dumb`;
   - матрица кодов возврата (`0`, `1`, `2`, `3`, `4`, `130`);
   - (`v0.9.0`) отсутствие или повреждение/симлинк дефолтного личного конфига с fail-closed кодом `1` без зависания,
     headless `-c`/`--continue` (последняя сессия, код `1` при отсутствии сессий, взаимоисключение с
     `--resume`/`--session`, недоверенный `.kalita/` код `2`, `Stop::Crash` код `4`), fail-closed код `2` для
     недоверенных `AGENTS.md` / проектных `SKILL.md` и ноль `BEL`/`OSC 9` в headless/`TERM=dumb`;
   - fail-closed отказ (`код 2`) на `manual`/`ask` (`bash`, `recruit`, `submit`) и чужой `.kalita/` при отсутствии TTY
     на `stdin` или `stdout`.
