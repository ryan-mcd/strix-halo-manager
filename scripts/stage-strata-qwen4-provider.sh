#!/usr/bin/env bash
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
exec bash "$root/scripts/stage-strata-provider.sh" "${1:?Usage: $0 BUILD_CONTEXT [ARCHIVE_DIRECTORY]}" "${2:-}" qwen4
