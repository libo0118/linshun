#!/usr/bin/env sh
set -eu

# LinShun cross-distro installer (Fedora 44, Debian 13, Ubuntu, Arch, etc.)
# Installs the static musl binary + Antigravity plugin bundle cleanly in user space (no root required).

SCRIPT_DIR="$(CDPATH= cd -P "$(dirname "$0")" && pwd -P)"
PLUGIN_DIR="${HOME}/.gemini/config/plugins/linshun"
BIN_DIR="${HOME}/.local/bin"

BIN_SRC=""
if [ -x "${SCRIPT_DIR}/bin/linshun" ]; then
  BIN_SRC="${SCRIPT_DIR}/bin/linshun"
elif [ -x "${SCRIPT_DIR}/target/x86_64-unknown-linux-musl/release/linshun" ]; then
  BIN_SRC="${SCRIPT_DIR}/target/x86_64-unknown-linux-musl/release/linshun"
elif [ -x "${SCRIPT_DIR}/target/release/linshun" ]; then
  BIN_SRC="${SCRIPT_DIR}/target/release/linshun"
else
  echo "Error: compiled 'linshun' binary not found." >&2
  echo "Build it first with: cargo build --release --target x86_64-unknown-linux-musl" >&2
  exit 1
fi

PLUGIN_SRC="${SCRIPT_DIR}/plugin"
if [ ! -f "${PLUGIN_SRC}/plugin.json" ]; then
  PLUGIN_SRC="${SCRIPT_DIR}"
fi

mkdir -p "${PLUGIN_DIR}/bin" "${PLUGIN_DIR}/rules" "${PLUGIN_DIR}/assets" "${BIN_DIR}"

# Stop running daemon before replacing binary
if [ -x "${PLUGIN_DIR}/bin/linshun" ]; then
  "${PLUGIN_DIR}/bin/linshun" shutdown >/dev/null 2>&1 || true
fi

cp -f "${BIN_SRC}" "${PLUGIN_DIR}/bin/linshun"
chmod +x "${PLUGIN_DIR}/bin/linshun"
cp -f "${PLUGIN_SRC}/plugin.json" "${PLUGIN_DIR}/plugin.json"
cp -f "${PLUGIN_SRC}/mcp_config.json" "${PLUGIN_DIR}/mcp_config.json"
cp -f "${PLUGIN_SRC}/rules/AGENTS.md" "${PLUGIN_DIR}/rules/AGENTS.md"
cp -f "${PLUGIN_SRC}/assets/logo.svg" "${PLUGIN_DIR}/assets/logo.svg"

ln -sfn "${PLUGIN_DIR}/bin/linshun" "${BIN_DIR}/linshun"

echo "Installed LinShun plugin to ${PLUGIN_DIR}"
echo "Linked CLI binary to ${BIN_DIR}/linshun"

if command -v agy >/dev/null 2>&1; then
  if agy plugin validate --strict "${PLUGIN_DIR}" >/dev/null 2>&1; then
    echo "agy plugin validate --strict: PASSED"
  else
    echo "Warning: agy plugin validate reported issues:" >&2
    agy plugin validate --strict "${PLUGIN_DIR}" || true
  fi
  if agy plugin enable linshun >/dev/null 2>&1; then
    echo "Enabled plugin 'linshun' via agy CLI."
  else
    echo "Note: enable 'linshun' in Antigravity Customizations UI."
  fi
fi

# Install systemd --user service when available (works on Fedora 44 & Debian 13)
if [ "${LINSHUN_NO_SERVICE:-0}" != "1" ]; then
  "${PLUGIN_DIR}/bin/linshun" install-service || true
fi

# Check Linux inotify watch limit
if [ -r /proc/sys/fs/inotify/max_user_watches ]; then
  MAX_W="$(cat /proc/sys/fs/inotify/max_user_watches)"
  if [ "${MAX_W}" -lt 131072 ]; then
    echo "Tip: fs.inotify.max_user_watches is ${MAX_W}. For large directory trees on Debian/Fedora, consider:"
    echo "  echo 'fs.inotify.max_user_watches=524288' | sudo tee /etc/sysctl.d/99-linshun.conf && sudo sysctl --system"
  fi
fi

echo "Done! Start a new Antigravity session to activate the 'linshun' MCP tools."
