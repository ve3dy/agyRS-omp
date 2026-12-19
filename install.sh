#!/usr/bin/env bash
set -euo pipefail

REPO="ve3dy/agyRS-omp"
INSTALL_DIR="${AGYRS_OMP_INSTALL_DIR:-$HOME/.omp/agent/agyrs-omp/plugin}"
VERSION="latest"
FROM_SOURCE=0
NO_LINK=0
UNINSTALL=0

usage() {
  cat <<'EOF'
Install or uninstall agyRS-omp for Oh-My-Pi (OMP).

Usage:
  install.sh [options]

Options:
  --version <tag>   Install a specific release tag (e.g. v0.1.0). Default: latest
  --dir <path>      Installation directory. Default: ~/.omp/agent/agyrs-omp/plugin
  --from-source     Clone and compile from source with cargo instead of downloading prebuilt binary
  --no-link         Skip running `omp plugin link`
  --uninstall       Remove installed plugin and unlink from OMP
  -h, --help        Show this help
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --version)
      VERSION="${2:?missing value for --version}"
      shift 2
      ;;
    --dir)
      INSTALL_DIR="${2:?missing value for --dir}"
      shift 2
      ;;
    --from-source)
      FROM_SOURCE=1
      shift
      ;;
    --no-link)
      NO_LINK=1
      shift
      ;;
    --uninstall)
      UNINSTALL=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "Unknown option: $1" >&2
      usage >&2
      exit 1
      ;;
  esac
done

log() {
  printf '[agyrs-omp] %s\n' "$*"
}

die() {
  printf '[agyrs-omp] Error: %s\n' "$*" >&2
  exit 1
}

if [[ "$UNINSTALL" -eq 1 ]]; then
  if command -v omp >/dev/null 2>&1; then
    omp plugin uninstall agyrs-omp >/dev/null 2>&1 || true
  fi
  if [[ -d "$INSTALL_DIR" ]]; then
    rm -rf "$INSTALL_DIR"
    log "Removed $INSTALL_DIR"
  else
    log "Nothing to remove at $INSTALL_DIR"
  fi
  log "Uninstalled agyRS-omp."
  exit 0
fi

detect_asset() {
  local os arch
  os="$(uname -s | tr '[:upper:]' '[:lower:]')"
  arch="$(uname -m)"
  case "$os" in
    darwin) os="darwin" ;;
    linux) os="linux" ;;
    *) echo ""; return ;;
  esac
  case "$arch" in
    arm64|aarch64) arch="arm64" ;;
    x86_64|amd64) arch="x64" ;;
    *) echo ""; return ;;
  esac
  echo "agyrs-omp-${os}-${arch}"
}

verify_sha256() {
  local file="$1"
  local expected="$2"
  local actual=""
  if command -v sha256sum >/dev/null 2>&1; then
    actual="$(sha256sum "$file" | awk '{print $1}')"
  elif command -v shasum >/dev/null 2>&1; then
    actual="$(shasum -a 256 "$file" | awk '{print $1}')"
  else
    log "Warning: neither sha256sum nor shasum found; skipping checksum verification."
    return 0
  fi
  actual="$(printf '%s' "$actual" | tr '[:upper:]' '[:lower:]')"
  expected="$(printf '%s' "$expected" | tr '[:upper:]' '[:lower:]')"
  if [[ "$actual" != "$expected" ]]; then
    die "SHA-256 mismatch for $(basename "$file"): expected $expected, got $actual"
  fi
}

verify_listed() {
  local sums_file="$1"
  local file="$2"
  local name="$3"
  [[ -f "$sums_file" ]] || return 0
  local expected
  expected="$(awk -v f="$name" '{ n=$2; sub(/^\*/, "", n); sub(/^\.\//, "", n); if (n == f) { print $1; exit } }' "$sums_file")"
  if [[ -z "$expected" ]]; then
    die "SHA256SUMS.txt is missing a checksum entry for ${name}"
  fi
  verify_sha256 "$file" "$expected"
}

install_from_source() {
  command -v git >/dev/null 2>&1 || die "git is required for source install."
  command -v cargo >/dev/null 2>&1 || die "Rust/cargo is required for source install (https://rustup.rs)."
  mkdir -p "$(dirname "$INSTALL_DIR")"
  if [[ -d "$INSTALL_DIR/.git" ]]; then
    log "Updating existing source checkout in $INSTALL_DIR..."
    git -C "$INSTALL_DIR" pull --ff-only
  else
    rm -rf "$INSTALL_DIR"
    log "Cloning https://github.com/${REPO}.git into $INSTALL_DIR..."
    git clone --depth 1 "https://github.com/${REPO}.git" "$INSTALL_DIR"
  fi
  log "Building release binary with cargo..."
  (cd "$INSTALL_DIR" && cargo build --release)
  BIN_PATH="$INSTALL_DIR/target/release/agyrs-omp"
}

validate_plugin_filename() {
  local fname="$1"
  if [[ -z "$fname" || "$fname" == .* || "$fname" == *".."* || "$fname" == *.test.js ]]; then
    return 1
  fi
  if [[ "$fname" =~ ^[a-zA-Z0-9._-]+\.js$ ]]; then
    return 0
  fi
  return 1
}

dedup_lines() {
  awk 'NF && !seen[$0]++'
}

install_from_release() {
  local asset="$1"
  local api_url
  if [[ "$VERSION" == "latest" ]]; then
    api_url="https://api.github.com/repos/${REPO}/releases/latest"
  else
    api_url="https://api.github.com/repos/${REPO}/releases/tags/${VERSION}"
  fi

  command -v curl >/dev/null 2>&1 || die "curl is required."

  local release_json
  if ! release_json="$(curl -fsSL -H 'Accept: application/vnd.github+json' "$api_url" 2>/dev/null)"; then
    return 1
  fi

  local tag bin_url manifest_url pkg_url sums_url
  tag="$(printf '%s' "$release_json" | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | head -n1)"
  bin_url="$(printf '%s' "$release_json" | grep -oE "https://[^\"]*/${asset}\"" | tr -d '"' | head -n1 || true)"
  manifest_url="$(printf '%s' "$release_json" | grep -oE "https://[^\"]*/plugin-manifest\.json\"" | tr -d '"' | head -n1 || true)"
  pkg_url="$(printf '%s' "$release_json" | grep -oE "https://[^\"]*/package\.json\"" | tr -d '"' | head -n1 || true)"
  sums_url="$(printf '%s' "$release_json" | grep -oE "https://[^\"]*/SHA256SUMS\.txt\"" | tr -d '"' | head -n1 || true)"

  if [[ -z "$bin_url" ]]; then
    return 1
  fi

  local tmpdir
  tmpdir="$(mktemp -d)"
  TMP_CLEANUP_DIR="$tmpdir"
  trap 'if [[ -n "${TMP_CLEANUP_DIR:-}" ]]; then rm -rf "$TMP_CLEANUP_DIR"; fi' EXIT

  log "Downloading agyRS-omp ${tag:-latest} (${asset})..."
  curl -fsSL "$bin_url" -o "$tmpdir/$asset"

  if [[ -n "$sums_url" ]]; then
    curl -fsSL "$sums_url" -o "$tmpdir/SHA256SUMS.txt"
    verify_listed "$tmpdir/SHA256SUMS.txt" "$tmpdir/$asset" "$asset"
  fi

  if [[ -n "$pkg_url" ]]; then
    curl -fsSL "$pkg_url" -o "$tmpdir/package.json"
    verify_listed "$tmpdir/SHA256SUMS.txt" "$tmpdir/package.json" "package.json"
  else
    [[ -n "$tag" ]] || die "Release metadata is missing tag_name and package.json asset."
    curl -fsSL "https://raw.githubusercontent.com/${REPO}/${tag}/package.json" -o "$tmpdir/package.json"
  fi

  local manifest_files=""
  local has_manifest=0
  if [[ -n "$manifest_url" ]]; then
    has_manifest=1
    curl -fsSL "$manifest_url" -o "$tmpdir/plugin-manifest.json"
    verify_listed "$tmpdir/SHA256SUMS.txt" "$tmpdir/plugin-manifest.json" "plugin-manifest.json"
    local files_section
    files_section="$(tr -d '\r\n' < "$tmpdir/plugin-manifest.json" | sed -n 's/.*"files"[[:space:]]*:[[:space:]]*\[\([^]]*\)\].*/\1/p')"
    if [[ -n "$files_section" ]]; then
      manifest_files="$(printf '%s' "$files_section" | grep -oE '"[^"]*"' | tr -d '"' | dedup_lines || true)"
    fi
    [[ -n "$manifest_files" ]] || die "plugin-manifest.json is malformed or lists no plugin files."
  else
    # Derive plugin module list from package.json `"files"` (`plugin/*.js`) when no manifest asset exists.
    local pkg_files_section
    pkg_files_section="$(tr -d '\r\n' < "$tmpdir/package.json" | sed -n 's/.*"files"[[:space:]]*:[[:space:]]*\[\([^]]*\)\].*/\1/p')"
    if [[ -n "$pkg_files_section" ]]; then
      manifest_files="$(printf '%s' "$pkg_files_section" | grep -oE '"(\./)?plugin/[^"]+\.js"' | tr -d '"' | sed 's|^\./||; s|^plugin/||' | grep -v '\.test\.js$' | dedup_lines || true)"
    fi
    if [[ -z "$manifest_files" ]]; then
      manifest_files="index.js"
    fi
  fi

  local has_index=0
  local plugin_file asset_name escaped_asset file_url
  while IFS= read -r plugin_file; do
    [[ -z "$plugin_file" ]] && continue
    validate_plugin_filename "$plugin_file" || die "Invalid plugin filename in manifest: $plugin_file"
    if [[ "$plugin_file" == "index.js" ]]; then
      has_index=1
    fi
    asset_name="plugin-${plugin_file}"
    escaped_asset="$(printf '%s' "$asset_name" | sed 's/\./\\./g')"
    file_url="$(printf '%s' "$release_json" | grep -oE "https://[^\"]*/${escaped_asset}\"" | tr -d '"' | head -n1 || true)"
    if [[ -n "$file_url" ]]; then
      curl -fsSL "$file_url" -o "$tmpdir/$asset_name"
      verify_listed "$tmpdir/SHA256SUMS.txt" "$tmpdir/$asset_name" "$asset_name"
    elif [[ "$has_manifest" -eq 1 ]]; then
      die "Release ${tag:-unknown} is missing required plugin asset ${asset_name} listed in plugin-manifest.json"
    else
      [[ -n "$tag" ]] || die "Release metadata is missing tag_name and plugin asset ${asset_name}."
      curl -fsSL "https://raw.githubusercontent.com/${REPO}/${tag}/plugin/${plugin_file}" -o "$tmpdir/$asset_name"
    fi
  done <<EOF
$manifest_files
EOF

  [[ "$has_index" -eq 1 ]] || die "Plugin manifest must include index.js."

  mkdir -p "$INSTALL_DIR/bin"
  local stage_plugin="$INSTALL_DIR/.plugin-stage-$$"
  local backup_plugin="$INSTALL_DIR/.plugin-backup-$$"
  local stage_bin="$INSTALL_DIR/bin/.agyrs-omp-stage-$$"
  local stage_pkg="$INSTALL_DIR/.package.json-stage-$$"
  rm -rf "$stage_plugin" "$backup_plugin" "$stage_bin" "$stage_pkg"
  mkdir -p "$stage_plugin"

  cp "$tmpdir/$asset" "$stage_bin"
  chmod +x "$stage_bin"
  cp "$tmpdir/package.json" "$stage_pkg"
  while IFS= read -r plugin_file; do
    [[ -z "$plugin_file" ]] && continue
    cp "$tmpdir/plugin-${plugin_file}" "$stage_plugin/${plugin_file}"
  done <<EOF
$manifest_files
EOF

  local had_plugin=0
  if [[ -d "$INSTALL_DIR/plugin" ]]; then
    had_plugin=1
    mv "$INSTALL_DIR/plugin" "$backup_plugin"
  fi
  if ! mv "$stage_plugin" "$INSTALL_DIR/plugin"; then
    if [[ "$had_plugin" -eq 1 ]]; then
      mv "$backup_plugin" "$INSTALL_DIR/plugin" 2>/dev/null || true
    fi
    rm -rf "$stage_plugin" "$stage_bin" "$stage_pkg"
    die "Failed to move staged plugin directory into place."
  fi
  if ! mv "$stage_pkg" "$INSTALL_DIR/package.json" || ! mv "$stage_bin" "$INSTALL_DIR/bin/agyrs-omp"; then
    rm -rf "$INSTALL_DIR/plugin" "$stage_bin" "$stage_pkg"
    if [[ "$had_plugin" -eq 1 ]]; then
      mv "$backup_plugin" "$INSTALL_DIR/plugin" 2>/dev/null || true
    fi
    die "Failed to commit updated binary or package.json."
  fi
  rm -rf "$backup_plugin" "$tmpdir"
  TMP_CLEANUP_DIR=""
  BIN_PATH="$INSTALL_DIR/bin/agyrs-omp"
  return 0
}

BIN_PATH=""
ASSET="$(detect_asset)"

if [[ "$FROM_SOURCE" -eq 1 || -z "$ASSET" ]]; then
  install_from_source
else
  if ! install_from_release "$ASSET"; then
    log "No prebuilt release binary found for ${ASSET}; falling back to source build..."
    install_from_source
  fi
fi

if [[ "$NO_LINK" -eq 0 ]]; then
  if command -v omp >/dev/null 2>&1; then
    log "Linking plugin into Oh-My-Pi (omp plugin link)..."
    omp plugin link "$INSTALL_DIR"
  else
    log "Note: 'omp' not found in PATH. Once installed, run: omp plugin link \"$INSTALL_DIR\""
  fi
fi

if command -v agy >/dev/null 2>&1 || [[ -x "$HOME/.local/bin/agy" ]]; then
  log "Verifying Antigravity ACP and caching models..."
  "$BIN_PATH" doctor >/dev/null 2>&1 && log "Model cache ready!" || log "Note: run 'agy login' or '/agyrs login' to authenticate with Antigravity."
fi

log "Installed successfully! Start OMP with:"
printf '  omp --model antigravity-acp/gemini-4-neon\n'
