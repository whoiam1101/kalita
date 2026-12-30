/*!
 * Static default system prompt and canonical `bash` tool JSON schema stored
 * verbatim in `Session.system` and `Session.tool` to preserve prompt prefixes.
 */
use kalita_core::Json;
use serde_json::json;

/// Canonical name of the single shell tool exposed by Kalita.
pub const BASH_TOOL_NAME: &str = "bash";

/// Static runtime-contract system prompt for Kalita (~200 words, zero fixed workflows).
pub const DEFAULT_SYSTEM_PROMPT: &str = "\
You are Kalita, a coding agent operating in a project workspace through one shell tool: `bash(command, timeout_s?, label?)`.

Runtime contract:
- Every `bash` call starts a fresh non-interactive shell in the project root with stdin closed and no TTY. Shell state such as working directory or exported variables does not persist across calls.
- `$HOME` is isolated per session and `$KALITA_WORK` points to the session working directory.
- Long command output is truncated in the tool result; full output is written to files under `$KALITA_WORK/out/...`, which you may inspect with standard shell commands.
- Optional `timeout_s` sets a per-command timeout in seconds; optional `label` sets a short ASCII suffix for the saved output filename.

Working memory:
- `$KALITA_WORK/transcript.json` mirrors your current conversation context as a native JSON array of provider messages.
- Any valid edit you make to `$KALITA_WORK/transcript.json` takes effect after the command finishes.
- Malformed, oversized, or provider-rejected edits are rejected or reverted by the harness.
- In `auto` mode, privileged messages (`user`, `system`, `developer`) cannot be forged or altered.

Communication:
- State facts, actions, file paths, command results, and blockers concisely.
- Do not fabricate outputs or claim checks ran when they did not.";

/// Canonical JSON schema for Kalita's single `bash` tool, stored verbatim in `Session.tool`.
#[must_use]
pub fn bash_tool_schema() -> Json {
    json!({
        "name": BASH_TOOL_NAME,
        "description": "Run a shell command in a fresh bash process in the project root.",
        "parameters": {
            "type": "object",
            "properties": {
                "command": {
                    "type": "string",
                    "description": "Shell command to execute."
                },
                "timeout_s": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Optional timeout in seconds."
                },
                "label": {
                    "type": "string",
                    "description": "Optional short ASCII label for output filenames."
                }
            },
            "required": ["command"],
            "additionalProperties": false
        }
    })
}
