/*!
 * Unit tests for `kalita mem` and `kalita-mem` argument parsing, including
 * semantic-only kind enforcement, `--edge` restrictions, option-value `--help`
 * handling, unknown subcommand rejection, and `show`/`neighbors` edge cases.
 */
use super::*;

#[test]
fn parses_mem_client_subcommands_and_rejects_cwd() -> Result<(), CliError> {
    assert_eq!(parse_mem_client_args(["--help"])?, MemClientCommand::Help);
    assert_eq!(
        parse_mem_client_args(["search", "-h"])?,
        MemClientCommand::Help
    );
    assert!(parse_mem_client_args(["search", "q", "--cwd", "/tmp"]).is_err());

    let s = parse_mem_client_args([
        "search",
        "lock",
        "order",
        "--file",
        "src/lib.rs",
        "--budget=300",
        "--history",
    ])?;
    assert_eq!(
        s,
        MemClientCommand::Search(SearchArgs {
            query: "lock order".to_owned(),
            files: vec!["src/lib.rs".to_owned()],
            budget: 300,
            history: true,
            cwd: None,
        })
    );

    let show = parse_mem_client_args(["show", "dec-1", "--history"])?;
    assert_eq!(
        show,
        MemClientCommand::Show(ShowArgs {
            id: "dec-1".to_owned(),
            history: true,
            cwd: None,
        })
    );

    let nbrs = parse_mem_client_args(["neighbors", "dec-1", "--depth=3", "--history"])?;
    assert_eq!(
        nbrs,
        MemClientCommand::Neighbors(NeighborsArgs {
            id: "dec-1".to_owned(),
            depth: 3,
            history: true,
            cwd: None,
        })
    );

    let a = parse_mem_client_args([
        "add",
        "--kind",
        "decision",
        "--title=use flock",
        "--body",
        "serialize writes",
        "--tag",
        "wal",
        "--file",
        "src/lib.rs",
        "--edge",
        "relates_to:dec-1",
    ])?;
    assert!(matches!(a, MemClientCommand::Add(ref x) if x.edges.len() == 1));

    let l = parse_mem_client_args([
        "link",
        "--from",
        "dec-1",
        "--rel",
        "anchored_to",
        "--to",
        "src/lib.rs",
    ])?;
    assert!(matches!(
        l,
        MemClientCommand::Link(ref x) if x.rel == EdgeKind::AnchoredTo
    ));

    let sup = parse_mem_client_args([
        "supersede",
        "dec-1",
        "--kind",
        "decision",
        "--title",
        "v2",
        "--file",
        "src/lib.rs",
    ])?;
    assert!(matches!(
        sup,
        MemClientCommand::Supersede(ref x) if x.old_id == "dec-1"
    ));
    Ok(())
}

#[test]
fn parses_operator_mem_graph_and_compact() -> Result<(), CliError> {
    let g = parse_mem_cmd(&[
        OsString::from("graph"),
        OsString::from("src/lib.rs"),
        OsString::from("--depth=3"),
        OsString::from("--format"),
        OsString::from("json"),
        OsString::from("--no-color"),
        OsString::from("--history"),
        OsString::from("--cwd=/tmp/repo"),
    ])?;
    assert_eq!(
        g,
        Command::Mem(MemCommand::Graph(GraphArgs {
            target: Some("src/lib.rs".to_owned()),
            depth: 3,
            history: true,
            format: GraphFormat::Json,
            no_color: true,
            cwd: Some(PathBuf::from("/tmp/repo")),
        }))
    );
    assert!(matches!(
        parse_mem_cmd(&[OsString::from("compact")])?,
        Command::Mem(MemCommand::Compact(_))
    ));
    assert_eq!(
        parse_mem_cmd(&[OsString::from("compact"), OsString::from("--help")])?,
        Command::Help(HelpTopic::Mem)
    );
    assert!(parse_mem_cmd(&[]).is_err());
    assert!(parse_mem_cmd(&[OsString::from("bogus")]).is_err());
    Ok(())
}

#[test]
fn enforces_semantic_kinds_edge_restrictions_and_help_value_precedence() -> Result<(), CliError> {
    // Unknown subcommand with `--help` must still error instead of printing help.
    assert!(parse_mem_cmd(&[OsString::from("bogus"), OsString::from("--help")]).is_err());
    assert!(parse_mem_client_args(["bogus", "--help"]).is_err());

    // `--help` and `-h` passed as option values must NOT trigger Help.
    let add_help_vals = parse_mem_client_args([
        "add", "--kind", "decision", "--title", "--help", "--body", "-h", "--file", "-h",
    ])?;
    assert!(matches!(
        add_help_vals,
        MemClientCommand::Add(ref a) if a.title == "--help" && a.body == "-h" && a.files == ["-h"]
    ));

    // `--depth -h` must fail integer parsing instead of triggering Help.
    assert!(parse_mem_client_args(["neighbors", "dec-1", "--depth", "-h"]).is_err());

    // Host-managed kinds are rejected for `add` and `supersede`.
    for bad_kind in ["episode", "file", "commit"] {
        assert!(parse_mem_client_args(["add", "--kind", bad_kind, "--title", "x"]).is_err());
        assert!(
            parse_mem_client_args(["supersede", "dec-1", "--kind", bad_kind, "--title", "x"])
                .is_err()
        );
    }

    // `anchored_to` and `produced_in` are rejected in `--edge`.
    for bad_edge in ["anchored_to:file:123", "produced_in:ep-123"] {
        assert!(
            parse_mem_client_args([
                "add", "--kind", "decision", "--title", "x", "--edge", bad_edge
            ])
            .is_err()
        );
    }

    // Missing/invalid args on `show`, `neighbors`, `search`, `graph`.
    assert!(parse_mem_client_args(["show"]).is_err());
    assert!(parse_mem_client_args(["show", "a", "b"]).is_err());
    assert!(parse_mem_client_args(["neighbors"]).is_err());
    assert!(parse_mem_client_args(["neighbors", "a", "--depth", "0"]).is_err());
    assert!(parse_mem_client_args(["search"]).is_err());
    assert!(parse_mem_client_args(["search", "q", "--budget", "0"]).is_err());
    assert!(parse_mem_cmd(&[OsString::from("graph"), OsString::from("--format=xml")]).is_err());
    Ok(())
}
