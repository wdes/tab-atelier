#!/usr/bin/env bash
# SPDX-License-Identifier: MPL-2.0
#
# Fail if a .deb needs a glibc newer than the oldest Debian we ship to.
#
#     scripts/check-deb-glibc.sh                 # target/debian/*.deb
#     scripts/check-deb-glibc.sh path/to/*.deb   # explicit
#
# THE FLOOR IS SET BY THE BUILD MACHINE, NOT BY RUST. cargo-deb derives
# `libc6 (>= X)` from the symbol versions the linked binary actually needs, and
# those come from the glibc that did the linking. A binary linked on a runner
# with glibc 2.43 binds `sinf@GLIBC_2.43`, and the .deb then refuses to install
# on trixie (2.41) even though every symbol it calls has existed since 2.2.5.
# Pinning the Rust version does not move that floor; pinning the image does.
#
# So this checks two things per package, and takes the worse of them:
#
#   1. what the control file CLAIMS (`libc6 (>= X)` in Depends), which is what
#      apt enforces at install time;
#   2. what the shipped binaries actually NEED (max `GLIBC_X.Y` symbol version),
#      which is what breaks if the declared floor is ever loosened by hand.
#
# The ceiling comes from scripts/libc-floor.conf, the same file the build-env
# check and tests/deb_glibc_floor.rs read. This script guards the packages CI
# actually built; tests/deb_glibc_floor.rs guards the policy that produced them,
# offline and cheaply.

set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
# shellcheck source=scripts/libc-floor.conf
. "$here/libc-floor.conf"
CEILING="${DEB_GLIBC_CEILING:?libc-floor.conf must define DEB_GLIBC_CEILING}"
cd "$here/.."

debs=("$@")
if [ ${#debs[@]} -eq 0 ]; then
    shopt -s nullglob
    debs=(target/debian/*.deb)
    shopt -u nullglob
fi
if [ ${#debs[@]} -eq 0 ]; then
    echo "check-deb-glibc: no .deb to check (build them first)" >&2
    exit 2
fi

# Highest of a newline-separated list of versions. `sort -V` alone is wrong for
# trixie-era numbers (2.9 vs 2.10), so compare with dpkg, which is the same
# implementation apt will use to decide.
high() {
    local best="" v
    while read -r v; do
        [ -z "$v" ] && continue
        if [ -z "$best" ] || dpkg --compare-versions "$v" gt "$best"; then
            best="$v"
        fi
    done
    printf '%s' "$best"
}

over_ceiling() {
    dpkg --compare-versions "$1" gt "$CEILING"
}

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

fail=0
for deb in "${debs[@]}"; do
    [ -f "$deb" ] || {
        echo "check-deb-glibc: $deb: not a file" >&2
        exit 2
    }
    name="$(basename "$deb")"

    # (1) what apt will enforce.
    declared="$(
        dpkg-deb -I "$deb" \
            | sed -n 's/^ *Depends: *//p' \
            | tr ',' '\n' \
            | sed -n 's/.*libc6 *(>= *\([0-9][0-9.]*\)).*/\1/p' \
            | high
    )"

    # (2) what the binaries need. Only ELF objects are interesting; the package
    # also carries .desktop files, JS, docs, and shipping those is not an error.
    dest="$tmp/$(basename "$deb" .deb)"
    rm -rf "$dest"
    mkdir -p "$dest"
    dpkg-deb -x "$deb" "$dest"
    needed=""
    while IFS= read -r -d '' file; do
        [ "$(head -c 4 "$file" 2>/dev/null | od -An -c | tr -d ' \n')" = '177ELF' ] || continue
        v="$(objdump -T "$file" 2>/dev/null \
            | sed -n 's/.*(GLIBC_\([0-9][0-9.]*\)).*/\1/p' \
            | high)"
        if [ -n "$v" ] && { [ -z "$needed" ] || dpkg --compare-versions "$v" gt "$needed"; }; then
            needed="$v"
            worst_file="${file#"$dest"/}"
        fi
    done < <(find "$dest" -type f -print0)

    reported="${declared:-none}"
    printf '%-52s declared libc6 %-6s symbols %-6s' \
        "$name" "$reported" "${needed:-none}"

    if [ -n "$needed" ] && over_ceiling "$needed"; then
        printf ' FAIL\n'
        echo "  needs glibc $needed but the ceiling is $CEILING (Debian trixie)" >&2
        echo "  worst binary: $worst_file" >&2
        objdump -T "$dest/$worst_file" 2>/dev/null \
            | awk -v tag="GLIBC_$needed" '$0 ~ tag { print $NF }' \
            | sort -u \
            | head -10 \
            | sed 's/^/    /' >&2
        echo "  the linker's glibc set that floor, so the package was linked" >&2
        echo "  outside the target distribution. Allowed build images:" >&2
        printf '%s\n' $DEB_BUILD_IMAGES | cut -d= -f1 | sed 's/^/    /' >&2
        fail=1
    elif [ -n "$declared" ] && over_ceiling "$declared"; then
        printf ' FAIL\n'
        echo "  control file declares libc6 $declared but the ceiling is $CEILING" >&2
        fail=1
    else
        printf ' ok\n'
    fi
done

if [ "$fail" -ne 0 ]; then
    echo "check-deb-glibc: these packages will not install on Debian trixie" >&2
    exit 1
fi
