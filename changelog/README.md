# Changelog

Dated, typed change records for Kalita. Each UTC or local day with changes gets one file named `YYYY-MM-DD.toml`.
[`scripts/check_changelog.py`](../scripts/check_changelog.py) validates every file in pre-commit and CI.

## Schema (v1)

Files share one fixed layout: `schema`, `date`, and typed `[[<section>]]` blocks in canonical order. Omit empty
sections.

Canonical section order:

1. `security`
2. `feat`
3. `fix`
4. `perf`
5. `refactor`
6. `test`
7. `docs`
8. `ci`
9. `chore`

```toml
schema = 1
date = 2026-12-25

[[security]]
scope = "host"
summary = "Scrub configured key_env variables from non-provider child processes"

[[feat]]
scope = "core"
summary = "Short imperative summary without trailing period"
breaking = false
details = [
  "Concrete detail explaining what changed.",
]
refs = ["#12"]

[[fix]]
scope = "core"
summary = "Reject torn journal tail on recovery"
```

### Fields

| Level | Field | Type | Required | Rule |
|---|---|---|---|---|
| root | `schema` | integer | yes | `1`, first key |
| root | `date` | TOML date | yes | matches filename `YYYY-MM-DD`, second key |
| root | `[[<section>]]` | array of tables | yes | at least one section, in canonical order |
| entry | `scope` | string | yes | `core`, `host`, `memory`, `provider`, `tui`, `cli`, `docs`, `ci`, `repo` |
| entry | `summary` | string | yes | capitalized imperative single line, max 100 chars, no trailing period |
| entry | `breaking` | boolean | no | defaults to `false` |
| entry | `details` | array of strings | no | non-empty array of single-line items |
| entry | `refs` | array of strings | no | non-empty array of issue, PR, or commit IDs without spaces |

Unknown keys, out-of-order sections, split sections, empty optional arrays, symlinks, multiline strings, and inline
table arrays fail validation. Add new entries for the same date under their matching section in the existing
`YYYY-MM-DD.toml` file.
