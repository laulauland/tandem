#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
PREFIX="${PREFIX:-/usr/local/bin}"
ENV_FILE="${TANDEM_ENV_FILE:-/etc/tandem/host.env}"
TAILSCALE_SOCKET="${TANDEM_TAILSCALE_SOCKET:-/var/run/tailscale/tailscaled.sock}"

if [ "$(id -u)" -eq 0 ]; then
  echo "warning: running install-host.sh as root builds cargo artifacts as root; prefer running as an ordinary user (sudo is used only when copying binaries into ${PREFIX})." >&2
fi

cd "${REPO_ROOT}"
cargo build --locked --release -p jj-tandem --bins

install_parent="${PREFIX}"
while [ ! -e "${install_parent}" ] && [ "${install_parent}" != "/" ]; do
  install_parent="$(dirname "${install_parent}")"
done

if [ "$(id -u)" -eq 0 ] || [ -w "${install_parent}" ]; then
  install -d -m 0755 "${PREFIX}"
  install -m 0755 target/release/tandem "${PREFIX}/tandem"
  install -m 0755 target/release/td "${PREFIX}/td"
else
  echo "Installing binaries into ${PREFIX} (sudo required only for copying)..."
  sudo install -d -m 0755 "${PREFIX}"
  sudo install -m 0755 target/release/tandem "${PREFIX}/tandem"
  sudo install -m 0755 target/release/td "${PREFIX}/td"
fi

echo "Installed tandem and td to ${PREFIX}"

if [ -e "${ENV_FILE}" ]; then
  echo "Keeping existing ${ENV_FILE}"
else
  echo "No ${ENV_FILE} found; copy deploy/self-hosted/host.env.example to ${ENV_FILE} with mode 0600."
fi
echo "Persistent host state (/var/lib/tandem) is managed by systemd StateDirectory=tandem."

if [ -S "${TAILSCALE_SOCKET}" ]; then
  if [ -r "${TAILSCALE_SOCKET}" ] && [ -w "${TAILSCALE_SOCKET}" ]; then
    echo "Tailscale socket check passed: ${TAILSCALE_SOCKET}"
  else
    echo "warning: current user lacks read/write access to ${TAILSCALE_SOCKET}; ensure the tandem service user can access it."
  fi
else
  echo "warning: Tailscale socket not found at ${TAILSCALE_SOCKET}"
fi
