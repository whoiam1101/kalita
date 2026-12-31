/*!
 * Operator `kalita mem` subcommand execution with fail-closed repository trust
 * enforcement, fresh-repo safety (read-only queries and invalid mutations never
 * create `.kalita/`), ANSI-16 TTY visualization with pre-escape secret
 * redaction, machine-readable graph exports, and compaction.
 */
mod write;

use crate::{
    mem_broker::compute_graph_stale,
    mem_cli::{GraphArgs, GraphFormat, MemCommand, NeighborsArgs, SearchArgs, ShowArgs},
    mem_client::write_stdout_text,
    session_fs::{
        FreshKalitaOutcome, create_fresh_kalita_dir, remove_empty_kalita_dir, resolve_project_root,
    },
    ui::{self, EXIT_ERROR, EXIT_REFUSED},
};
use kalita_host::{
    EndpointConfig, TrustError, TrustOutcome, TrustStore, ensure_kalita_gitignore,
    load_user_config, user_config_path,
};
use kalita_memory::{
    Graph, MemoryEvent, MemoryStore, SearchQuery, export_dot, export_json, export_mermaid,
    format_neighbors, format_search_results, neighbors, redact_node, redact_secrets,
    render_overview, render_tree, search, show_node, validate_anchor_path,
};
use std::{
    collections::BTreeSet,
    env, fs,
    io::{self, IsTerminal},
    path::Path,
};
use write::{run_add, run_link, run_supersede};

const OPERATOR_SHARD: &str = "operator.jsonl";
const OPERATOR_SEARCH_MAX_RESULTS: usize = 20;

/// Enforce repository trust on `project_root` before reading or mutating `.kalita/`.
pub(crate) fn enforce_trust(
    project_root: &Path,
    can_prompt: bool,
) -> Result<(TrustStore, TrustOutcome), u8> {
    let trust_store = match TrustStore::default_location() {
        Ok(store) => store,
        Err(err) => {
            ui::write_error(&err.to_string());
            return Err(EXIT_ERROR);
        }
    };
    match trust_store.enforce(project_root, can_prompt, ui::prompt_trust) {
        Ok(outcome) => Ok((trust_store, outcome)),
        Err(err @ (TrustError::UntrustedNonInteractive(_) | TrustError::Rejected(_))) => {
            ui::write_error(&err.to_string());
            Err(EXIT_REFUSED)
        }
        Err(err) => {
            ui::write_error(&err.to_string());
            Err(EXIT_ERROR)
        }
    }
}

/// Collect live secret values for the provided configured `key_env` names.
#[must_use]
pub(crate) fn collect_extra_secrets(key_envs: &[String]) -> Vec<String> {
    let mut unique = BTreeSet::new();
    for name in key_envs {
        if let Ok(val) = env::var(name)
            && !val.is_empty()
        {
            unique.insert(val);
        }
    }
    unique.into_iter().collect()
}

/// Best-effort collection of configured user `key_env` values for operator CLI redaction.
#[must_use]
fn collect_user_extra_secrets() -> Vec<String> {
    let Ok(path) = user_config_path() else {
        return Vec::new();
    };
    let Ok(user_cfg) = load_user_config(&path) else {
        return Vec::new();
    };
    let names: Vec<String> = user_cfg
        .endpoint
        .values()
        .filter_map(EndpointConfig::effective_key_env)
        .map(str::to_owned)
        .collect();
    collect_extra_secrets(&names)
}

/// Execute an operator `kalita mem` subcommand and return its deterministic exit code.
#[must_use]
pub fn execute(cmd: &MemCommand) -> u8 {
    let stdin_is_tty = io::stdin().is_terminal();
    let stdout_is_tty = io::stdout().is_terminal();
    let stderr_is_tty = io::stderr().is_terminal();
    let term_is_dumb = env::var("TERM").ok().as_deref() == Some("dumb");
    let can_prompt = stdin_is_tty && stdout_is_tty && stderr_is_tty && !term_is_dumb;
    let color_allowed = stdout_is_tty && !term_is_dumb && env::var_os("NO_COLOR").is_none();

    let project_root = match resolve_project_root(cmd_cwd(cmd)) {
        Ok(root) => root,
        Err(msg) => {
            ui::write_error(&msg);
            return EXIT_ERROR;
        }
    };

    let (trust_store, trust_outcome) = match enforce_trust(&project_root, can_prompt) {
        Ok(pair) => pair,
        Err(code) => return code,
    };

    let extra_secrets = collect_user_extra_secrets();
    let store = MemoryStore::new(&project_root);
    let mut fresh_ctx = FreshInitCtx {
        is_fresh: trust_outcome == TrustOutcome::Fresh,
        trust_store: &trust_store,
        can_prompt,
    };

    let res = match cmd {
        MemCommand::Graph(args) => run_graph(&store, args, color_allowed, &extra_secrets),
        MemCommand::Search(args) => run_search(&store, args, &extra_secrets),
        MemCommand::Show(args) => run_show(&store, args, &extra_secrets),
        MemCommand::Neighbors(args) => run_neighbors(&store, args, &extra_secrets),
        MemCommand::Add(args) => run_add(&store, args, &extra_secrets, &mut fresh_ctx),
        MemCommand::Link(args) => run_link(&store, args, &extra_secrets, &mut fresh_ctx),
        MemCommand::Supersede(args) => run_supersede(&store, args, &extra_secrets, &mut fresh_ctx),
        MemCommand::Compact(_) => run_compact(&store, fresh_ctx.is_fresh),
    };

    match res {
        Ok(text) => write_stdout_text(&text),
        Err(CmdErr::Exit(code)) => code,
        Err(CmdErr::Message(msg)) => {
            ui::write_error(&redact_secrets(&msg, &extra_secrets));
            EXIT_ERROR
        }
    }
}

pub(super) enum CmdErr {
    Message(String),
    Exit(u8),
}

impl From<String> for CmdErr {
    fn from(msg: String) -> Self {
        Self::Message(msg)
    }
}

pub(super) struct FreshInitCtx<'a> {
    pub(super) is_fresh: bool,
    trust_store: &'a TrustStore,
    can_prompt: bool,
}

impl FreshInitCtx<'_> {
    pub(super) fn ensure_ready(&mut self, project_root: &Path) -> Result<(), CmdErr> {
        if self.is_fresh {
            establish_fresh_mem_kalita(project_root, self.trust_store, self.can_prompt)
                .map_err(CmdErr::Exit)?;
            self.is_fresh = false;
        } else {
            ensure_kalita_gitignore(project_root).map_err(|err| {
                CmdErr::Message(format!("failed to prepare '.kalita/.gitignore': {err}"))
            })?;
        }
        Ok(())
    }
}

fn cmd_cwd(cmd: &MemCommand) -> Option<&Path> {
    match cmd {
        MemCommand::Graph(a) => a.cwd.as_deref(),
        MemCommand::Search(a) => a.cwd.as_deref(),
        MemCommand::Show(a) => a.cwd.as_deref(),
        MemCommand::Neighbors(a) => a.cwd.as_deref(),
        MemCommand::Add(a) => a.cwd.as_deref(),
        MemCommand::Link(a) => a.cwd.as_deref(),
        MemCommand::Supersede(a) => a.cwd.as_deref(),
        MemCommand::Compact(a) => a.cwd.as_deref(),
    }
}

fn establish_fresh_mem_kalita(
    project_root: &Path,
    trust_store: &TrustStore,
    can_prompt: bool,
) -> Result<(), u8> {
    match create_fresh_kalita_dir(project_root) {
        Ok(FreshKalitaOutcome::Created) => {
            if let Err(err) = trust_store.record(project_root) {
                remove_empty_kalita_dir(project_root);
                ui::write_error(&format!("failed to record repository trust: {err}"));
                return Err(EXIT_ERROR);
            }
            if let Err(err) = ensure_kalita_gitignore(project_root) {
                ui::write_error(&format!("failed to prepare '.kalita/.gitignore': {err}"));
                return Err(EXIT_ERROR);
            }
            Ok(())
        }
        Ok(FreshKalitaOutcome::AlreadyExists) => {
            let (_, rechecked) = enforce_trust(project_root, can_prompt)?;
            if rechecked == TrustOutcome::Fresh {
                ui::write_error("project '.kalita/' directory changed concurrently during startup");
                return Err(EXIT_ERROR);
            }
            if let Err(err) = ensure_kalita_gitignore(project_root) {
                ui::write_error(&format!("failed to prepare '.kalita/.gitignore': {err}"));
                return Err(EXIT_ERROR);
            }
            Ok(())
        }
        Err(msg) => {
            ui::write_error(&msg);
            Err(EXIT_ERROR)
        }
    }
}

fn redact_graph(graph: &Graph, extra_secrets: &[String]) -> Graph {
    let mut events = Vec::with_capacity(graph.nodes().len() + graph.edges().len());
    for node in graph.nodes().values() {
        let mut cloned = node.clone();
        redact_node(&mut cloned, extra_secrets);
        events.push(MemoryEvent::UpsertNode { node: cloned });
    }
    for edge in graph.edges() {
        let mut cloned = edge.clone();
        if let Some(hash) = &mut cloned.content_hash {
            *hash = redact_secrets(hash, extra_secrets);
        }
        events.push(MemoryEvent::AddEdge { edge: cloned });
    }
    Graph::from_events(events)
}

fn run_graph(
    store: &MemoryStore,
    args: &GraphArgs,
    color_allowed: bool,
    extra_secrets: &[String],
) -> Result<String, CmdErr> {
    let graph = store.load().map_err(|err| err.to_string())?;
    let stale = compute_graph_stale(store.project_root(), &graph);
    let redacted_owner = (!extra_secrets.is_empty()).then(|| redact_graph(&graph, extra_secrets));
    let view = redacted_owner.as_ref().unwrap_or(&graph);
    let ansi_color = color_allowed && !args.no_color;

    let rendered = match args.format {
        GraphFormat::Tree => match args.target.as_deref() {
            Some(target) => render_tree(view, target, args.depth, args.history, &stale, ansi_color)
                .map_err(|err| err.to_string())?,
            None => render_overview(view, &stale, ansi_color),
        },
        GraphFormat::Dot => export_dot(
            view,
            args.target.as_deref(),
            args.depth,
            args.history,
            &stale,
        )
        .map_err(|err| err.to_string())?,
        GraphFormat::Mermaid => export_mermaid(
            view,
            args.target.as_deref(),
            args.depth,
            args.history,
            &stale,
        )
        .map_err(|err| err.to_string())?,
        GraphFormat::Json => export_json(
            view,
            args.target.as_deref(),
            args.depth,
            args.history,
            &stale,
        )
        .map_err(|err| err.to_string())?,
    };
    Ok(rendered)
}

fn run_search(
    store: &MemoryStore,
    args: &SearchArgs,
    extra_secrets: &[String],
) -> Result<String, CmdErr> {
    for path in &args.files {
        validate_anchor_path(path).map_err(|err| err.to_string())?;
    }
    let (graph, index) = store.load_indexed().map_err(|err| err.to_string())?;
    let stale = compute_graph_stale(store.project_root(), &graph);
    let hits = search(
        &graph,
        &index,
        &SearchQuery {
            query: args.query.clone(),
            files: args.files.clone(),
            include_history: args.history,
            exclude_ids: BTreeSet::new(),
            max_results: OPERATOR_SEARCH_MAX_RESULTS,
        },
        &stale,
    );
    Ok(format_search_results(&graph, &hits, args.budget, extra_secrets).text)
}

fn run_show(
    store: &MemoryStore,
    args: &ShowArgs,
    extra_secrets: &[String],
) -> Result<String, CmdErr> {
    let graph = store.load().map_err(|err| err.to_string())?;
    let stale = compute_graph_stale(store.project_root(), &graph);
    show_node(&graph, &args.id, args.history, &stale, extra_secrets)
        .map_err(|err| CmdErr::Message(err.to_string()))
}

fn run_neighbors(
    store: &MemoryStore,
    args: &NeighborsArgs,
    extra_secrets: &[String],
) -> Result<String, CmdErr> {
    let graph = store.load().map_err(|err| err.to_string())?;
    let stale = compute_graph_stale(store.project_root(), &graph);
    let entries = neighbors(&graph, &args.id, args.depth, args.history, &stale)
        .map_err(|err| err.to_string())?;
    Ok(format_neighbors(&entries, extra_secrets))
}

fn run_compact(store: &MemoryStore, is_fresh_project: bool) -> Result<String, CmdErr> {
    if is_fresh_project {
        return Ok("compacted 0 nodes, 0 edges (0 shards removed)\n".to_owned());
    }
    if let Err(err) = fs::symlink_metadata(store.memory_dir())
        && err.kind() == io::ErrorKind::NotFound
    {
        return Ok("compacted 0 nodes, 0 edges (0 shards removed)\n".to_owned());
    }
    let stats = store.compact().map_err(|err| err.to_string())?;
    Ok(format!(
        "compacted {} nodes, {} edges ({} shards removed)\n",
        stats.nodes, stats.edges, stats.shards_removed
    ))
}
