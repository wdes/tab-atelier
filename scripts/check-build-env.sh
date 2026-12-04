#!/usr/bin/env bash
# SPDX-License-Identifier: MPL-2.0
#
# Fail unless THIS machine's glibc is one we are willing to link packages
# against.
#
#     scripts/check-build-env.sh
#
# Run it as the first step of any job that builds a .deb. It reads the machine
# it is actually on, so it cannot be fooled by a workflow file that says the
# right thing while the runner quietly moved on - which is exactly what
# happened when `ubuntu-latest` became glibc 2.43 and the nightly stopped
# installing anywhere.
#
# scripts/check-deb-glibc.sh then checks the artifact this machine produced;
# between them the floor is verified from both ends.

set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
# shellcheck source=scripts/libc-floor.conf
. "$here/libc-floor.conf"

# glibc version, from the loader itself rather than from /etc/os-release: two
# distributions can share a codename story, but only one libc does the linking.
#
# Deliberately not `ldd --version | head -1`. `ldd` writes two lines, `head`
# exits after the first, and the writer's SIGPIPE becomes the pipeline's status
# under `set -o pipefail` — a race that passed on a laptop and failed the build
# with exit 141. `awk` reads to end of input, so there is no early close.
glibc="$(ldd --version 2>/dev/null | awk 'NR == 1 { print $NF }')"
if ! printf '%s' "$glibc" | grep -qE '^[0-9]+\.[0-9]+$'; then
    echo "check-build-env: cannot determine the glibc version from \`ldd --version\`" >&2
    echo "  output was: $(ldd --version 2>&1 | awk 'NR == 1')" >&2
    exit 2
fi

if [ -r /etc/os-release ]; then
    # shellcheck disable=SC1091
    . /etc/os-release
    os="${PRETTY_NAME:-unknown}"
else
    os="unknown (no /etc/os-release)"
fi

printf 'check-build-env: %s, glibc %s (ceiling %s)' "$os" "$glibc" "$DEB_GLIBC_CEILING"

if dpkg --compare-versions "$glibc" gt "$DEB_GLIBC_CEILING"; then
    printf ' FAIL\n'
    echo "  a package linked here would demand libc6 (>= $glibc)" >&2
    echo "  .debs may require at most $DEB_GLIBC_CEILING (Debian trixie)" >&2
    echo "  build in one of: $(printf '%s\n' $DEB_BUILD_IMAGES | cut -d= -f1 | tr '\n' ' ')" >&2
    exit 1
fi

printf ' ok\n'
