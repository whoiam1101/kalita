# Release Notes Contract

Annotated git tag messages are the single source of truth for GitHub Release descriptions
(`.github/workflows/release.yml` publishes with `gh release create --notes-from-tag --verify-tag`).
Present the full drafted notes at the Step 6 Publish gate before creating or pushing the tag.

## Structure

Write in English (matching `ROADMAP.md` and `changelog/`). Omit empty sections. Do not repeat the
`vX.Y.Z` title heading because GitHub displays `--title "$TAG"` above the body.

````markdown
<One direct factual sentence naming what this release ships.>

### Breaking changes

- <Concrete change, affected symbol or file, and migration action.>

### Highlights

- **<Area>**: <what changed, naming exact crates, flags, commands, or exit codes>
  ([`path/to/file`](https://github.com/whoiam1101/kalita/blob/vX.Y.Z/path/to/file)).

### Security

- <Concrete guardrail, boundary, or threat closed.>

### Fixed

- <Concrete bug fixed, with short commit hash if notable.>

### Install

```sh
curl --proto '=https' --tlsv1.2 -fsSL \
  https://raw.githubusercontent.com/whoiam1101/kalita/vX.Y.Z/install.sh \
  | sh -s -- --version vX.Y.Z
```

Prebuilt tarballs for Linux (`x86_64`, `aarch64`) and macOS (`x86_64`, `aarch64`) ship with
`SHA256SUMS` below.

### Links

- [Roadmap](https://github.com/whoiam1101/kalita/blob/vX.Y.Z/ROADMAP.md)
- [Changelog](https://github.com/whoiam1101/kalita/blob/vX.Y.Z/changelog/YYYY-MM-DD.toml)
- Full changelog: https://github.com/whoiam1101/kalita/compare/vPREV...vX.Y.Z
````

## Writing Rules (Zero AI Slop)

- **Facts first, zero hype**: open with what shipped. Skip throat-clearing ("We are excited to
  announce", "This release brings"), marketing adjectives ("powerful", "seamless", "robust",
  "comprehensive"), and filler adverbs.
- **Concrete identifiers and links**: cite exact crate names, CLI flags, config keys, exit codes,
  and pinned `blob/vX.Y.Z/...` links.
- **Plain structure**: use active voice and direct sentences. Skip em dashes, "not X, it's Y"
  contrasts, and punchy closing slogans.
- **Pin install URLs to the tag**: reference `raw.githubusercontent.com/.../vX.Y.Z/install.sh` and
  pass `--version vX.Y.Z` so the snippet matches the release being read.
- **Keep it scannable**: target 150-300 words total; link to `changelog/YYYY-MM-DD.toml` and the
  compare URL for exhaustive commit detail.
