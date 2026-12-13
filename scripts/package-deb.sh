#!/usr/bin/env bash
# SPDX-License-Identifier: MPL-2.0
#
# package-deb.sh — build the Debian packages.
#
# Always name the package: a bare `cargo deb` can package the wrong crate.
#
# This builds the app AND catbus-agent, because the app debs depend on
# `catbus-agent (>= 0.7.0~)` and no longer bundle the binary. `cargo deb -p
# tab-atelier` on its own now produces a .deb apt cannot install; the two go
# together in one transaction:
#
#   sudo apt install ./target/debian/catbus-agent_*.deb ./target/debian/tab-atelier_*.deb
#
# Arguments are forwarded to the app build only: a `--variant headless` belongs
# to tab-atelier and would be rejected by the agent crate.
#
#   scripts/package-deb.sh
#
# Minutes of work: run it as a background command.
#
# Exit: 0 both .debs were written under target/debian/, 1 either was not.
set -uo pipefail
cd "$(dirname "$0")/.." || exit 2
# shellcheck source=scripts/lib/toolchain.sh
. scripts/lib/toolchain.sh

printf '=== cargo deb -p catbus-agent\n'
if cargo deb -p catbus-agent; then
  printf '=== cargo deb -p tab-atelier\n'
  if cargo deb -p tab-atelier "$@"; then
    printf '%s\n' '--- ok: package-deb'
    find target/debian -maxdepth 1 -name '*.deb' 2>/dev/null | tail -3
  else
    printf '%s\n' '--- FAILED: package-deb (tab-atelier)' >&2
    exit 1
  fi
else
  printf '%s\n' '--- FAILED: package-deb (catbus-agent)' >&2
  exit 1
fi
