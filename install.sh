#!/usr/bin/env sh
set -eu

# LinShun cross-distro installer (Fedora 44, Debian 13, Ubuntu, Arch, etc.)
# Local usage:
#   ./install.sh
# Remote one-command usage:
#   curl -fsSL https://raw.githubusercontent.com/libo0118/linshun/main/install.sh | sh

REPO="${LINSHUN_REPO:-libo0118/linshun}"
VERSION="${LINSHUN_VERSION:-latest}"
PLUGIN_DIR="${HOME}/.gemini/config/plugins/linshun"
BIN_DIR="${HOME}/.local/bin"

SCRIPT_DIR=""
case "$0" in
  */*|*.sh)
    if [ -f "$0" ]; then
      SCRIPT_DIR="$(CDPATH= cd -P "$(dirname "$0")" && pwd -P)"
    fi
    ;;
esac

BIN_SRC=""
PLUGIN_SRC=""
TMP_DIR=""

cleanup() {
  if [ -n "${TMP_DIR}" ] && [ -d "${TMP_DIR}" ]; then
    rm -rf "${TMP_DIR}"
  fi
}
trap cleanup EXIT INT TERM

if [ -n "${SCRIPT_DIR}" ]; then
  if [ -x "${SCRIPT_DIR}/bin/linshun" ]; then
    BIN_SRC="${SCRIPT_DIR}/bin/linshun"
  elif [ -x "${SCRIPT_DIR}/target/x86_64-unknown-linux-musl/release/linshun" ]; then
    BIN_SRC="${SCRIPT_DIR}/target/x86_64-unknown-linux-musl/release/linshun"
  elif [ -x "${SCRIPT_DIR}/target/release/linshun" ]; then
    BIN_SRC="${SCRIPT_DIR}/target/release/linshun"
  fi
  if [ -f "${SCRIPT_DIR}/plugin/plugin.json" ]; then
    PLUGIN_SRC="${SCRIPT_DIR}/plugin"
  elif [ -f "${SCRIPT_DIR}/plugin.json" ]; then
    PLUGIN_SRC="${SCRIPT_DIR}"
  fi
fi

# Remote download mode when executed via `curl ... | sh` or without a local binary
if [ -z "${BIN_SRC}" ] || [ -z "${PLUGIN_SRC}" ]; then
  ARCH="$(uname -m)"
  if [ "${ARCH}" != "x86_64" ] && [ "${ARCH}" != "amd64" ]; then
    echo "Error: prebuilt static binary currently targets x86_64 (detected: ${ARCH}). Build from source with Cargo." >&2
    exit 1
  fi
  ASSET="linshun-linux-x86_64.tar.gz"
  if [ "${VERSION}" = "latest" ]; then
    BASE_URL="https://github.com/${REPO}/releases/latest/download"
  else
    BASE_URL="https://github.com/${REPO}/releases/download/${VERSION}"
  fi

  TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/linshun-install.XXXXXX")"
  echo "Downloading ${ASSET} from ${BASE_URL}..."
  curl -fsSL "${BASE_URL}/${ASSET}" -o "${TMP_DIR}/${ASSET}"

  if curl -fsSL "${BASE_URL}/SHA256SUMS" -o "${TMP_DIR}/SHA256SUMS" 2>/dev/null; then
    if command -v sha256sum >/dev/null 2>&1; then
      (cd "${TMP_DIR}" && grep " ${ASSET}\$" SHA256SUMS | sha256sum -c - >/dev/null)
      echo "SHA256 checksum verified."
    fi
  fi

  tar -xzf "${TMP_DIR}/${ASSET}" -C "${TMP_DIR}"
  BIN_SRC="${TMP_DIR}/linshun-linux-x86_64/bin/linshun"
  PLUGIN_SRC="${TMP_DIR}/linshun-linux-x86_64/plugin"
fi

if [ ! -x "${BIN_SRC}" ] || [ ! -f "${PLUGIN_SRC}/plugin.json" ]; then
  echo "Error: failed to locate LinShun binary or plugin manifest." >&2
  exit 1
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
