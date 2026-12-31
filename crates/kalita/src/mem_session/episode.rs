/*!
 * Episode text assembly (redact-before-truncate), git commit collection,
 * and file anchor hashing for per-turn episodic memory recording.
 */
use super::BaseCommit;
use crate::{mem_broker::truncate_utf8, ui};
use kalita_core::{Stop, sanitize::sanitize_single_line};
use kalita_host::{
    DEFAULT_MAX_ANCHOR_BYTES, GitCommit, GitError, git_commits_since, git_head_commit,
    resolve_and_hash_anchor,
};
use kalita_memory::{
    AnchorInput, MAX_TAG_LEN, MAX_TITLE_LEN, REDACTED, redact_secrets, validate_anchor_path,
};
use std::{collections::BTreeSet, path::Path};

pub(super) const MAX_EPISODE_COMMITS: usize = 16;
const MAX_EPISODE_PROMPT_BYTES: usize = 800;

pub(super) fn collect_new_commits(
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

pub(super) fn collect_episode_file_anchors(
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

pub(super) fn build_episode_text(
    session_id: &str,
    stop: Stop,
    prompt: &str,
    commits: &[GitCommit],
    extra_secrets: &[String],
) -> (String, String, Vec<String>) {
    // Redact secrets BEFORE truncating so secrets straddling byte limits cannot leak
    // plaintext prefixes and short secrets cannot expand past schema caps on write.
    let clean_prompt = redact_secrets(&sanitize_single_line(prompt.trim()), extra_secrets);
    let safe_session_id = redact_secrets(&sanitize_single_line(session_id), extra_secrets);
    let title_raw = if clean_prompt.is_empty() {
        format!("session {safe_session_id} turn")
    } else {
        clean_prompt.clone()
    };
    let title = truncate_redacted(&title_raw, MAX_TITLE_LEN, extra_secrets);
    let body = build_episode_body(
        &safe_session_id,
        stop,
        &clean_prompt,
        commits,
        extra_secrets,
    );
    let sess_tag = redact_secrets(&format!("session:{session_id}"), extra_secrets);
    let tags = vec![
        "episode".to_owned(),
        truncate_redacted(&sess_tag, MAX_TAG_LEN, extra_secrets),
    ];
    (title, body, tags)
}

fn build_episode_body(
    safe_session_id: &str,
    stop: Stop,
    redacted_prompt: &str,
    commits: &[GitCommit],
    extra_secrets: &[String],
) -> String {
    let mut body = format!(
        "session: .kalita/sessions/{safe_session_id}\nstatus: {}\nprompt: {}",
        ui::stop_label(stop),
        truncate_redacted(redacted_prompt, MAX_EPISODE_PROMPT_BYTES, extra_secrets)
    );
    if !commits.is_empty() {
        body.push_str("\ncommits:");
        for commit in commits.iter().take(8) {
            let redacted_sha = redact_secrets(&sanitize_single_line(&commit.sha), extra_secrets);
            let short_sha = truncate_redacted(&redacted_sha, 12, extra_secrets);
            let clean_subj = redact_secrets(&sanitize_single_line(&commit.subject), extra_secrets);
            let subj = truncate_redacted(&clean_subj, 80, extra_secrets);
            body.push('\n');
            body.push_str(&short_sha);
            body.push(' ');
            body.push_str(&subj);
        }
    }
    body
}

fn truncate_redacted(redacted: &str, max_bytes: usize, extra_secrets: &[String]) -> String {
    let mut limit = max_bytes.min(redacted.len());
    loop {
        let mut slice = truncate_utf8(redacted, limit);
        if slice.len() < redacted.len() {
            let redacted_bytes = redacted.as_bytes();
            for prefix_len in (1..REDACTED.len()).rev() {
                if slice.len() >= prefix_len {
                    let start = slice.len() - prefix_len;
                    if redacted_bytes[start..].starts_with(REDACTED.as_bytes()) {
                        slice = &slice[..start];
                        break;
                    }
                }
            }
        }
        let rechecked = redact_secrets(slice, extra_secrets);
        if rechecked.len() <= max_bytes || slice.is_empty() {
            return rechecked;
        }
        limit = slice.len().saturating_sub(1);
    }
}
