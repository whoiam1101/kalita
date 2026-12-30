# Release Notes Protocol

Release notes are generated deterministically from git history, `ROADMAP.md`, and `changelog/` by
[scripts/release_notes.py](../../../../scripts/release_notes.py). Never hand-write prose summaries for
GitHub Releases.

## Canonical Layout

1. **One-line summary**: milestone title from `ROADMAP.md` (`## vX.Y.Z: <title>`) with status
   suffix stripped; falls back to the annotated tag subject for patch releases.
2. **`### breaking`** (optional): newly added `breaking = true` entries from `changelog/*.toml`
   in `<prev>..<tag>`, formatted `- **<scope>**: <summary>`.
3. **Typed commit sections** in canonical [changelog/README.md](../../../../changelog/README.md)
   order (`security`, `feat`, `fix`, `perf`, `refactor`, `test`, `docs`, `ci`, `chore`, plus
   `other` for non-conforming subjects). Omit empty sections and exclude the release bump commit
   (`chore(repo): release vX.Y.Z`). Each bullet uses the exact format:
   `- **<scope>**: <commit summary> ([<short-sha>](https://github.com/<repo>/commit/<full-sha>))`
   with optional `(#<issue>)` footer references.
4. **`### Install`**: HTTPS-only `curl` command pinned to `vX.Y.Z` (`install.sh --version vX.Y.Z`)
   and the list of prebuilt Linux/macOS targets with `SHA256SUMS`.
5. **`### Links`**: pinned `ROADMAP.md`, touched `changelog/YYYY-MM-DD.toml` file(s), and
   `Full changelog: https://github.com/<repo>/compare/<prev>...<tag>`.

## Usage

- Preview locally before tagging: `just release-notes vX.Y.Z --target HEAD`
- Published automatically by
  [.github/workflows/release.yml](../../../../.github/workflows/release.yml) via
  `gh release create --notes-file dist/RELEASE_NOTES.md`.
- Keep commit subjects factual and readable per [CONTRIBUTING.md](../../../../CONTRIBUTING.md) because
  they appear verbatim in release notes.
