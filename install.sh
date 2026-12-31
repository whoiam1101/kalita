#!/bin/sh
# Fail-closed HTTPS-only installer for Kalita release binaries.
# Downloads a pinned GitHub Release tarball, verifies its SHA-256 digest and
# archive entries in a private temporary directory, and atomically installs
# `kalita` without following or overwriting symlinks.
set -eu

RELEASE_BASE="https://github.com/whoiam1101/kalita/releases"

usage() {
  cat <<'EOF'
Usage: install.sh [OPTIONS]

Install a verified Kalita release binary from GitHub Releases over HTTPS.

Options:
  --version <vX.Y.Z>    Release tag to install (or KALITA_VERSION; default: latest)
  --install-dir <DIR>   Destination directory (or KALITA_INSTALL_DIR; default: $HOME/.local/bin)
  -h, --help            Show this help message and exit
EOF
}

die() {
  printf 'install.sh: error: %s\n' "$1" >&2
  exit 1
}

is_digits() {
  [ -n "$1" ] || return 1
  case "$1" in
    *[!0123456789]*) return 1 ;;
    *) return 0 ;;
  esac
}

validate_tag() {
  _tag="$1"
  case "$_tag" in
    v*) ;;
    *) return 1 ;;
  esac
  _rest="${_tag#v}"
  case "$_rest" in
    *.*.*.*) return 1 ;;
    *.*.*) ;;
    *) return 1 ;;
  esac
  _major="${_rest%%.*}"
  _tail="${_rest#*.}"
  _minor="${_tail%%.*}"
  _patch="${_tail#*.}"
  is_digits "$_major" && is_digits "$_minor" && is_digits "$_patch"
}

normalize_install_dir() {
  _raw="$1"
  [ -n "$_raw" ] || die "install directory must not be empty"
  _is_abs=0
  case "$_raw" in
    /*) _is_abs=1 ;;
  esac

  _rem="$_raw"
  _out=""
  while [ -n "$_rem" ]; do
    case "$_rem" in
      */*)
        _part="${_rem%%/*}"
        _rem="${_rem#*/}"
        ;;
      *)
        _part="$_rem"
        _rem=""
        ;;
    esac
    # Collapse repeated and trailing slashes so [ -L ] never sees trailing '/'.
    [ -n "$_part" ] || continue
    case "$_part" in
      . | ..)
        die "install directory must not contain '.' or '..' segments: ${_raw}"
        ;;
    esac
    if [ -z "$_out" ]; then
      if [ "$_is_abs" -eq 1 ]; then
        _out="/${_part}"
      else
        _out="$_part"
      fi
    else
      _out="${_out}/${_part}"
    fi
  done

  if [ -z "$_out" ]; then
    if [ "$_is_abs" -eq 1 ]; then
      _out="/"
    else
      die "install directory must not be empty"
    fi
  elif [ "$_is_abs" -eq 0 ]; then
    case "$_out" in
      # Prefix relative paths starting with '-' so no utility treats them as flags.
      -*) _out="./${_out}" ;;
    esac
  fi
  INSTALL_DIR_NORM="$_out"
}

fetch_https() {
  curl \
    --proto '=https' \
    --proto-redir '=https' \
    --tlsv1.2 \
    --fail \
    --silent \
    --show-error \
    --location \
    --max-redirs 5 \
    --connect-timeout 15 \
    --max-time 120 \
    "$@"
}

compute_sha256() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum -- "$1" | awk '{ print $1 }'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 -- "$1" | awk '{ print $1 }'
  else
    die "neither sha256sum nor shasum is installed"
  fi
}

validate_install_target() {
  _dir="$1"
  _is_abs=0
  _rem="$_dir"
  _cur=""
  case "$_dir" in
    /*)
      _is_abs=1
      _rem="${_dir#/}"
      ;;
    ./*)
      # Internal "./" prefix added only for relative paths starting with "-".
      _cur="."
      _rem="${_dir#./}"
      ;;
  esac

  while [ -n "$_rem" ]; do
    case "$_rem" in
      */*)
        _part="${_rem%%/*}"
        _rem="${_rem#*/}"
        ;;
      *)
        _part="$_rem"
        _rem=""
        ;;
    esac
    [ -n "$_part" ] || continue
    if [ -z "$_cur" ]; then
      if [ "$_is_abs" -eq 1 ]; then
        _cur="/${_part}"
      else
        _cur="$_part"
      fi
    else
      _cur="${_cur}/${_part}"
    fi

    # On macOS, /tmp, /var, and /etc are OS-level symlinks to /private/*.
    # Allow them only as strict ancestors so user symlinks underneath still fail.
    if [ "$os" = "Darwin" ] && [ "$_cur" != "$_dir" ]; then
      case "$_cur" in
        /tmp | /var | /etc) continue ;;
      esac
    fi

    if [ -L "$_cur" ]; then
      die "refusing symlink path component: ${_cur}"
    fi
    if [ -e "$_cur" ] && [ ! -d "$_cur" ]; then
      die "install path component is not a directory: ${_cur}"
    fi
  done

  if [ -L "$_dir" ]; then
    die "refusing symlink install directory: ${_dir}"
  fi
  if [ -e "$_dir" ] && [ ! -d "$_dir" ]; then
    die "install directory exists and is not a directory: ${_dir}"
  fi

  _dest="${_dir%/}/kalita"
  if [ -L "$_dest" ]; then
    die "refusing to overwrite symlink destination: ${_dest}"
  fi
  if [ -d "$_dest" ]; then
    die "refusing to overwrite directory destination: ${_dest}"
  fi
  if [ -e "$_dest" ] && [ ! -f "$_dest" ]; then
    die "refusing to overwrite non-regular file destination: ${_dest}"
  fi
}

inspect_tarball() {
  _archive="$1"
  _list_path="${tmp_dir}/tar.list"
  _vlist_path="${tmp_dir}/tar.vlist"

  tar -tzf "$_archive" > "$_list_path" || die "failed to inspect archive contents"
  tar -tvzf "$_archive" > "$_vlist_path" || die "failed to inspect archive metadata"

  _count=0
  _entry=""
  while IFS= read -r _line || [ -n "$_line" ]; do
    _count=$((_count + 1))
    _entry="$_line"
  done < "$_list_path"
  if [ "$_count" -ne 1 ]; then
    die "archive must contain strictly one entry (found ${_count})"
  fi
  case "$_entry" in
    kalita | ./kalita) ;;
    *) die "archive contains unexpected entry: ${_entry}" ;;
  esac

  _vcount=0
  _ventry=""
  while IFS= read -r _vline || [ -n "$_vline" ]; do
    _vcount=$((_vcount + 1))
    _ventry="$_vline"
  done < "$_vlist_path"
  if [ "$_vcount" -ne 1 ]; then
    die "archive metadata must contain strictly one entry (found ${_vcount})"
  fi
  # Require regular file type ('-'); reject symlinks ('l'), hardlinks ('h'), dirs ('d'), etc.
  case "$_ventry" in
    -*) ;;
    *) die "archive entry must be a regular file (got: ${_ventry})" ;;
  esac
}

version="${KALITA_VERSION:-}"
install_dir="${KALITA_INSTALL_DIR:-}"
install_dir_explicit=0
if [ -n "$install_dir" ]; then
  install_dir_explicit=1
fi

while [ "$#" -gt 0 ]; do
  case "$1" in
    --)
      shift
      if [ "$#" -gt 0 ]; then
        die "unexpected positional argument: $1"
      fi
      break
      ;;
    -h | --help)
      usage
      exit 0
      ;;
    --version)
      [ "$#" -ge 2 ] || die "missing value for --version"
      [ -n "$2" ] || die "empty value for --version"
      version="$2"
      shift 2
      ;;
    --version=*)
      version="${1#--version=}"
      [ -n "$version" ] || die "empty value for --version"
      shift
      ;;
    --install-dir)
      [ "$#" -ge 2 ] || die "missing value for --install-dir"
      [ -n "$2" ] || die "empty value for --install-dir"
      install_dir="$2"
      install_dir_explicit=1
      shift 2
      ;;
    --install-dir=*)
      install_dir="${1#--install-dir=}"
      [ -n "$install_dir" ] || die "empty value for --install-dir"
      install_dir_explicit=1
      shift
      ;;
    *)
      die "unknown option: $1"
      ;;
  esac
done

if [ -n "$version" ]; then
  validate_tag "$version" || die "invalid version tag '${version}' (expected vX.Y.Z)"
fi

os="$(uname -s)"
arch="$(uname -m)"
case "${os}:${arch}" in
  Linux:x86_64 | Linux:amd64) target="x86_64-unknown-linux-gnu" ;;
  Linux:aarch64 | Linux:arm64) target="aarch64-unknown-linux-gnu" ;;
  Darwin:x86_64) target="x86_64-apple-darwin" ;;
  Darwin:arm64 | Darwin:aarch64) target="aarch64-apple-darwin" ;;
  *) die "unsupported platform: ${os} ${arch}" ;;
esac

if [ "$install_dir_explicit" -eq 0 ]; then
  case "${HOME:-}" in
    /*) ;;
    *) die "HOME must be set to an absolute path when --install-dir is not set" ;;
  esac
  normalize_install_dir "$HOME"
  home_clean="$INSTALL_DIR_NORM"
  if [ -L "$home_clean" ]; then
    die "refusing symlink HOME directory: ${home_clean}"
  fi
  normalize_install_dir "${home_clean%/}/.local/bin"
  install_dir="$INSTALL_DIR_NORM"
else
  normalize_install_dir "$install_dir"
  install_dir="$INSTALL_DIR_NORM"
fi

command -v curl >/dev/null 2>&1 || die "curl is required"
command -v tar >/dev/null 2>&1 || die "tar is required"
if ! command -v sha256sum >/dev/null 2>&1 && ! command -v shasum >/dev/null 2>&1; then
  die "neither sha256sum nor shasum is installed"
fi

# Preflight target validation before making any network requests.
validate_install_target "$install_dir"

orig_umask="$(umask)"
umask 077
tmp_base="${TMPDIR:-/tmp}"
tmp_dir="$(mktemp -d -- "${tmp_base%/}/kalita.XXXXXXXXXX")" \
  || die "failed to create private temporary directory"
if [ -L "$tmp_dir" ] || [ ! -d "$tmp_dir" ]; then
  die "temporary directory is unsafe"
fi
staged=""

cleanup() {
  if [ -n "$staged" ]; then
    rm -f -- "$staged" || :
    staged=""
  fi
  if [ -n "$tmp_dir" ]; then
    rm -rf -- "$tmp_dir" || :
    tmp_dir=""
  fi
}

trap cleanup EXIT
trap 'trap - EXIT INT; cleanup; kill -INT $$' INT
trap 'trap - EXIT TERM; cleanup; kill -TERM $$' TERM
trap 'trap - EXIT HUP; cleanup; kill -HUP $$' HUP

if [ -z "$version" ]; then
  effective_url="$(fetch_https -o /dev/null -w '%{url_effective}' "${RELEASE_BASE}/latest")" \
    || die "failed to resolve latest release tag"
  tag_prefix="${RELEASE_BASE}/tag/"
  case "$effective_url" in
    "${tag_prefix}"*)
      version="${effective_url#"$tag_prefix"}"
      ;;
    *)
      die "unexpected redirect URL when resolving latest release: ${effective_url}"
      ;;
  esac
  validate_tag "$version" || die "resolved invalid release tag '${version}'"
fi

archive="kalita-${version}-${target}.tar.gz"
archive_path="${tmp_dir}/${archive}"
sums_path="${tmp_dir}/SHA256SUMS"

fetch_https -o "$archive_path" "${RELEASE_BASE}/download/${version}/${archive}" \
  || die "failed to download ${archive}"
fetch_https -o "$sums_path" "${RELEASE_BASE}/download/${version}/SHA256SUMS" \
  || die "failed to download SHA256SUMS"

cr="$(printf '\r')"
expected_hash=""
match_count=0
while IFS= read -r line || [ -n "$line" ]; do
  line="${line%"$cr"}"
  case "$line" in
    *"  ${archive}")
      candidate="${line%"  ${archive}"}"
      ;;
    *" *${archive}")
      candidate="${line%" *${archive}"}"
      ;;
    *" ${archive}")
      candidate="${line%" ${archive}"}"
      ;;
    *)
      continue
      ;;
  esac
  if [ "${#candidate}" -ne 64 ]; then
    die "malformed SHA256SUMS entry for ${archive}"
  fi
  case "$candidate" in
    *[!0123456789abcdefABCDEF]*)
      die "malformed SHA256SUMS digest for ${archive}"
      ;;
  esac
  expected_hash="$(printf '%s' "$candidate" | tr 'ABCDEF' 'abcdef')"
  match_count=$((match_count + 1))
done < "$sums_path"

if [ "$match_count" -ne 1 ] || [ -z "$expected_hash" ]; then
  die "SHA256SUMS must contain exactly one entry for ${archive} (found ${match_count})"
fi

actual_hash="$(compute_sha256 "$archive_path" | tr 'ABCDEF' 'abcdef')"
if [ "${#actual_hash}" -ne 64 ]; then
  die "failed to compute SHA-256 checksum for ${archive}"
fi
case "$actual_hash" in
  *[!0123456789abcdef]*)
    die "failed to compute valid SHA-256 checksum for ${archive}"
    ;;
esac

if [ "$actual_hash" != "$expected_hash" ]; then
  die "SHA-256 checksum mismatch for ${archive}"
fi

# Inspect tarball members before extraction so symlinks, hardlinks, extra files,
# or traversal paths are rejected before tar writes anything to disk.
inspect_tarball "$archive_path"

extract_dir="${tmp_dir}/extract"
mkdir -p -- "$extract_dir"
tar -xzf "$archive_path" -C "$extract_dir" || die "failed to extract archive"

extracted="${extract_dir}/kalita"
if [ -L "$extracted" ] || [ ! -f "$extracted" ]; then
  die "archive does not contain a regular kalita binary"
fi

# Re-check install target right before directory creation to narrow TOCTOU races.
validate_install_target "$install_dir"
if [ ! -e "$install_dir" ]; then
  # Honor caller umask for newly created install directories while keeping
  # private temp downloads, extraction, and staging files under umask 077.
  (umask "$orig_umask" && mkdir -p -- "$install_dir")
fi
validate_install_target "$install_dir"
if [ ! -d "$install_dir" ] || [ -L "$install_dir" ]; then
  die "install directory is not a safe directory: ${install_dir}"
fi

dest="${install_dir%/}/kalita"
staged="$(mktemp -- "${install_dir%/}/.kalita.tmp.XXXXXX")" \
  || die "failed to create staging file in ${install_dir}"
if [ -L "$staged" ] || [ ! -f "$staged" ]; then
  die "staging file is unsafe"
fi

cp -- "$extracted" "$staged"
# Explicit 0755 is required because staging files are created mode 0600 under umask 077.
chmod 0755 -- "$staged"

# Final pre-rename check to narrow TOCTOU against concurrent symlink replacement.
validate_install_target "$install_dir"
mv -f -- "$staged" "$dest"
staged=""

printf 'Installed kalita %s to %s\n' "$version" "$dest"
case ":${PATH:-}:" in
  *":${install_dir}:"*) ;;
  *)
    printf 'Note: %s is not in PATH; add it to your shell profile to run `kalita` directly.\n' "$install_dir"
    ;;
esac
