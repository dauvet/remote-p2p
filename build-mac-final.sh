#!/usr/bin/env bash
set -euo pipefail
ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BUILD_PROFILE=release exec "$ROOT_DIR/build-mac-ex.sh" "$@"
