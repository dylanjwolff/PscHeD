#!/usr/bin/env bash
set -euo pipefail

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
export PSCHED_WORKSPACE=${PSCHED_WORKSPACE:-"$(dirname "$script_dir")"}
export PSCHED_LIBC_MODE=glibc
exec "$PSCHED_WORKSPACE/libc-instrumentation/instrument-clang.sh" "$@"
