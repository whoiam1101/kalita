/*!
 * Multicall `kalita-mem` CLI client invoked from `bash`: parses arguments and
 * dispatches NDJSON RPC requests over `KALITA_MEM_SOCK` via
 * [`kalita_host::BrokerClient`].
 */
use crate::{
    mem_cli::{MEM_CLIENT_HELP_TEXT, MemClientCommand, parse_mem_client_args},
    ui::{self, EXIT_ERROR, EXIT_OK, EXIT_REFUSED},
};
use kalita_core::sanitize::sanitize_multi_line;
use kalita_host::{BrokerClient, BrokerClientError};
use serde_json::{Value, json};
use std::{
    env,
    ffi::OsString,
    io::{self, Write},
    path::PathBuf,
};

/// Environment variable set by the host pointing `kalita-mem` at `broker.sock`.
pub const KALITA_MEM_SOCK_ENV: &str = "KALITA_MEM_SOCK";

/// Entry point when `kalita` is invoked with `argv[0]` basename `"kalita-mem"`.
#[must_use]
pub fn run<I>(args: I) -> u8
where
    I: IntoIterator<Item = OsString>,
{
    let cmd = match parse_mem_client_args(args) {
        Ok(cmd) => cmd,
        Err(err) => {
            ui::write_error(&err.to_string());
            return EXIT_ERROR;
        }
    };

    if matches!(cmd, MemClientCommand::Help) {
        return write_stdout_text(MEM_CLIENT_HELP_TEXT);
    }

    let Some(sock_os) = env::var_os(KALITA_MEM_SOCK_ENV).filter(|v| !v.is_empty()) else {
        ui::write_error("KALITA_MEM_SOCK is not set (kalita-mem must run inside a Kalita session)");
        return EXIT_ERROR;
    };
    let sock_path = PathBuf::from(sock_os);

    let (method, params) = build_rpc_request(cmd);
    match BrokerClient::call(&sock_path, method, params) {
        Ok(result) => {
            if let Some(text) = result.get("text").and_then(Value::as_str) {
                let safe = sanitize_multi_line(text);
                write_stdout_text(&safe)
            } else {
                EXIT_OK
            }
        }
        Err(BrokerClientError::Rpc(err)) if err.code == "read_only" => {
            ui::write_error(&err.to_string());
            EXIT_REFUSED
        }
        Err(err) => {
            ui::write_error(&err.to_string());
            EXIT_ERROR
        }
    }
}

fn build_rpc_request(cmd: MemClientCommand) -> (&'static str, Value) {
    match cmd {
        MemClientCommand::Help => ("help", Value::Null),
        MemClientCommand::Search(args) => (
            "search",
            json!({
                "query": args.query,
                "files": args.files,
                "budget": args.budget,
                "history": args.history,
            }),
        ),
        MemClientCommand::Show(args) => (
            "show",
            json!({
                "id": args.id,
                "history": args.history,
            }),
        ),
        MemClientCommand::Neighbors(args) => (
            "neighbors",
            json!({
                "id": args.id,
                "depth": args.depth,
                "history": args.history,
            }),
        ),
        MemClientCommand::Add(args) => {
            let edges: Vec<String> = args
                .edges
                .into_iter()
                .map(|(rel, to)| format!("{}:{to}", rel.as_str()))
                .collect();
            (
                "add",
                json!({
                    "kind": args.kind.as_str(),
                    "title": args.title,
                    "body": args.body,
                    "tags": args.tags,
                    "files": args.files,
                    "edges": edges,
                }),
            )
        }
        MemClientCommand::Link(args) => (
            "link",
            json!({
                "from": args.from,
                "rel": args.rel.as_str(),
                "to": args.to,
            }),
        ),
        MemClientCommand::Supersede(args) => (
            "supersede",
            json!({
                "old_id": args.old_id,
                "kind": args.kind.as_str(),
                "title": args.title,
                "body": args.body,
                "tags": args.tags,
                "files": args.files,
            }),
        ),
    }
}

/// Write `text` to `stdout`, appending a trailing newline if non-empty and absent.
#[must_use]
pub(crate) fn write_stdout_text(text: &str) -> u8 {
    let mut stdout = io::stdout().lock();
    if stdout.write_all(text.as_bytes()).is_err() {
        return EXIT_ERROR;
    }
    if !text.is_empty() && !text.ends_with('\n') && stdout.write_all(b"\n").is_err() {
        return EXIT_ERROR;
    }
    if stdout.flush().is_err() {
        return EXIT_ERROR;
    }
    EXIT_OK
}
