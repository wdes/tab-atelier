#!/usr/bin/env bash
# SPDX-License-Identifier: MPL-2.0
#
# source-stove-web-build.sh — build the Source Stove Vite front end.
#
# This is a packaging-time step: the generated bundles under
# crates/source-stove/assets/ are never versioned. Use this locally before
# running source-stove from a checkout, and from the packaging wrapper.
set -euo pipefail
repo_root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$repo_root" || exit 2

web_dir="crates/source-stove/web"
assets_dir="crates/source-stove/assets"

cd "$web_dir" || exit 2
if command -v bun >/dev/null 2>&1; then
    bun install --frozen-lockfile
    bun run build
elif command -v npm >/dev/null 2>&1; then
    npm install --no-package-lock --no-audit --no-fund
    npm run build
else
    echo "source-stove-web-build: bun or npm is required to build the web UI" >&2
    exit 2
fi
cd "$repo_root" || exit 2

index="$assets_dir/index.html"
for required in favicon.ico site.webmanifest icons/source-stove-favicon.svg icons/source-stove-icon-128.svg icons/apple-touch-icon.png icons/android-chrome-192x192.png icons/android-chrome-512x512.png; do
    if [ ! -s "$assets_dir/$required" ]; then
        echo "source-stove-web-build: missing built asset $assets_dir/$required" >&2
        exit 1
    fi
done
if [ ! -f "$index" ] || ! grep -q '/vite/' "$index"; then
    echo "source-stove-web-build: $index did not reference built /vite/ assets" >&2
    exit 1
fi
mapfile -t refs < <(grep -oE '/vite/[A-Za-z0-9._-]+' "$index" | sort -u)
if [ "${#refs[@]}" -lt 2 ]; then
    echo "source-stove-web-build: expected at least two /vite/ references in $index" >&2
    exit 1
fi
for ref in "${refs[@]}"; do
    asset="$assets_dir$ref"
    if [ ! -s "$asset" ]; then
        echo "source-stove-web-build: missing built asset $asset" >&2
        exit 1
    fi
    if LC_ALL=C tr -d '\000-\177' <"$asset" | grep -q .; then
        echo "source-stove-web-build: non-ASCII built asset $asset" >&2
        exit 1
    fi
done
printf 'source-stove-web-build: built %d referenced assets in %s\n' "${#refs[@]}" "$assets_dir"
