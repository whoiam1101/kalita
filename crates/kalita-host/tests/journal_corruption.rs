/*!
 * Integration tests for `kalita_host::journal` corruption detection: exact
 * 1-based line numbers and reasons, raw-bytes tampering (whitespace, CRLF,
 * envelope key reordering, extra envelope fields, numeric/escape rewrites),
 * deep JSON recursion safety, and never truncating corrupt lines before a torn
 * tail.
 */
use kalita_core::{Json, Record, Session, VERSION};
use kalita_host::{Journal, JournalError, SessionLayout};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{error::Error, fs};
use tempfile::tempdir;

type TestResult = Result<(), Box<dyn Error>>;

fn sample_open() -> Record {
    Record::Open(Session {
        version: VERSION,
        format: "anthropic".to_owned(),
        model: "claude-test".to_owned(),
        root: "/tmp/proj".to_owned(),
        system: "sys".to_owned(),
        tool: json!({"z": 1, "a": 2}),
        parent: None,
    })
}

fn sha256_batch(prev: &str, raw_records: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(prev.as_bytes());
    hasher.update([0u8]);
    hasher.update(raw_records.as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn make_two_line_journal(
    name: &str,
) -> Result<(tempfile::TempDir, SessionLayout, Vec<String>), Box<dyn Error>> {
    let dir = tempdir()?;
    let layout = SessionLayout::prepare(dir.path(), name)?;
    let mut opened = Journal::open(&layout)?;
    opened.journal.append(&[sample_open()])?;
    opened.journal.append(&[Record::User {
        text: "original".to_owned(),
        item: json!({"role": "user", "content": "original", "n": 0.1_f64}),
        human: true,
        at: 100,
    }])?;
    drop(opened);
    let lines = fs::read_to_string(layout.journal_path())?
        .lines()
        .map(ToOwned::to_owned)
        .collect();
    Ok((dir, layout, lines))
}

fn assert_corrupt_line(
    layout: &SessionLayout,
    expected_line: usize,
    reason_substr: &str,
) -> TestResult {
    let err = Journal::open(layout).err().ok_or("expected Corrupt")?;
    assert!(
        matches!(
            err,
            JournalError::Corrupt { line, ref reason }
                if line == expected_line && reason.contains(reason_substr)
        ),
        "expected Corrupt at line {expected_line} containing {reason_substr:?}, got {err}"
    );
    Ok(())
}

#[test]
fn corruption_checksum_chain_and_empty_records_report_exact_line() -> TestResult {
    // 1. Modified payload (checksum mismatch) on line 2.
    let (_d1, layout, mut lines) = make_two_line_journal("c_checksum")?;
    lines[1] = lines[1].replace("original", "tampered");
    let corrupted = format!("{}\n{}\n", lines[0], lines[1]);
    fs::write(layout.journal_path(), &corrupted)?;
    assert_corrupt_line(&layout, 2, "checksum mismatch")?;
    assert_eq!(fs::read_to_string(layout.journal_path())?, corrupted);

    // 2. Broken prev hash link on line 2 (even with self-consistent hash).
    let (_d2, layout, lines) = make_two_line_journal("c_prev")?;
    let wrong_prev = "f".repeat(64);
    let recs_json = serde_json::to_string(&[Record::Cancel])?;
    let forged_hash = sha256_batch(&wrong_prev, &recs_json);
    let bad = format!(r#"{{"prev":"{wrong_prev}","hash":"{forged_hash}","records":{recs_json}}}"#);
    fs::write(layout.journal_path(), format!("{}\n{bad}\n", lines[0]))?;
    assert_corrupt_line(&layout, 2, "prev hash mismatch")?;

    // 3. Empty records array (even with valid prev & valid hash) on line 2.
    let (_d3, layout, lines) = make_two_line_journal("c_empty_records")?;
    let line1_val: Json = serde_json::from_str(&lines[0])?;
    let line1_hash = line1_val["hash"].as_str().ok_or("missing hash")?;
    let empty_hash = sha256_batch(line1_hash, "[]");
    let empty_line = format!(r#"{{"prev":"{line1_hash}","hash":"{empty_hash}","records":[]}}"#);
    fs::write(
        layout.journal_path(),
        format!("{}\n{empty_line}\n", lines[0]),
    )?;
    assert_corrupt_line(&layout, 2, "empty records array")?;
    Ok(())
}

#[test]
fn corruption_raw_byte_tampering_and_framing_variants_are_rejected() -> TestResult {
    // 1. Whitespace inserted inside raw records JSON changes the raw hash.
    let (_d1, layout, mut lines) = make_two_line_journal("c_ws")?;
    lines[1] = lines[1].replacen(r#""records":["#, r#""records":[ "#, 1);
    fs::write(
        layout.journal_path(),
        format!("{}\n{}\n", lines[0], lines[1]),
    )?;
    assert_corrupt_line(&layout, 2, "checksum mismatch")?;

    // 2. CRLF line ending fails framing check.
    let (_d2, layout, lines) = make_two_line_journal("c_crlf")?;
    fs::write(
        layout.journal_path(),
        format!("{}\r\n{}\n", lines[0], lines[1]),
    )?;
    assert_corrupt_line(&layout, 1, "closing envelope brace")?;

    // 3. Reordered envelope keys (hash before prev) rejected.
    let (_d3, layout, lines) = make_two_line_journal("c_reorder")?;
    let first_batch: Json = serde_json::from_str(&lines[0])?;
    let prev = first_batch["prev"].as_str().ok_or("missing prev")?;
    let hash = first_batch["hash"].as_str().ok_or("missing hash")?;
    let recs = serde_json::to_string(&first_batch["records"])?;
    let reordered = format!(r#"{{"hash":"{hash}","prev":"{prev}","records":{recs}}}"#);
    fs::write(layout.journal_path(), format!("{reordered}\n"))?;
    assert_corrupt_line(&layout, 1, "envelope prefix")?;

    // 4. Extra envelope field after records array rejected.
    let (_d4, layout, mut lines) = make_two_line_journal("c_extra")?;
    lines[1] = format!(
        "{},\"extra\":1}}",
        lines[1].strip_suffix('}').ok_or("missing brace")?
    );
    fs::write(
        layout.journal_path(),
        format!("{}\n{}\n", lines[0], lines[1]),
    )?;
    assert_corrupt_line(&layout, 2, "records field")?;

    // 5. Numeric spelling rewrite (`0.1` -> `0.10`) rejected by raw-byte checksum.
    let (_d5, layout, mut lines) = make_two_line_journal("c_num_spell")?;
    lines[1] = lines[1].replacen("0.1", "0.10", 1);
    fs::write(
        layout.journal_path(),
        format!("{}\n{}\n", lines[0], lines[1]),
    )?;
    assert_corrupt_line(&layout, 2, "checksum mismatch")?;

    // 6. Unicode escape rewrite (`original` -> `\u006friginal`) rejected by raw-byte checksum.
    let (_d6, layout, mut lines) = make_two_line_journal("c_escape")?;
    lines[1] = lines[1].replacen("original", r"\u006friginal", 1);
    fs::write(
        layout.journal_path(),
        format!("{}\n{}\n", lines[0], lines[1]),
    )?;
    assert_corrupt_line(&layout, 2, "checksum mismatch")?;
    Ok(())
}

#[test]
fn corruption_structural_deep_json_and_before_torn_tail_never_truncate() -> TestResult {
    // 1. Invalid JSON on line 3.
    let (_d1, layout, lines) = make_two_line_journal("c_json")?;
    fs::write(
        layout.journal_path(),
        format!("{}\n{}\n{{not-json\n", lines[0], lines[1]),
    )?;
    assert_corrupt_line(&layout, 3, "envelope prefix")?;

    // 2. Empty line in middle (line 2).
    let (_d2, layout, lines) = make_two_line_journal("c_empty_line")?;
    fs::write(
        layout.journal_path(),
        format!("{}\n\n{}\n", lines[0], lines[1]),
    )?;
    assert_corrupt_line(&layout, 2, "empty line")?;

    // 3. Invalid UTF-8 on line 2.
    let (_d3, layout, lines) = make_two_line_journal("c_utf8")?;
    let mut bytes = format!("{}\n", lines[0]).into_bytes();
    bytes.extend_from_slice(&[0xff, 0xfe, b'\n']);
    fs::write(layout.journal_path(), &bytes)?;
    assert_corrupt_line(&layout, 2, "invalid UTF-8")?;

    // 4. 10,000-deep nested JSON line WITH valid prev & valid checksum returns Corrupt without stack overflow.
    let (_d4, layout, lines) = make_two_line_journal("c_deep")?;
    let first_batch: Json = serde_json::from_str(&lines[0])?;
    let line1_hash = first_batch["hash"].as_str().ok_or("missing hash")?;
    let deep_records = format!("{}{}", "[".repeat(10_000), "]".repeat(10_000));
    let deep_hash = sha256_batch(line1_hash, &deep_records);
    let deep_line =
        format!(r#"{{"prev":"{line1_hash}","hash":"{deep_hash}","records":{deep_records}}}"#);
    fs::write(
        layout.journal_path(),
        format!("{}\n{deep_line}\n", lines[0]),
    )?;
    assert_corrupt_line(&layout, 2, "invalid JSON")?;

    // 5. Corrupt newline-terminated line 2 followed by a torn tail on line 3:
    // MUST report line 2 corrupt and MUST NOT truncate the file.
    let (_d5, layout, lines) = make_two_line_journal("c_before_torn")?;
    let payload = format!("{}\nbroken-line-2\n{{\"torn\":", lines[0]);
    fs::write(layout.journal_path(), &payload)?;
    assert_corrupt_line(&layout, 2, "envelope prefix")?;
    assert_eq!(fs::read_to_string(layout.journal_path())?, payload);
    Ok(())
}
