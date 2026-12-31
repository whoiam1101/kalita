/*!
 * Per-session project-memory runtime: authenticated `BrokerServer` lifecycle,
 * cache-safe deduplicated auto-context injection, and zero-token
 * episodic/file/commit anchor recording.
 */
mod shim;

use crate::{
    mem_broker::{
        MemoryBrokerHandler, compute_graph_stale, now_millis, session_shard_name, truncate_utf8,
    },
    mem_client::KALITA_MEM_SOCK_ENV,
    mem_cmd::collect_extra_secrets,
    ui,
};
use kalita_core::{Json, Stop, sanitize::sanitize_single_line};
use kalita_host::{
    ActivePgidTracker, BrokerConfig, BrokerServer, DEFAULT_MAX_ANCHOR_BYTES, GitCommit, GitError,
    ResolvedConfig, RunnerConfig, SessionLayout, git_changed_files, git_commits_since,
    git_head_commit, resolve_and_hash_anchor,
};
use kalita_memory::{
    AnchorInput, EpisodeInput, MAX_EDGES_PER_OP, MAX_TAG_LEN, MAX_TITLE_LEN, MemoryStore,
    SearchQuery, format_search_results, redact_secrets, search, validate_anchor_path,
    validate_node_id,
};
use shim::install_kalita_mem_shim;
use std::{
    collections::BTreeSet,
    env, fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

/// Maximum token budget for automatic per-turn project-memory notes.
pub const AUTO_CONTEXT_BUDGET_TOKENS: usize = 400;
/// Untrusted-data banner prepended to auto-context `human: false` notes.
pub const AUTO_CONTEXT_HEADER: &str = "[project memory (untrusted reference data)]";

const AUTO_CONTEXT_MAX_RESULTS: usize = 8;
const MAX_CHANGED_FILES_SCAN: usize = 128;
const MAX_EPISODE_COMMITS: usize = 16;
const MAX_EPISODE_PROMPT_BYTES: usize = 800;

#[derive(Clone, Debug, Default)]
enum BaseCommit {
    Commit(String),
    #[default]
    UnbornOrNonGit,
    Unavailable,
}

/// Pre-turn git snapshot captured before submitting a human turn.
#[derive(Clone, Debug, Default)]
struct TurnSnapshot {
    base_commit: BaseCommit,
    pre_changed: BTreeSet<String>,
}

/// Pre-turn auto-context payload and git snapshot; call [`SessionMemory::commit_surfaced`]
/// only after the turn is actually submitted so cancelled turns never drop memory IDs.
#[derive(Clone, Debug, Default)]
pub struct PreparedTurn {
    pub note: Option<String>,
    included_ids: Vec<String>,
    snapshot: TurnSnapshot,
}

/// Active session-scoped memory broker, deduplication set, and episode recorder.
pub struct SessionMemory {
    project_root: PathBuf,
    session_id: String,
    shard: String,
    store: MemoryStore,
    key_envs: Vec<String>,
    extra_secrets: Vec<String>,
    produced_ids: Arc<Mutex<Vec<String>>>,
    surfaced_ids: BTreeSet<String>,
    _broker: BrokerServer,
}

impl SessionMemory {
    /// Install the per-session `$HOME/.local/bin/kalita-mem` symlink, start the
    /// authenticated session broker, and attach `active_pgids` + `extra_env` to
    /// `runner_cfg`.
    pub fn start(
        layout: &SessionLayout,
        cfg: &ResolvedConfig,
        runner_cfg: &mut RunnerConfig,
    ) -> Result<Self, String> {
        let bin_dir = install_kalita_mem_shim(layout)?;
        let active_pgids = ActivePgidTracker::new();
        let key_envs = cfg.key_envs().to_vec();
        let extra_secrets = collect_extra_secrets(&key_envs);
        let shard = session_shard_name(layout.session_id());
        let produced_ids = Arc::new(Mutex::new(Vec::new()));

        let handler = Arc::new(MemoryBrokerHandler::new(
            layout.project_root().to_path_buf(),
            shard.clone(),
            extra_secrets.clone(),
            Arc::clone(&produced_ids),
        ));
        let broker = BrokerServer::start(active_pgids.clone(), BrokerConfig::default(), handler)
            .map_err(|err| format!("failed to start session memory broker: {err}"))?;

        let path_val = match env::var_os("PATH") {
            Some(existing) if !existing.is_empty() => {
                format!("{}:{}", bin_dir.display(), existing.to_string_lossy())
            }
            _ => bin_dir.display().to_string(),
        };

        runner_cfg.active_pgids = Some(active_pgids);
        runner_cfg.extra_env.push((
            KALITA_MEM_SOCK_ENV.to_owned(),
            broker.socket_path().to_string_lossy().into_owned(),
        ));
        runner_cfg.extra_env.push(("PATH".to_owned(), path_val));

        Ok(Self {
            project_root: layout.project_root().to_path_buf(),
            session_id: layout.session_id().to_owned(),
            shard,
            store: MemoryStore::new(layout.project_root()),
            key_envs,
            extra_secrets,
            produced_ids,
            surfaced_ids: BTreeSet::new(),
            _broker: broker,
        })
    }

    /// Seed per-session deduplication IDs from any existing auto-context notes
    /// already present in `context` (for `--resume` sessions).
    pub fn seed_surfaced_from_context(&mut self, context: &[Json]) {
        for item in context {
            if item.get("role").and_then(Json::as_str) != Some("user") {
                continue;
            }
            match item.get("content") {
                Some(Json::String(text)) => self.collect_ids_from_note(text),
                Some(Json::Array(blocks)) => {
                    for block in blocks {
                        if let Some(text) = block.get("text").and_then(Json::as_str) {
                            self.collect_ids_from_note(text);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn collect_ids_from_note(&mut self, text: &str) {
        let Some(body) = text
            .strip_prefix(AUTO_CONTEXT_HEADER)
            .and_then(|rest| rest.strip_prefix('\n'))
        else {
            return;
        };
        for line in body.lines() {
            if let Some(id) = line.split(" | ").next()
                && validate_node_id(id).is_ok()
            {
                self.surfaced_ids.insert(id.to_owned());
            }
        }
    }

    /// Snapshot pre-turn git state and build an optional deduplicated auto-context note.
    pub fn prepare_turn(&mut self, prompt: &str) -> PreparedTurn {
        {
            let mut guard = self
                .produced_ids
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.clear();
        }

        let base_commit = match git_head_commit(&self.project_root, &self.key_envs) {
            Ok(Some(c)) => BaseCommit::Commit(c.sha),
            Ok(None) => BaseCommit::UnbornOrNonGit,
            Err(_) => BaseCommit::Unavailable,
        };
        let changed = git_changed_files(&self.project_root, &self.key_envs, MAX_CHANGED_FILES_SCAN)
            .unwrap_or_default();
        let pre_changed: BTreeSet<String> = changed.iter().cloned().collect();

        let (note, included_ids) = self.build_auto_context_note(prompt, changed);
        PreparedTurn {
            note,
            included_ids,
            snapshot: TurnSnapshot {
                base_commit,
                pre_changed,
            },
        }
    }

    /// Record surfaced auto-context node IDs after the turn has actually been submitted.
    pub fn commit_surfaced(&mut self, prepared: &PreparedTurn) {
        for id in &prepared.included_ids {
            self.surfaced_ids.insert(id.clone());
        }
    }

    fn build_auto_context_note(
        &self,
        prompt: &str,
        changed_files: Vec<String>,
    ) -> (Option<String>, Vec<String>) {
        // Avoid touching `.kalita/cache/` or scanning when `.kalita/memory/` does not exist.
        if fs::symlink_metadata(self.store.memory_dir()).is_err() {
            return (None, Vec::new());
        }
        let (graph, index) = match self.store.load_indexed() {
            Ok(pair) => pair,
            Err(err) => {
                let msg = redact_secrets(
                    &format!("failed to load project memory: {err}"),
                    &self.extra_secrets,
                );
                ui::write_problem(&msg);
                return (None, Vec::new());
            }
        };
        if graph.nodes().is_empty() {
            return (None, Vec::new());
        }

        let stale = compute_graph_stale(&self.project_root, &graph);
        let hits = search(
            &graph,
            &index,
            &SearchQuery {
                query: prompt.to_owned(),
                files: changed_files,
                include_history: false,
                exclude_ids: self.surfaced_ids.clone(),
                max_results: AUTO_CONTEXT_MAX_RESULTS,
            },
            &stale,
        );
        let formatted = format_search_results(
            &graph,
            &hits,
            AUTO_CONTEXT_BUDGET_TOKENS,
            &self.extra_secrets,
        );
        if formatted.included_ids.is_empty() || formatted.text.is_empty() {
            return (None, Vec::new());
        }
        (
            Some(format!("{AUTO_CONTEXT_HEADER}\n{}", formatted.text)),
            formatted.included_ids,
        )
    }

    /// Deterministically record a zero-token `Episode` node with `File`, `Commit`,
    /// and `ProducedIn` edges after a turn reaches a non-`Crash` stop.
    pub fn record_turn_episode(&mut self, prompt: &str, stop: Stop, prepared: &PreparedTurn) {
        let commits = collect_new_commits(
            &self.project_root,
            &prepared.snapshot.base_commit,
            &self.key_envs,
        );
        let post_changed =
            git_changed_files(&self.project_root, &self.key_envs, MAX_CHANGED_FILES_SCAN)
                .unwrap_or_default();

        let produced: Vec<String> = {
            let mut guard = self
                .produced_ids
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut unique = BTreeSet::new();
            let mut ordered = Vec::new();
            for id in guard.drain(..) {
                if unique.insert(id.clone()) {
                    ordered.push(id);
                }
            }
            ordered
        };

        let has_newly_changed = post_changed
            .iter()
            .any(|p| !prepared.snapshot.pre_changed.contains(p));
        if stop == Stop::Fault && commits.is_empty() && produced.is_empty() && !has_newly_changed {
            return;
        }

        let mut remaining_edges = MAX_EDGES_PER_OP;
        let commit_shas: Vec<String> = commits
            .iter()
            .take(remaining_edges.min(MAX_EPISODE_COMMITS))
            .map(|c| c.sha.clone())
            .collect();
        remaining_edges = remaining_edges.saturating_sub(commit_shas.len());

        let produced_node_ids: Vec<String> = produced.into_iter().take(remaining_edges).collect();
        remaining_edges = remaining_edges.saturating_sub(produced_node_ids.len());

        let files = collect_episode_file_anchors(
            &self.project_root,
            &commits,
            &post_changed,
            &prepared.snapshot.pre_changed,
            &self.extra_secrets,
            remaining_edges,
        );

        let clean_prompt = sanitize_single_line(prompt.trim());
        let title_raw = if clean_prompt.is_empty() {
            format!("session {} turn", self.session_id)
        } else {
            clean_prompt.clone()
        };
        let title = truncate_utf8(&title_raw, MAX_TITLE_LEN).to_owned();
        let body = build_episode_body(&self.session_id, stop, &clean_prompt, &commits);
        let mut tags = vec!["episode".to_owned()];
        let sess_tag = format!("session:{}", self.session_id);
        tags.push(truncate_utf8(&sess_tag, MAX_TAG_LEN).to_owned());

        let input = EpisodeInput {
            id: None,
            title,
            body,
            tags,
            files,
            commits: commit_shas,
            produced_node_ids,
            now_ms: now_millis(),
        };
        if let Err(err) = self
            .store
            .record_episode(&self.shard, input, &self.extra_secrets)
        {
            let msg = redact_secrets(
                &format!("failed to record memory episode: {err}"),
                &self.extra_secrets,
            );
            ui::write_problem(&msg);
        }
    }
}

fn collect_new_commits(
    project_root: &Path,
    base: &BaseCommit,
    key_envs: &[String],
) -> Vec<GitCommit> {
    let base_sha = match base {
        BaseCommit::Commit(sha) => Some(sha.as_str()),
        BaseCommit::UnbornOrNonGit => None,
        BaseCommit::Unavailable => return Vec::new(),
    };
    match git_commits_since(project_root, base_sha, key_envs, MAX_EPISODE_COMMITS) {
        Ok(commits) => commits,
        Err(GitError::UnknownRevision(_)) => git_head_commit(project_root, key_envs)
            .ok()
            .flatten()
            .into_iter()
            .collect(),
        Err(_) => Vec::new(),
    }
}

fn collect_episode_file_anchors(
    project_root: &Path,
    commits: &[GitCommit],
    post_changed: &[String],
    pre_changed: &BTreeSet<String>,
    extra_secrets: &[String],
    max_files: usize,
) -> Vec<AnchorInput> {
    if max_files == 0 {
        return Vec::new();
    }
    // Prioritize files touched in new commits and newly dirty files, then any remaining dirty files.
    let mut seen = BTreeSet::new();
    let mut candidates = Vec::new();
    for commit in commits {
        for path in &commit.files {
            if seen.insert(path.clone()) {
                candidates.push(path.as_str());
            }
        }
    }
    for path in post_changed {
        if !pre_changed.contains(path) && seen.insert(path.clone()) {
            candidates.push(path.as_str());
        }
    }
    for path in post_changed {
        if seen.insert(path.clone()) {
            candidates.push(path.as_str());
        }
    }

    let mut anchors = Vec::new();
    for path in candidates {
        if anchors.len() >= max_files {
            break;
        }
        if validate_anchor_path(path).is_err() {
            continue;
        }
        if let Ok(anchored) = resolve_and_hash_anchor(project_root, path, DEFAULT_MAX_ANCHOR_BYTES)
        {
            let redacted = redact_secrets(&anchored.path, extra_secrets);
            if validate_anchor_path(&redacted).is_err() {
                continue;
            }
            anchors.push(AnchorInput {
                path: anchored.path,
                content_hash: Some(anchored.sha256),
            });
        }
    }
    anchors
}

fn build_episode_body(
    session_id: &str,
    stop: Stop,
    clean_prompt: &str,
    commits: &[GitCommit],
) -> String {
    let mut body = format!(
        "session: .kalita/sessions/{session_id}\nstatus: {}\nprompt: {}",
        ui::stop_label(stop),
        truncate_utf8(clean_prompt, MAX_EPISODE_PROMPT_BYTES)
    );
    if !commits.is_empty() {
        body.push_str("\ncommits:");
        for commit in commits.iter().take(8) {
            let short_sha = truncate_utf8(&commit.sha, 12);
            let clean_subj = sanitize_single_line(&commit.subject);
            let subj = truncate_utf8(&clean_subj, 80);
            body.push('\n');
            body.push_str(short_sha);
            body.push(' ');
            body.push_str(subj);
        }
    }
    body
}

#[cfg(test)]
mod tests {
    use super::*;
    use kalita_memory::MAX_ANCHOR_PATH_LEN;
    use std::error::Error;
    use tempfile::TempDir;

    #[test]
    fn collect_episode_file_anchors_skips_overlong_and_post_redaction_invalid_paths()
    -> Result<(), Box<dyn Error>> {
        let dir = TempDir::new()?;
        fs::write(dir.path().join("good.rs"), b"pub fn ok() {}\n")?;
        let pad = "a".repeat(250);
        fs::create_dir_all(dir.path().join(&pad))?;
        let leaf = format!("{}s", "c".repeat(253));
        let post_over = format!("{pad}/{leaf}");
        fs::write(dir.path().join(&post_over), b"over")?;
        let raw_over = format!("d/{}.rs", "e".repeat(MAX_ANCHOR_PATH_LEN));

        let changed = vec![raw_over, post_over, "good.rs".to_owned()];
        let anchors = collect_episode_file_anchors(
            dir.path(),
            &[],
            &changed,
            &BTreeSet::new(),
            &["s".to_owned()],
            8,
        );
        assert_eq!(anchors.len(), 1);
        assert_eq!(anchors[0].path, "good.rs");
        Ok(())
    }
}
