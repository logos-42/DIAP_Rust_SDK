#!/bin/sh
# Universal DIAP installer for any agent (Codex, OpenCode, Claude Code, DeepSeek harness, ...).
# Installs the DIAP core + MCP server + CLI into $DIAP_HOME and, when Hermes is
# present, installs the native hermes-diap plugin too.
# Re-run this script to update; it always uses the same repository version.
set -eu

REPO_URL=${DIAP_REPO_URL:-https://github.com/logos-42/DIAP_Rust_SDK}
REF=${DIAP_REF:-master}
DEST=${DIAP_HOME:-$HOME/.diap-agent}
BIN=${DIAP_BIN_DIR:-$HOME/.local/bin}
PYTHON=${DIAP_PYTHON:-python3}

say() { printf '%s\n' "==> $*"; }
die() { printf '%s\n' "error: $*" >&2; exit 1; }

if [ "${1:-}" = "--check-update" ]; then
    command -v git >/dev/null 2>&1 || die "git not found"
    export GIT_TERMINAL_PROMPT=0 GIT_HTTP_LOW_SPEED_LIMIT=1 GIT_HTTP_LOW_SPEED_TIME=15
    local_ver=$(cat "$DEST/VERSION" 2>/dev/null || printf 'unknown')
    remote_sha=$(git ls-remote "$REPO_URL" "refs/heads/$REF" 2>/dev/null | cut -f1 | cut -c1-7 || true)
    latest_tag=$(git ls-remote --tags --refs --sort=-v:refname "$REPO_URL" 2>/dev/null | sed 's|.*refs/tags/||' | tail -n 1 || true)
    [ -n "$remote_sha" ] || die "cannot reach $REPO_URL"
    if [ "$local_ver" = "$remote_sha" ]; then
        say "up to date: $local_ver (latest tag: ${latest_tag:-none})"
    else
        say "update available: local=$local_ver remote=$remote_sha (latest tag: ${latest_tag:-none})"
        say "re-run the installer to update: sh $0"
    fi
    exit 0
fi

command -v "$PYTHON" >/dev/null 2>&1 || die "$PYTHON not found"
command -v git >/dev/null 2>&1 || die "git not found"

TMP=$(mktemp -d 2>/dev/null || mktemp -d -t diap-install)
cleanup() { rm -rf "$TMP"; }
trap cleanup EXIT INT TERM

# If this script is run from a checkout, use it; otherwise clone the repo.
SCRIPT_DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
if [ -f "$SCRIPT_DIR/diap_service.py" ] && [ -d "$SCRIPT_DIR/../hermes-diap" ]; then
    SRC="$SCRIPT_DIR"
else
    say "Cloning $REPO_URL ($REF)"
    git clone --depth 1 --branch "$REF" "$REPO_URL" "$TMP/repo" >/dev/null 2>&1 || \
        git clone --depth 1 "$REPO_URL" "$TMP/repo" >/dev/null 2>&1 || die "git clone failed"
    SRC="$TMP/repo/integrations/diap-agent"
fi

[ -f "$SRC/diap_service.py" ] || die "diap-agent sources not found at $SRC"

say "Installing DIAP core to $DEST"
mkdir -p "$DEST/hermes_diap" "$BIN"
cp "$SRC/diap_service.py" "$SRC/diap_mcp.py" "$SRC/diap_cli.py" "$SRC/diap_bridge.py" "$DEST/"
cp "$SRC/../hermes-diap/"*.py "$DEST/hermes_diap/"
VERSION_STR=""
repo_root=$(CDPATH= cd -- "$SRC/../.." 2>/dev/null && pwd || true)
if [ -n "$repo_root" ] && [ -d "$repo_root/.git" ]; then
    VERSION_STR=$(git -C "$repo_root" rev-parse --short HEAD 2>/dev/null || true)
fi
[ -n "$VERSION_STR" ] || VERSION_STR="unknown"
printf '%s\n' "$VERSION_STR" > "$DEST/VERSION"

if [ ! -x "$DEST/venv/bin/python" ]; then
    say "Creating Python environment"
    "$PYTHON" -m venv "$DEST/venv" || die "venv creation failed"
fi
if ! "$DEST/venv/bin/python" -c 'import iroh, cryptography' >/dev/null 2>&1; then
    say "Installing iroh==0.31.0 and cryptography"
    "$DEST/venv/bin/pip" install --quiet --upgrade pip >/dev/null 2>&1 || true
    "$DEST/venv/bin/pip" install --quiet 'iroh==0.31.0' 'cryptography' || die "pip install iroh==0.31.0 cryptography failed"
fi

cat > "$BIN/diap-mcp" <<EOF
#!/bin/sh
exec "$DEST/venv/bin/python" "$DEST/diap_mcp.py" "\$@"
EOF
cat > "$BIN/diap" <<EOF
#!/bin/sh
exec "$DEST/venv/bin/python" "$DEST/diap_cli.py" "\$@"
EOF
cat > "$BIN/diap-bridge" <<EOF
#!/bin/sh
exec "$DEST/venv/bin/python" "$DEST/diap_bridge.py" "\$@"
EOF
chmod +x "$BIN/diap-mcp" "$BIN/diap" "$BIN/diap-bridge"

if command -v hermes >/dev/null 2>&1; then
    say "Hermes detected; installing/updating hermes-diap plugin"
    hermes plugins install 'logos-42/DIAP_Rust_SDK/integrations/hermes-diap' --yes-deps --enable --force >/dev/null 2>&1 || \
        say "hermes-diap install skipped (run: hermes plugins install logos-42/DIAP_Rust_SDK/integrations/hermes-diap --yes-deps --enable)"
fi

say "Installed: $BIN/diap and $BIN/diap-mcp"
say "Next: set DIAP_IDENTITY_FILE and DIAP_PEERS, then run: diap address"
say "MCP clients should launch: $BIN/diap-mcp"
say "Re-run this installer to update; all agents share this one version."
