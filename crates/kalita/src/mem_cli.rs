/*!
 * Pure, deterministic CLI argument types, help text, and top-level dispatch
 * for `kalita mem` (operator commands) and `kalita-mem` (multicall broker
 * client CLI invoked from `bash`).
 */
mod parse;
#[cfg(test)]
mod tests;

use crate::cli::{CliError, Command, HelpTopic, strip_os_prefix};
use kalita_memory::{EdgeKind, NodeKind};
use parse::{
    Parsed, non_empty, parse_add, parse_dir, parse_link, parse_neighbors, parse_positive_usize,
    parse_search, parse_show, parse_supersede, req_utf8, take_opt_val, try_take_cwd,
};
use std::{ffi::OsString, path::PathBuf};

/// Default token budget for `search` when `--budget` is omitted.
pub const DEFAULT_SEARCH_BUDGET: usize = 1200;
/// Default traversal depth for `neighbors` and `graph <target>`.
pub const DEFAULT_DEPTH: usize = 2;

/// Output format for `kalita mem graph`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GraphFormat {
    #[default]
    Tree,
    Dot,
    Mermaid,
    Json,
}

/// Parsed arguments for `kalita mem graph`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GraphArgs {
    pub target: Option<String>,
    pub depth: usize,
    pub history: bool,
    pub format: GraphFormat,
    pub no_color: bool,
    pub cwd: Option<PathBuf>,
}

/// Parsed arguments for `search` (`kalita mem search` / `kalita-mem search`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchArgs {
    pub query: String,
    pub files: Vec<String>,
    pub budget: usize,
    pub history: bool,
    pub cwd: Option<PathBuf>,
}

/// Parsed arguments for `show` (`kalita mem show` / `kalita-mem show`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShowArgs {
    pub id: String,
    pub history: bool,
    pub cwd: Option<PathBuf>,
}

/// Parsed arguments for `neighbors` (`kalita mem neighbors` / `kalita-mem neighbors`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NeighborsArgs {
    pub id: String,
    pub depth: usize,
    pub history: bool,
    pub cwd: Option<PathBuf>,
}

/// Parsed arguments for `add` (`kalita mem add` / `kalita-mem add`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AddArgs {
    pub kind: NodeKind,
    pub title: String,
    pub body: String,
    pub tags: Vec<String>,
    pub files: Vec<String>,
    pub edges: Vec<(EdgeKind, String)>,
    pub cwd: Option<PathBuf>,
}

/// Parsed arguments for `link` (`kalita mem link` / `kalita-mem link`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkArgs {
    pub from: String,
    pub rel: EdgeKind,
    pub to: String,
    pub cwd: Option<PathBuf>,
}

/// Parsed arguments for `supersede` (`kalita mem supersede` / `kalita-mem supersede`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SupersedeArgs {
    pub old_id: String,
    pub kind: NodeKind,
    pub title: String,
    pub body: String,
    pub tags: Vec<String>,
    pub files: Vec<String>,
    pub cwd: Option<PathBuf>,
}

/// Parsed arguments for `kalita mem compact`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CompactArgs {
    pub cwd: Option<PathBuf>,
}

/// Operator `kalita mem` subcommand.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MemCommand {
    Graph(GraphArgs),
    Search(SearchArgs),
    Show(ShowArgs),
    Neighbors(NeighborsArgs),
    Add(AddArgs),
    Link(LinkArgs),
    Supersede(SupersedeArgs),
    Compact(CompactArgs),
}

/// Broker client `kalita-mem` multicall command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MemClientCommand {
    Help,
    Search(SearchArgs),
    Show(ShowArgs),
    Neighbors(NeighborsArgs),
    Add(AddArgs),
    Link(LinkArgs),
    Supersede(SupersedeArgs),
}

/// Help text for `kalita mem`.
pub const MEM_HELP_TEXT: &str = "\
Usage: kalita mem <SUBCOMMAND> [OPTIONS]

Subcommands:
  graph [<id|file>] [--depth <N>] [--history] [--format tree|dot|mermaid|json] [--no-color]
  search <query> [--file <path>]... [--budget <N>] [--history]
  show <id> [--history]
  neighbors <id> [--depth <N>] [--history]
  add --kind <kind> --title <title> [--body <body>] [--tag <tag>]... [--file <path>]... [--edge <rel>:<id>]...
  link --from <id> --rel <rel> --to <id>
  supersede <old-id> --kind <kind> --title <title> [--body <body>] [--tag <tag>]... [--file <path>]...
  compact

Global options:
      --cwd <DIR>   Override project root directory
  -h, --help        Print help
";

/// Help text for `kalita-mem`.
pub const MEM_CLIENT_HELP_TEXT: &str = "\
Usage: kalita-mem <SUBCOMMAND> [OPTIONS]

Subcommands:
  search <query> [--file <path>]... [--budget <N>] [--history]
  show <id> [--history]
  neighbors <id> [--depth <N>] [--history]
  add --kind <kind> --title <title> [--body <body>] [--tag <tag>]... [--file <path>]... [--edge <rel>:<id>]...
  link --from <id> --rel <rel> --to <id>
  supersede <old-id> --kind <kind> --title <title> [--body <body>] [--tag <tag>]... [--file <path>]...
  -h, --help        Print help
";

/// Parse `kalita mem ...` arguments (after `"mem"`).
pub fn parse_mem_cmd(args: &[OsString]) -> Result<Command, CliError> {
    let mut top_cwd: Option<PathBuf> = None;
    let mut idx = 0;

    while idx < args.len() {
        let raw = &args[idx];
        if let Some(value) = strip_os_prefix(raw, "--cwd=") {
            top_cwd = Some(parse_dir(value, "--cwd")?);
            idx += 1;
            continue;
        }
        let Some(arg) = raw.to_str() else {
            return Err(CliError::new("invalid non-UTF-8 argument in `kalita mem`"));
        };
        match arg {
            "-h" | "--help" => return Ok(Command::Help(HelpTopic::Mem)),
            "--cwd" => {
                idx += 1;
                let value = args
                    .get(idx)
                    .ok_or_else(|| CliError::new("missing value for --cwd"))?;
                top_cwd = Some(parse_dir(value, "--cwd")?);
                idx += 1;
            }
            sub => {
                let rest = &args[idx + 1..];
                let parsed = match sub {
                    "graph" => map_parsed(parse_graph(rest, top_cwd)?, MemCommand::Graph),
                    "search" => map_parsed(parse_search(rest, true, top_cwd)?, MemCommand::Search),
                    "show" => map_parsed(parse_show(rest, true, top_cwd)?, MemCommand::Show),
                    "neighbors" => {
                        map_parsed(parse_neighbors(rest, true, top_cwd)?, MemCommand::Neighbors)
                    }
                    "add" => map_parsed(parse_add(rest, true, top_cwd)?, MemCommand::Add),
                    "link" => map_parsed(parse_link(rest, true, top_cwd)?, MemCommand::Link),
                    "supersede" => {
                        map_parsed(parse_supersede(rest, true, top_cwd)?, MemCommand::Supersede)
                    }
                    "compact" => map_parsed(parse_compact(rest, top_cwd)?, MemCommand::Compact),
                    other => {
                        return Err(CliError::new(format!(
                            "unknown subcommand '{other}' for `kalita mem`"
                        )));
                    }
                };
                return Ok(match parsed {
                    Parsed::Help => Command::Help(HelpTopic::Mem),
                    Parsed::Value(cmd) => Command::Mem(cmd),
                });
            }
        }
    }

    Err(CliError::new(
        "kalita mem requires a subcommand (graph, search, show, neighbors, add, link, supersede, or compact)",
    ))
}

/// Parse `kalita-mem ...` arguments (after `argv[0]`).
pub fn parse_mem_client_args<I, S>(args: I) -> Result<MemClientCommand, CliError>
where
    I: IntoIterator<Item = S>,
    S: Into<OsString>,
{
    let items: Vec<OsString> = args.into_iter().map(Into::into).collect();
    let Some(first) = items.first() else {
        return Err(CliError::new(
            "kalita-mem requires a subcommand (search, show, neighbors, add, link, or supersede)",
        ));
    };
    let Some(sub) = first.to_str() else {
        return Err(CliError::new("invalid non-UTF-8 argument in `kalita-mem`"));
    };
    if matches!(sub, "-h" | "--help") {
        return Ok(MemClientCommand::Help);
    }
    let rest = &items[1..];
    let parsed = match sub {
        "search" => map_parsed(parse_search(rest, false, None)?, MemClientCommand::Search),
        "show" => map_parsed(parse_show(rest, false, None)?, MemClientCommand::Show),
        "neighbors" => map_parsed(
            parse_neighbors(rest, false, None)?,
            MemClientCommand::Neighbors,
        ),
        "add" => map_parsed(parse_add(rest, false, None)?, MemClientCommand::Add),
        "link" => map_parsed(parse_link(rest, false, None)?, MemClientCommand::Link),
        "supersede" => map_parsed(
            parse_supersede(rest, false, None)?,
            MemClientCommand::Supersede,
        ),
        other => {
            return Err(CliError::new(format!(
                "unknown subcommand '{other}' for `kalita-mem`"
            )));
        }
    };
    Ok(match parsed {
        Parsed::Help => MemClientCommand::Help,
        Parsed::Value(cmd) => cmd,
    })
}

fn map_parsed<T, U>(parsed: Parsed<T>, f: impl FnOnce(T) -> U) -> Parsed<U> {
    match parsed {
        Parsed::Help => Parsed::Help,
        Parsed::Value(val) => Parsed::Value(f(val)),
    }
}

fn parse_graph(args: &[OsString], mut cwd: Option<PathBuf>) -> Result<Parsed<GraphArgs>, CliError> {
    let mut target: Option<String> = None;
    let mut depth = DEFAULT_DEPTH;
    let mut history = false;
    let mut format = GraphFormat::Tree;
    let mut no_color = false;
    let mut idx = 0;
    let mut end_opts = false;

    while idx < args.len() {
        let raw = &args[idx];
        if !end_opts && try_take_cwd(args, &mut idx, true, &mut cwd)? {
            continue;
        }
        let arg = req_utf8(raw, "graph")?;
        if !end_opts && arg == "--" {
            end_opts = true;
            idx += 1;
            continue;
        }
        if end_opts || !arg.starts_with('-') || arg == "-" {
            if target.is_some() {
                return Err(CliError::new(format!(
                    "unexpected extra argument '{arg}' for `graph`"
                )));
            }
            target = Some(non_empty(arg, "target")?);
            idx += 1;
            continue;
        }
        if matches!(arg, "-h" | "--help") {
            return Ok(Parsed::Help);
        } else if arg == "--history" {
            history = true;
        } else if arg == "--no-color" {
            no_color = true;
        } else if let Some(val) = take_opt_val(args, &mut idx, arg, "--depth")? {
            depth = parse_positive_usize(val, "--depth")?;
        } else if let Some(val) = take_opt_val(args, &mut idx, arg, "--format")? {
            format = parse_graph_format(val)?;
        } else {
            return Err(CliError::new(format!("unknown option '{arg}' for `graph`")));
        }
        idx += 1;
    }

    Ok(Parsed::Value(GraphArgs {
        target,
        depth,
        history,
        format,
        no_color,
        cwd,
    }))
}

fn parse_compact(
    args: &[OsString],
    mut cwd: Option<PathBuf>,
) -> Result<Parsed<CompactArgs>, CliError> {
    let mut idx = 0;
    while idx < args.len() {
        if try_take_cwd(args, &mut idx, true, &mut cwd)? {
            continue;
        }
        let arg = req_utf8(&args[idx], "compact")?;
        if matches!(arg, "-h" | "--help") {
            return Ok(Parsed::Help);
        }
        return Err(CliError::new(format!(
            "unexpected argument '{arg}' for `compact`"
        )));
    }
    Ok(Parsed::Value(CompactArgs { cwd }))
}

fn parse_graph_format(val: &str) -> Result<GraphFormat, CliError> {
    match val {
        "tree" => Ok(GraphFormat::Tree),
        "dot" => Ok(GraphFormat::Dot),
        "mermaid" => Ok(GraphFormat::Mermaid),
        "json" => Ok(GraphFormat::Json),
        other => Err(CliError::new(format!(
            "invalid format '{other}': expected tree, dot, mermaid, or json"
        ))),
    }
}
