#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."
WIN_HOST="${WIN_HOST:-127.0.0.1}"
WIN_PORT="${WIN_PORT:-2222}"
WIN_USER="${WIN_USER:-wangyu}"
WIN_TARGET_DIR="${WIN_TARGET_DIR:-C:/Users/wangyu/Desktop/cs-agent-native-1.0.0-win-x64}"

./scripts/build-windows.sh
PACKAGE_DIR="dist/csagent-native-1.0.0-win-x64"

ssh -p "${WIN_PORT}" "${WIN_USER}@${WIN_HOST}" \
  "powershell -NoProfile -Command \"New-Item -ItemType Directory -Force -Path '${WIN_TARGET_DIR}' | Out-Null\""
scp -P "${WIN_PORT}" "${PACKAGE_DIR}"/* "${WIN_USER}@${WIN_HOST}:${WIN_TARGET_DIR}/"

echo "Deployed to ${WIN_USER}@${WIN_HOST}:${WIN_PORT} -> ${WIN_TARGET_DIR}"
