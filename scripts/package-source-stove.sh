#!/usr/bin/env bash
# SPDX-License-Identifier: MPL-2.0
#
# package-source-stove.sh — build the generated web UI, then the source-stove
# Debian package. Extra arguments are forwarded to `cargo deb`.
set -euo pipefail
cd "$(dirname "$0")/.." || exit 2
# shellcheck source=scripts/lib/toolchain.sh
. scripts/lib/toolchain.sh
scripts/source-stove-web-build.sh
cargo deb -p source-stove "$@"
