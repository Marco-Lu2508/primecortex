#!/usr/bin/env bash
set -euo pipefail

# Bare-metal OpenCode-style CLI installer for PrimeCortex.
# Installs `primecortex` into ~/.local/bin (or $PRIMECORTEX_BIN_DIR).

REPO_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BIN_DIR="${PRIMECORTEX_BIN_DIR:-$HOME/.local/bin}"

echo "[primecortex] Building release binary..."
cargo build --release -p primecortex-cli --manifest-path "$REPO_DIR/Cargo.toml"

TARGET_DIR="${CARGO_TARGET_DIR:-$REPO_DIR/target}"
BIN_SRC="$TARGET_DIR/release/primecortex"
if [[ ! -x "$BIN_SRC" ]]; then
  echo "error: built binary not found at $BIN_SRC" >&2
  exit 1
fi

mkdir -p "$BIN_DIR"
install -m 0755 "$BIN_SRC" "$BIN_DIR/primecortex"

echo "[primecortex] Installed to $BIN_DIR/primecortex"
case ":$PATH:" in
  *":$BIN_DIR:"*) ;;
  *) echo "[primecortex] Add to PATH: export PATH=\"$BIN_DIR:\$PATH\"" ;;
esac
echo "[primecortex] Run 'primecortex' in any project directory to launch the terminal UI."
