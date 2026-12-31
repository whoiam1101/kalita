/*!
 * Unit tests for [`SessionMemory`] episode text redaction-before-truncation
 * and anchor path cap filtering.
 */
use super::*;
use kalita_host::GitCommit;
use kalita_memory::{MAX_ANCHOR_PATH_LEN, MAX_TITLE_LEN};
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

#[test]
fn episode_text_redacts_secrets_straddling_truncation_boundaries_and_fits_title_cap()
-> Result<(), Box<dyn Error>> {
    let tok_80 = ["sk-ant-", "api03-Straddle80SecretXYZ"].concat();
    let tok_256 = ["sk-ant-", "api03-Straddle256SecretXYZ"].concat();
    let tok_800 = ["sk-ant-", "api03-Straddle800SecretXYZ"].concat();

    // (a) Secrets straddling byte 80 (commit subject), byte 256 (title), and byte 800 (body).
    let commit = GitCommit {
        sha: "abcdef1234567890".to_owned(),
        subject: format!("{} {tok_80}", "c".repeat(70)),
        files: Vec::new(),
    };
    let prompt_256 = format!("{} {tok_256}", "p".repeat(245));
    let prompt_800 = format!("{} {tok_800}", "q".repeat(790));

    let (title_256, body_256, _) = build_episode_text(
        "s1",
        Stop::Done,
        &prompt_256,
        std::slice::from_ref(&commit),
        &[],
    );
    assert!(!title_256.contains("sk-ant-"), "title leaked: {title_256}");
    assert!(
        !title_256.contains("Straddle256"),
        "title leaked: {title_256}"
    );
    assert!(title_256.len() <= MAX_TITLE_LEN);
    assert!(!body_256.contains("sk-ant-"), "body leaked: {body_256}");
    assert!(
        !body_256.contains("Straddle80"),
        "commit leaked: {body_256}"
    );

    let (_, body_800, _) = build_episode_text("s1", Stop::Done, &prompt_800, &[], &[]);
    assert!(!body_800.contains("sk-ant-"), "body 800 leaked: {body_800}");
    assert!(
        !body_800.contains("Straddle800"),
        "body 800 leaked: {body_800}"
    );

    // (b) 250-byte prompt with a short secret (`API_KEY=a`) must not expand past
    // `MAX_TITLE_LEN` (256) after redaction and must record cleanly into `MemoryStore`.
    let prompt_short_secret = format!("{} API_KEY=a", "x".repeat(240));
    assert_eq!(prompt_short_secret.len(), 250);
    let (title, body, tags) =
        build_episode_text("s_short", Stop::Done, &prompt_short_secret, &[], &[]);
    assert!(title.len() <= MAX_TITLE_LEN, "title len={}", title.len());
    assert!(!title.contains("API_KEY=a"), "secret leaked: {title}");

    let dir = TempDir::new()?;
    let store = MemoryStore::new(dir.path());
    let ep = store.record_episode(
        "s_short.jsonl",
        EpisodeInput {
            id: None,
            title,
            body,
            tags,
            files: Vec::new(),
            commits: Vec::new(),
            produced_node_ids: Vec::new(),
            now_ms: 100,
        },
        &[],
    )?;
    assert!(ep.title.len() <= MAX_TITLE_LEN);
    assert!(!ep.title.contains("API_KEY=a"));
    assert!(ep.body.contains("API_KEY=[REDACTED]"));
    Ok(())
}

#[test]
fn episode_text_truncates_multibyte_utf8_and_boundary_secrets_without_panicking()
-> Result<(), Box<dyn Error>> {
    let secret = ["sk-ant-", "api03-Utf8BoundarySecret99"].concat();

    // Plain multi-byte UTF-8 (2-byte Cyrillic, 3-byte CJK, 4-byte emoji) exceeding
    // 80-byte commit subject, 256-byte title, and 800-byte body prompt caps.
    for (ch, commit_reps, title_reps, body_reps) in [
        ("ж", 45, 130, 420),
        ("漢", 30, 90, 280),
        ("🦀", 25, 70, 210),
    ] {
        let plain_commit = GitCommit {
            sha: "abcdef1234567890".to_owned(),
            subject: ch.repeat(commit_reps),
            files: Vec::new(),
        };
        let plain_prompt = ch.repeat(body_reps);
        let (title, body, tags) = build_episode_text(
            "s_utf8",
            Stop::Done,
            &plain_prompt,
            std::slice::from_ref(&plain_commit),
            &[],
        );
        assert!(title.len() <= MAX_TITLE_LEN);
        assert_ne!(title, "");
        assert!(body.contains("commits:"));
        assert_eq!(tags.len(), 2);

        // Same multi-byte characters combined with a boundary-straddling secret.
        let secret_commit = GitCommit {
            sha: "abcdef1234567890".to_owned(),
            subject: format!("{} {secret}", ch.repeat(commit_reps.min(20))),
            files: Vec::new(),
        };
        let secret_title_prompt = format!(
            "{} {secret} {}",
            ch.repeat(title_reps / 2),
            ch.repeat(title_reps / 2)
        );
        let secret_body_prompt = format!("{} {secret}", ch.repeat(body_reps - 10));

        let (t2, b2, _) = build_episode_text(
            "s_utf8",
            Stop::Done,
            &secret_title_prompt,
            std::slice::from_ref(&secret_commit),
            &[],
        );
        assert!(t2.len() <= MAX_TITLE_LEN);
        assert!(!t2.contains("sk-ant-"));
        assert!(!t2.contains("Utf8BoundarySecret99"));
        assert!(!b2.contains("sk-ant-"));
        assert!(!b2.contains("Utf8BoundarySecret99"));

        let (t3, b3, _) = build_episode_text("s_utf8", Stop::Done, &secret_body_prompt, &[], &[]);
        assert!(t3.len() <= MAX_TITLE_LEN);
        assert!(!t3.contains("sk-ant-"));
        assert!(!b3.contains("sk-ant-"));
        assert!(!b3.contains("Utf8BoundarySecret99"));
    }

    // Also test a secret directly straddling byte 256 after multi-byte Cyrillic prefix.
    let cyrillic_boundary = format!("{} API_KEY=a", "ж".repeat(121)); // 242 + 10 = 252 bytes -> expands to 261
    let (title, body, tags) = build_episode_text("s_cyr", Stop::Done, &cyrillic_boundary, &[], &[]);
    assert!(title.len() <= MAX_TITLE_LEN);
    assert!(!title.contains("API_KEY=a"));
    assert!(body.contains("API_KEY=[REDACTED]"));

    let dir = TempDir::new()?;
    let ep = MemoryStore::new(dir.path()).record_episode(
        "s_cyr.jsonl",
        EpisodeInput {
            id: None,
            title,
            body,
            tags,
            files: Vec::new(),
            commits: Vec::new(),
            produced_node_ids: Vec::new(),
            now_ms: 200,
        },
        &[],
    )?;
    assert!(ep.title.len() <= MAX_TITLE_LEN);
    assert!(!ep.title.contains("API_KEY=a"));
    Ok(())
}
