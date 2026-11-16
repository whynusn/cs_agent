#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."
TARGET="x86_64-pc-windows-msvc"
VERSION="1.0.0"
PACKAGE_DIR="dist/csagent-native-${VERSION}-win-x64"

rustup target add "${TARGET}"
cargo fmt --all -- --check
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo xwin build --release --target "${TARGET}" \
  -p csagent-proto -p csagent-agent -p csagent-collector

rm -rf "${PACKAGE_DIR}"
mkdir -p "${PACKAGE_DIR}"
cp "target/${TARGET}/release/csagent-agent.exe" "${PACKAGE_DIR}/"
cp "target/${TARGET}/release/csagent-collector.exe" "${PACKAGE_DIR}/"
cp "csagent-collector/collector.ini.example" "${PACKAGE_DIR}/"
cp scripts/windows/*.cmd "${PACKAGE_DIR}/"
cp scripts/windows/*.vbs "${PACKAGE_DIR}/"
cp scripts/windows/*.ps1 "${PACKAGE_DIR}/"
cp README.md "${PACKAGE_DIR}/"

echo "Packaged: ${PACKAGE_DIR}"
