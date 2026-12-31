/*!
 * Subcommand flag parsers shared by `kalita mem` and `kalita-mem`.
 */
use super::{
    AddArgs, DEFAULT_DEPTH, DEFAULT_SEARCH_BUDGET, LinkArgs, NeighborsArgs, SearchArgs, ShowArgs,
    SupersedeArgs,
};
use crate::cli::{CliError, strip_os_prefix};
use kalita_memory::{EdgeKind, NodeKind};
use std::{
    ffi::{OsStr, OsString},
    path::PathBuf,
    str::FromStr,
};

/// Result of parsing one subcommand: either an explicit `-h`/`--help` flag or parsed args.
pub(super) enum Parsed<T> {
    Help,
    Value(T),
}

pub(super) fn parse_search(
    args: &[OsString],
    allow_cwd: bool,
    mut cwd: Option<PathBuf>,
) -> Result<Parsed<SearchArgs>, CliError> {
    let mut query_parts = Vec::new();
    let mut files = Vec::new();
    let mut budget = DEFAULT_SEARCH_BUDGET;
    let mut history = false;
    let mut idx = 0;
    let mut end_opts = false;

    while idx < args.len() {
        let raw = &args[idx];
        if !end_opts && try_take_cwd(args, &mut idx, allow_cwd, &mut cwd)? {
            continue;
        }
        let arg = req_utf8(raw, "search")?;
        if !end_opts && arg == "--" {
            end_opts = true;
            idx += 1;
            continue;
        }
        if end_opts || !arg.starts_with('-') || arg == "-" {
            query_parts.push(arg.to_owned());
            idx += 1;
            continue;
        }
        if matches!(arg, "-h" | "--help") {
            return Ok(Parsed::Help);
        } else if arg == "--history" {
            history = true;
        } else if let Some(val) = take_opt_val(args, &mut idx, arg, "--file")? {
            files.push(non_empty(val, "--file")?);
        } else if let Some(val) = take_opt_val(args, &mut idx, arg, "--budget")? {
            budget = parse_positive_usize(val, "--budget")?;
        } else {
            return Err(CliError::new(format!(
                "unknown option '{arg}' for `search`"
            )));
        }
        idx += 1;
    }

    let query = query_parts.join(" ");
    if query.trim().is_empty() && files.is_empty() {
        return Err(CliError::new(
            "`search` requires a <query> or at least one --file <path>",
        ));
    }

    Ok(Parsed::Value(SearchArgs {
        query,
        files,
        budget,
        history,
        cwd,
    }))
}

pub(super) fn parse_show(
    args: &[OsString],
    allow_cwd: bool,
    mut cwd: Option<PathBuf>,
) -> Result<Parsed<ShowArgs>, CliError> {
    let mut id: Option<String> = None;
    let mut history = false;
    let mut idx = 0;
    let mut end_opts = false;

    while idx < args.len() {
        let raw = &args[idx];
        if !end_opts && try_take_cwd(args, &mut idx, allow_cwd, &mut cwd)? {
            continue;
        }
        let arg = req_utf8(raw, "show")?;
        if !end_opts && arg == "--" {
            end_opts = true;
            idx += 1;
            continue;
        }
        if end_opts || !arg.starts_with('-') || arg == "-" {
            if id.is_some() {
                return Err(CliError::new(format!(
                    "unexpected extra argument '{arg}' for `show`"
                )));
            }
            id = Some(non_empty(arg, "<id>")?);
            idx += 1;
            continue;
        }
        if matches!(arg, "-h" | "--help") {
            return Ok(Parsed::Help);
        } else if arg == "--history" {
            history = true;
        } else {
            return Err(CliError::new(format!("unknown option '{arg}' for `show`")));
        }
        idx += 1;
    }

    let id = id.ok_or_else(|| CliError::new("`show` requires a node <id>"))?;
    Ok(Parsed::Value(ShowArgs { id, history, cwd }))
}

pub(super) fn parse_neighbors(
    args: &[OsString],
    allow_cwd: bool,
    mut cwd: Option<PathBuf>,
) -> Result<Parsed<NeighborsArgs>, CliError> {
    let mut id: Option<String> = None;
    let mut depth = DEFAULT_DEPTH;
    let mut history = false;
    let mut idx = 0;
    let mut end_opts = false;

    while idx < args.len() {
        let raw = &args[idx];
        if !end_opts && try_take_cwd(args, &mut idx, allow_cwd, &mut cwd)? {
            continue;
        }
        let arg = req_utf8(raw, "neighbors")?;
        if !end_opts && arg == "--" {
            end_opts = true;
            idx += 1;
            continue;
        }
        if end_opts || !arg.starts_with('-') || arg == "-" {
            if id.is_some() {
                return Err(CliError::new(format!(
                    "unexpected extra argument '{arg}' for `neighbors`"
                )));
            }
            id = Some(non_empty(arg, "<id>")?);
            idx += 1;
            continue;
        }
        if matches!(arg, "-h" | "--help") {
            return Ok(Parsed::Help);
        } else if arg == "--history" {
            history = true;
        } else if let Some(val) = take_opt_val(args, &mut idx, arg, "--depth")? {
            depth = parse_positive_usize(val, "--depth")?;
        } else {
            return Err(CliError::new(format!(
                "unknown option '{arg}' for `neighbors`"
            )));
        }
        idx += 1;
    }

    let id = id.ok_or_else(|| CliError::new("`neighbors` requires a node <id>"))?;
    Ok(Parsed::Value(NeighborsArgs {
        id,
        depth,
        history,
        cwd,
    }))
}

pub(super) fn parse_add(
    args: &[OsString],
    allow_cwd: bool,
    mut cwd: Option<PathBuf>,
) -> Result<Parsed<AddArgs>, CliError> {
    let mut kind: Option<NodeKind> = None;
    let mut title: Option<String> = None;
    let mut body = String::new();
    let mut tags = Vec::new();
    let mut files = Vec::new();
    let mut edges = Vec::new();
    let mut idx = 0;

    while idx < args.len() {
        let raw = &args[idx];
        if try_take_cwd(args, &mut idx, allow_cwd, &mut cwd)? {
            continue;
        }
        let arg = req_utf8(raw, "add")?;
        if matches!(arg, "-h" | "--help") {
            return Ok(Parsed::Help);
        } else if let Some(val) = take_opt_val(args, &mut idx, arg, "--kind")? {
            kind = Some(parse_semantic_kind(val)?);
        } else if let Some(val) = take_opt_val(args, &mut idx, arg, "--title")? {
            title = Some(non_empty(val, "--title")?);
        } else if let Some(val) = take_opt_val(args, &mut idx, arg, "--body")? {
            val.clone_into(&mut body);
        } else if let Some(val) = take_opt_val(args, &mut idx, arg, "--tag")? {
            tags.push(non_empty(val, "--tag")?);
        } else if let Some(val) = take_opt_val(args, &mut idx, arg, "--file")? {
            files.push(non_empty(val, "--file")?);
        } else if let Some(val) = take_opt_val(args, &mut idx, arg, "--edge")? {
            edges.push(parse_edge_spec(val)?);
        } else {
            return Err(CliError::new(format!(
                "unexpected argument '{arg}' for `add`"
            )));
        }
        idx += 1;
    }

    Ok(Parsed::Value(AddArgs {
        kind: kind.ok_or_else(|| CliError::new("`add` requires --kind <kind>"))?,
        title: title.ok_or_else(|| CliError::new("`add` requires --title <title>"))?,
        body,
        tags,
        files,
        edges,
        cwd,
    }))
}

pub(super) fn parse_link(
    args: &[OsString],
    allow_cwd: bool,
    mut cwd: Option<PathBuf>,
) -> Result<Parsed<LinkArgs>, CliError> {
    let mut from: Option<String> = None;
    let mut rel: Option<EdgeKind> = None;
    let mut to: Option<String> = None;
    let mut idx = 0;

    while idx < args.len() {
        let raw = &args[idx];
        if try_take_cwd(args, &mut idx, allow_cwd, &mut cwd)? {
            continue;
        }
        let arg = req_utf8(raw, "link")?;
        if matches!(arg, "-h" | "--help") {
            return Ok(Parsed::Help);
        } else if let Some(val) = take_opt_val(args, &mut idx, arg, "--from")? {
            from = Some(non_empty(val, "--from")?);
        } else if let Some(val) = take_opt_val(args, &mut idx, arg, "--rel")? {
            rel = Some(parse_edge_kind(val)?);
        } else if let Some(val) = take_opt_val(args, &mut idx, arg, "--to")? {
            to = Some(non_empty(val, "--to")?);
        } else {
            return Err(CliError::new(format!(
                "unexpected argument '{arg}' for `link`"
            )));
        }
        idx += 1;
    }

    Ok(Parsed::Value(LinkArgs {
        from: from.ok_or_else(|| CliError::new("`link` requires --from <id>"))?,
        rel: rel.ok_or_else(|| CliError::new("`link` requires --rel <rel>"))?,
        to: to.ok_or_else(|| CliError::new("`link` requires --to <id>"))?,
        cwd,
    }))
}

pub(super) fn parse_supersede(
    args: &[OsString],
    allow_cwd: bool,
    mut cwd: Option<PathBuf>,
) -> Result<Parsed<SupersedeArgs>, CliError> {
    let mut old_id: Option<String> = None;
    let mut kind: Option<NodeKind> = None;
    let mut title: Option<String> = None;
    let mut body = String::new();
    let mut tags = Vec::new();
    let mut files = Vec::new();
    let mut idx = 0;
    let mut end_opts = false;

    while idx < args.len() {
        let raw = &args[idx];
        if !end_opts && try_take_cwd(args, &mut idx, allow_cwd, &mut cwd)? {
            continue;
        }
        let arg = req_utf8(raw, "supersede")?;
        if !end_opts && arg == "--" {
            end_opts = true;
            idx += 1;
            continue;
        }
        if end_opts || !arg.starts_with('-') || arg == "-" {
            if old_id.is_some() {
                return Err(CliError::new(format!(
                    "unexpected extra argument '{arg}' for `supersede`"
                )));
            }
            old_id = Some(non_empty(arg, "<old-id>")?);
            idx += 1;
            continue;
        }
        if matches!(arg, "-h" | "--help") {
            return Ok(Parsed::Help);
        } else if let Some(val) = take_opt_val(args, &mut idx, arg, "--kind")? {
            kind = Some(parse_semantic_kind(val)?);
        } else if let Some(val) = take_opt_val(args, &mut idx, arg, "--title")? {
            title = Some(non_empty(val, "--title")?);
        } else if let Some(val) = take_opt_val(args, &mut idx, arg, "--body")? {
            val.clone_into(&mut body);
        } else if let Some(val) = take_opt_val(args, &mut idx, arg, "--tag")? {
            tags.push(non_empty(val, "--tag")?);
        } else if let Some(val) = take_opt_val(args, &mut idx, arg, "--file")? {
            files.push(non_empty(val, "--file")?);
        } else {
            return Err(CliError::new(format!(
                "unknown option '{arg}' for `supersede`"
            )));
        }
        idx += 1;
    }

    Ok(Parsed::Value(SupersedeArgs {
        old_id: old_id.ok_or_else(|| CliError::new("`supersede` requires <old-id>"))?,
        kind: kind.ok_or_else(|| CliError::new("`supersede` requires --kind <kind>"))?,
        title: title.ok_or_else(|| CliError::new("`supersede` requires --title <title>"))?,
        body,
        tags,
        files,
        cwd,
    }))
}

pub(super) fn parse_dir(raw: &OsStr, flag: &str) -> Result<PathBuf, CliError> {
    if raw.is_empty() {
        return Err(CliError::new(format!("value for {flag} must not be empty")));
    }
    Ok(PathBuf::from(raw))
}

pub(super) fn try_take_cwd(
    args: &[OsString],
    idx: &mut usize,
    allow_cwd: bool,
    slot: &mut Option<PathBuf>,
) -> Result<bool, CliError> {
    let raw = &args[*idx];
    if let Some(value) = strip_os_prefix(raw, "--cwd=") {
        if !allow_cwd {
            return Err(CliError::new("unknown option '--cwd'"));
        }
        *slot = Some(parse_dir(value, "--cwd")?);
        *idx += 1;
        return Ok(true);
    }
    if raw == "--cwd" {
        if !allow_cwd {
            return Err(CliError::new("unknown option '--cwd'"));
        }
        *idx += 1;
        let value = args
            .get(*idx)
            .ok_or_else(|| CliError::new("missing value for --cwd"))?;
        *slot = Some(parse_dir(value, "--cwd")?);
        *idx += 1;
        return Ok(true);
    }
    Ok(false)
}

pub(super) fn take_opt_val<'a>(
    args: &'a [OsString],
    idx: &mut usize,
    arg: &'a str,
    flag: &str,
) -> Result<Option<&'a str>, CliError> {
    if arg == flag {
        *idx += 1;
        return Ok(Some(next_utf8(args, *idx, flag)?));
    }
    if let Some(rest) = arg.strip_prefix(flag)
        && let Some(val) = rest.strip_prefix('=')
    {
        return Ok(Some(val));
    }
    Ok(None)
}

fn next_utf8<'a>(args: &'a [OsString], idx: usize, flag: &str) -> Result<&'a str, CliError> {
    let raw = args
        .get(idx)
        .ok_or_else(|| CliError::new(format!("missing value for {flag}")))?;
    req_utf8(raw, flag)
}

pub(super) fn req_utf8<'a>(raw: &'a OsStr, ctx: &str) -> Result<&'a str, CliError> {
    raw.to_str()
        .ok_or_else(|| CliError::new(format!("invalid non-UTF-8 value for {ctx}")))
}

pub(super) fn non_empty(val: &str, ctx: &str) -> Result<String, CliError> {
    if val.is_empty() {
        return Err(CliError::new(format!("value for {ctx} must not be empty")));
    }
    Ok(val.to_owned())
}

pub(super) fn parse_positive_usize(val: &str, flag: &str) -> Result<usize, CliError> {
    let parsed: usize = val
        .parse()
        .map_err(|_| CliError::new(format!("invalid integer '{val}' for {flag}")))?;
    if parsed == 0 {
        return Err(CliError::new(format!("{flag} must be at least 1")));
    }
    Ok(parsed)
}

fn parse_semantic_kind(val: &str) -> Result<NodeKind, CliError> {
    let kind = NodeKind::from_str(val).map_err(|err| CliError::new(err.to_string()))?;
    if !kind.is_semantic() {
        return Err(CliError::new(format!(
            "node kind '{}' is host-managed; expected decision, invariant, pitfall, concept, or preference",
            kind.as_str()
        )));
    }
    Ok(kind)
}

fn parse_edge_kind(val: &str) -> Result<EdgeKind, CliError> {
    EdgeKind::from_str(val).map_err(|err| CliError::new(err.to_string()))
}

fn parse_edge_spec(val: &str) -> Result<(EdgeKind, String), CliError> {
    let (rel_str, id) = val
        .split_once(':')
        .ok_or_else(|| CliError::new(format!("invalid --edge '{val}': expected <rel>:<id>")))?;
    let rel = parse_edge_kind(rel_str)?;
    if matches!(rel, EdgeKind::AnchoredTo | EdgeKind::ProducedIn) {
        return Err(CliError::new(format!(
            "edge kind '{}' is not allowed in --edge (use --file <path> for file anchors)",
            rel.as_str()
        )));
    }
    let target = non_empty(id, "--edge target")?;
    Ok((rel, target))
}
