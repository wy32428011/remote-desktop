#!/usr/bin/env bash
set -euo pipefail

# RemoteDesktop macOS / Linux / Android / iOS 跨平台一键打包入口
# 示例:
#   ./scripts/package.sh doctor
#   ./scripts/package.sh build --platform macos --arch universal
#   ./scripts/package.sh build --platform linux
#   ./scripts/package.sh build --platform android --arch universal
#   ./scripts/package.sh build --platform ios

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
exec node "${SCRIPT_DIR}/package.mjs" "$@"
