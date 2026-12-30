[private]
default:
    @just --list --unsorted

[doc("Run everything required before a pull request")]
check: hooks lint test cover deny

[doc("Install the git hooks and cargo tools")]
setup:
    pre-commit install
    cargo install --locked cargo-llvm-cov cargo-deny

[doc("Format the code")]
fmt:
    cargo fmt --all

[doc("Run clippy")]
lint:
    cargo clippy --workspace --all-targets --all-features --locked -- -D warnings

[doc("Run all tests, e.g. `just test plan` for a part")]
test *args:
    cargo test --workspace --release --locked {{ args }}

[doc("Require 100% line coverage in kalita-core")]
cover:
    cargo llvm-cov -p kalita-core --locked --fail-under-lines 100 --show-missing-lines

[doc("Check dependency licenses, sources and vulnerabilities")]
deny:
    cargo deny check

[doc("Run all hooks on all tracked files")]
hooks:
    pre-commit run --all-files

[doc("Open the architecture in a browser")]
docs:
    {{ if os() == "macos" { "open" } else { "xdg-open" } }} docs/architecture.html

[doc("Generate deterministic release notes for a tag")]
release-notes tag *args:
    python3 -B scripts/release_notes.py --tag {{ tag }} {{ args }}
