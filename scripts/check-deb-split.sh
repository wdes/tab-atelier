#!/usr/bin/env bash
# SPDX-License-Identifier: MPL-2.0
#
# Fail unless the built .debs agree on who owns /usr/bin/catbus-agent.
#
#     scripts/check-deb-split.sh                 # target/debian/*.deb
#     scripts/check-deb-split.sh path/to/*.deb
#
# catbus-agent is its own package. The two app packages depend on it and must
# not ship the binary; the agent package must be allowed to take the file over
# from older app packages, or apt refuses the upgrade with "trying to overwrite
# /usr/bin/catbus-agent, which is also in package tab-atelier".
#
# This checks the packages that were actually built, which is the only place a
# wrong `cargo deb` invocation, a stale asset entry or a lost Replaces shows up.
# tests/deb_package_split.rs checks the same policy in the manifests, offline.

set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
cd "$here/.."

debs=("$@")
if [ ${#debs[@]} -eq 0 ]; then
    shopt -s nullglob
    debs=(target/debian/*.deb)
    shopt -u nullglob
fi
if [ ${#debs[@]} -eq 0 ]; then
    echo "check-deb-split: no .deb to check (build them first)" >&2
    exit 2
fi

fail=0
naming() { # naming <deb> -> the single line of `dpkg-deb -f` asked for
    dpkg-deb -f "$1" "$2"
}

agent=""
apps=()
for deb in "${debs[@]}"; do
    case "$(basename "$deb")" in
        catbus-agent_*) agent="$deb" ;;
        tab-atelier_*|tab-atelier-headless_*) apps+=("$deb") ;;
    esac
done

if [ -z "$agent" ]; then
    echo "check-deb-split: no catbus-agent_*.deb among ${#debs[@]} packages" >&2
    fail=1
fi
if [ ${#apps[@]} -eq 0 ]; then
    echo "check-deb-split: no tab-atelier app package among ${#debs[@]} packages" >&2
    fail=1
fi

# The binary must come from exactly one package.
if [ -n "$agent" ]; then
    if dpkg-deb -c "$agent" | grep -qE ' (\./)?usr/bin/catbus-agent$'; then
        printf '%-46s ships usr/bin/catbus-agent\n' "$(basename "$agent")"
    else
        printf '%-46s MISSING usr/bin/catbus-agent\n' "$(basename "$agent")" >&2
        fail=1
    fi

    repl="$(naming "$agent" Replaces || true)"
    brks="$(naming "$agent" Breaks || true)"
    case "$repl" in
        *tab-atelier*) : ;;
        *) echo "check-deb-split: catbus-agent lacks Replaces on tab-atelier" >&2; fail=1 ;;
    esac
    case "$brks" in
        *tab-atelier*) : ;;
        *) echo "check-deb-split: catbus-agent lacks Breaks on tab-atelier" >&2; fail=1 ;;
    esac
    # A Breaks without the '~' would match 0.7.0~nightly too, and the new app
    # package depends on this one - a package that breaks its own dependency
    # makes apt drop one of them.
    if printf '%s' "$brks" | grep -qE 'tab-atelier[^,]*\(<< *[0-9]+\.[0-9]+\.[0-9]+\)'; then
        echo "check-deb-split: Breaks bound must end in ~ (got: $brks)" >&2
        fail=1
    fi
    # It is a foreground tool: no service, no conffiles, no maintainer scripts.
    if [ -n "$(naming "$agent" Conflicts || true)" ]; then
        echo "check-deb-split: catbus-agent must not Conflict with anything" >&2
        fail=1
    fi
    if dpkg-deb -c "$agent" | grep -qE ' (\./)?(etc|usr/lib/systemd)/'; then
        echo "check-deb-split: catbus-agent ships /etc or a systemd unit" >&2
        fail=1
    fi
fi

for deb in "${apps[@]}"; do
    base="$(basename "$deb")"
    if dpkg-deb -c "$deb" | grep -qE ' (\./)?usr/bin/catbus-agent$'; then
        printf '%-46s STILL ships usr/bin/catbus-agent\n' "$base" >&2
        fail=1
    fi
    if naming "$deb" Depends | grep -q 'catbus-agent'; then
        printf '%-46s depends on catbus-agent\n' "$base"
    else
        printf '%-46s does NOT depend on catbus-agent\n' "$base" >&2
        fail=1
    fi
done

# One release, one version for the repo-wide packages: the app packages pin the
# agent with (>= X~). source-stove is an independently versioned package
# (0.0.1-dev) and does not depend on catbus-agent, so it is excluded.
versions="$(for deb in "${debs[@]}"; do
    case "$(basename "$deb")" in
        source-stove_*) continue ;;
    esac
    naming "$deb" Version
done | sort -u)"
if [ "$(printf '%s\n' "$versions" | wc -l)" -ne 1 ]; then
    echo "check-deb-split: packages disagree on Version:" >&2
    printf '  %s\n' $versions >&2
    fail=1
fi

if [ "$fail" -ne 0 ]; then
    echo "check-deb-split: the package split is inconsistent" >&2
    exit 1
fi
echo "check-deb-split: ok (agent owns the binary, apps depend on it)"
