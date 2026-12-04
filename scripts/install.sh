#!/bin/sh
# arah-agent one-command installer (POSIX sh)
#
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/Hazqeel09/arah-agent/main/scripts/install.sh | sh
#   curl -fsSL https://raw.githubusercontent.com/Hazqeel09/arah-agent/main/scripts/install.sh | sh -s -- --profile arah-demotic
#
# Options:
#   --profile <core|arah|demotic|arah-demotic>  Set default profile in ~/.config/arah-agent/config.toml
#   --version <vX.Y.Z>                          Pin an exact release tag (default: latest)
#   --prefix <dir>                              Install prefix (default: ~/.local)
#   --archive <path.tar.gz>                     Install from a local release tarball (offline / CI verify)
#   --checksums <SHA256SUMS>                    Verify --archive against a local SHA256SUMS file
#   --from-source                               Build directly from source with Cargo
#   --rollback                                  Restore the previous .old installation cleanly
#   --uninstall                                 Remove installed binaries (never touches ~/.arah-agent/ data)
#   -h, --help                                  Show this help message
set -eu

REPO="${ARAH_AGENT_REPO:-Hazqeel09/arah-agent}"
PREFIX="${ARAH_AGENT_PREFIX:-$HOME/.local}"
VERSION="${ARAH_AGENT_VERSION:-latest}"
DEFAULT_PROFILE="${ARAH_AGENT_PROFILE:-}"
LOCAL_ARCHIVE=""
LOCAL_CHECKSUMS=""
FROM_SOURCE=0
ROLLBACK=0
UNINSTALL=0

BIN_DIR="$PREFIX/bin"
SHARE_DIR="$PREFIX/share/arah-agent"
ROLLBACK_DIR="$PREFIX/share/arah-agent.old"
BINARIES="arah-agent arah-agent-bare arah-agent-arah arah-agent-demotic arah-agent-science"

log() { printf '[arah-agent install] %s\n' "$*"; }
die() { printf '[arah-agent install] ERROR: %s\n' "$*" >&2; exit 1; }

usage() {
  sed -n '2,17p' "$0" | sed 's/^# \{0,1\}//'
  exit 0
}

while [ $# -gt 0 ]; do
  case "$1" in
    --profile)
      shift; [ $# -gt 0 ] || die "--profile requires a value"
      DEFAULT_PROFILE="$1"
      ;;
    --version)
      shift; [ $# -gt 0 ] || die "--version requires a value"
      VERSION="$1"
      ;;
    --prefix)
      shift; [ $# -gt 0 ] || die "--prefix requires a value"
      PREFIX="$1"
      BIN_DIR="$PREFIX/bin"
      SHARE_DIR="$PREFIX/share/arah-agent"
      ROLLBACK_DIR="$PREFIX/share/arah-agent.old"
      ;;
    --archive)
      shift; [ $# -gt 0 ] || die "--archive requires a file path"
      LOCAL_ARCHIVE="$1"
      ;;
    --checksums)
      shift; [ $# -gt 0 ] || die "--checksums requires a file path"
      LOCAL_CHECKSUMS="$1"
      ;;
    --from-source) FROM_SOURCE=1 ;;
    --rollback) ROLLBACK=1 ;;
    --uninstall) UNINSTALL=1 ;;
    -h|--help) usage ;;
    *) die "unknown option: $1" ;;
  esac
  shift
done

guard_user_data() {
  case "$PREFIX" in
    *"/.arah-agent"*) die "refusing to install inside user session store ~/.arah-agent" ;;
  esac
}

guard_user_data

if [ "$UNINSTALL" -eq 1 ]; then
  for b in $BINARIES; do
    rm -f "$BIN_DIR/$b"
  done
  rm -rf "$SHARE_DIR" "$ROLLBACK_DIR"
  log "Uninstalled binaries from $BIN_DIR. User sessions/config in ~/.arah-agent and ~/.config/arah-agent were preserved."
  exit 0
fi

if [ "$ROLLBACK" -eq 1 ]; then
  [ -d "$ROLLBACK_DIR" ] || die "no rollback generation found at $ROLLBACK_DIR"
  TMP_SWAP="${SHARE_DIR}.swap.$$"
  rm -rf "$TMP_SWAP"
  if [ -d "$SHARE_DIR" ]; then
    mv "$SHARE_DIR" "$TMP_SWAP"
  fi
  mv "$ROLLBACK_DIR" "$SHARE_DIR"
  if [ -d "$TMP_SWAP" ]; then
    mv "$TMP_SWAP" "$ROLLBACK_DIR"
  fi
  mkdir -p "$BIN_DIR"
  for b in $BINARIES; do
    if [ -x "$SHARE_DIR/bin/$b" ]; then
      ln -sf "$SHARE_DIR/bin/$b" "$BIN_DIR/$b"
    fi
  done
  log "Rolled back cleanly to previous generation in $SHARE_DIR."
  exit 0
fi

detect_target() {
  os="$(uname -s)"
  arch="$(uname -m)"
  case "$os" in
    Linux) os_part="unknown-linux-gnu" ;;
    Darwin) os_part="apple-darwin" ;;
    *) die "unsupported OS: $os (use --from-source with Cargo)" ;;
  esac
  case "$arch" in
    x86_64|amd64) arch_part="x86_64" ;;
    aarch64|arm64) arch_part="aarch64" ;;
    *) die "unsupported architecture: $arch" ;;
  esac
  printf '%s-%s' "$arch_part" "$os_part"
}

verify_sha256() {
  file="$1"
  sums="$2"
  base="$(basename "$file")"
  expected="$(awk -v f="$base" '$2 == f || $2 == ("*" f) { print $1; exit }' "$sums")"
  [ -n "$expected" ] || die "checksum entry for $base not found in SHA256SUMS"
  if command -v sha256sum >/dev/null 2>&1; then
    actual="$(sha256sum "$file" | awk '{print $1}')"
  elif command -v shasum >/dev/null 2>&1; then
    actual="$(shasum -a 256 "$file" | awk '{print $1}')"
  else
    die "neither sha256sum nor shasum found to verify archive integrity"
  fi
  [ "$actual" = "$expected" ] || die "SHA-256 mismatch for $base (expected $expected, got $actual)"
}

publish_stage() {
  stage_dir="$1"
  mkdir -p "$BIN_DIR" "$(dirname "$SHARE_DIR")"
  if [ -d "$SHARE_DIR" ]; then
    rm -rf "$ROLLBACK_DIR"
    mv "$SHARE_DIR" "$ROLLBACK_DIR"
  fi
  mv "$stage_dir" "$SHARE_DIR"
  for b in $BINARIES; do
    if [ -x "$SHARE_DIR/bin/$b" ]; then
      ln -sf "$SHARE_DIR/bin/$b" "$BIN_DIR/$b"
    fi
  done
}

install_from_source() {
  if ! command -v cargo >/dev/null 2>&1; then
    if [ -x "$HOME/.cargo/bin/cargo" ]; then
      PATH="$HOME/.cargo/bin:$PATH"
      export PATH
    else
      log "Rust toolchain not found; installing rustup (minimal profile)..."
      curl -fsSL https://sh.rustup.rs | sh -s -- -y --profile minimal
      PATH="$HOME/.cargo/bin:$PATH"
      export PATH
    fi
  fi
  command -v git >/dev/null 2>&1 || die "git is required for --from-source installation"
  tmp_build="$(mktemp -d)"
  trap 'rm -rf "$tmp_build"' EXIT INT TERM
  log "Cloning https://github.com/${REPO}.git ..."
  if [ "$VERSION" = "latest" ]; then
    git clone --depth 1 "https://github.com/${REPO}.git" "$tmp_build/src"
  else
    git clone --depth 1 --branch "$VERSION" "https://github.com/${REPO}.git" "$tmp_build/src"
  fi
  log "Compiling native Rust release binaries (arah-agent, arah-agent-bare, arah-agent-arah, arah-agent-demotic, arah-agent-science)..."
  (cd "$tmp_build/src" && cargo build --release --package arah-cli)
  stage="$tmp_build/stage"
  mkdir -p "$stage/bin"
  for b in $BINARIES; do
    cp "$tmp_build/src/target/release/$b" "$stage/bin/$b"
    chmod 755 "$stage/bin/$b"
  done
  publish_stage "$stage"
}

install_prebuilt() {
  target="$(detect_target)"
  command -v curl >/dev/null 2>&1 || die "curl is required"
  command -v tar >/dev/null 2>&1 || die "tar is required"
  tmp_dl="$(mktemp -d)"
  trap 'rm -rf "$tmp_dl"' EXIT INT TERM

  if [ "$VERSION" = "latest" ]; then
    base_url="https://github.com/${REPO}/releases/latest/download"
  else
    base_url="https://github.com/${REPO}/releases/download/${VERSION}"
  fi
  archive="arah-agent-${target}.tar.gz"
  log "Fetching ${archive} from ${base_url} ..."
  if ! curl -fsSL "${base_url}/${archive}" -o "$tmp_dl/$archive" \
     || ! curl -fsSL "${base_url}/SHA256SUMS" -o "$tmp_dl/SHA256SUMS"; then
    log "Prebuilt release archive unavailable for ${target} (${VERSION}); falling back to native Cargo source build..."
    rm -rf "$tmp_dl"
    install_from_source
    return
  fi

  verify_sha256 "$tmp_dl/$archive" "$tmp_dl/SHA256SUMS"
  stage="$tmp_dl/stage"
  mkdir -p "$stage/bin"
  tar -xzf "$tmp_dl/$archive" -C "$stage/bin"
  for b in $BINARIES; do
    [ -f "$stage/bin/$b" ] && chmod 755 "$stage/bin/$b"
  done
  publish_stage "$stage"
}

install_local_archive() {
  [ -f "$LOCAL_ARCHIVE" ] || die "archive not found: $LOCAL_ARCHIVE"
  command -v tar >/dev/null 2>&1 || die "tar is required"
  if [ -n "$LOCAL_CHECKSUMS" ]; then
    [ -f "$LOCAL_CHECKSUMS" ] || die "checksums file not found: $LOCAL_CHECKSUMS"
    verify_sha256 "$LOCAL_ARCHIVE" "$LOCAL_CHECKSUMS"
  fi
  tmp_ext="$(mktemp -d)"
  trap 'rm -rf "$tmp_ext"' EXIT INT TERM
  stage="$tmp_ext/stage"
  mkdir -p "$stage/bin"
  tar -xzf "$LOCAL_ARCHIVE" -C "$stage/bin"
  for b in $BINARIES; do
    [ -f "$stage/bin/$b" ] && chmod 755 "$stage/bin/$b"
  done
  publish_stage "$stage"
}

if [ -n "$LOCAL_ARCHIVE" ]; then
  install_local_archive
elif [ "$FROM_SOURCE" -eq 1 ]; then
  install_from_source
else
  install_prebuilt
fi

if [ -n "$DEFAULT_PROFILE" ]; then
  if [ -x "$BIN_DIR/arah-agent" ] && "$BIN_DIR/arah-agent" set-profile "$DEFAULT_PROFILE" >/dev/null 2>&1; then
    log "Configured default profile '$DEFAULT_PROFILE' (preserving existing provider/settings)"
  else
    cfg_dir="${XDG_CONFIG_HOME:-$HOME/.config}/arah-agent"
    mkdir -p "$cfg_dir"
    if [ ! -f "$cfg_dir/config.toml" ]; then
      cat > "$cfg_dir/config.toml" <<EOF
[profile]
name = "$DEFAULT_PROFILE"
EOF
      log "Wrote default profile '$DEFAULT_PROFILE' to $cfg_dir/config.toml"
    fi
  fi
fi

log "Installed arah-agent binaries into $BIN_DIR:"
for b in $BINARIES; do
  [ -x "$BIN_DIR/$b" ] && log "  - $BIN_DIR/$b"
done

case ":${PATH}:" in
  *":${BIN_DIR}:"*) ;;
  *)
    log ""
    log "Add $BIN_DIR to your PATH:"
    log "  export PATH=\"$BIN_DIR:\$PATH\""
    ;;
esac

log "Run 'arah-agent +validate-config' or 'arah-agent inspect' to verify."
