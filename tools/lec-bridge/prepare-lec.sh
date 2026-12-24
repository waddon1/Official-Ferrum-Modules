#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
DEST="$ROOT/vendor/LegendaryExplorer"
PINNED_COMMIT="96385b47d6849d2185a72f53946e0ad2f232fb09"

if [[ ! -d "$DEST/.git" ]]; then
    mkdir -p "$(dirname "$DEST")"
    git clone --filter=blob:none https://github.com/ME3Tweaks/LegendaryExplorer.git "$DEST"
fi

git -C "$DEST" fetch --depth=1 origin "$PINNED_COMMIT"
git -C "$DEST" checkout --detach "$PINNED_COMMIT"
git -C "$DEST" submodule update --init --recursive

actual="$(git -C "$DEST" rev-parse HEAD)"
if [[ "$actual" != "$PINNED_COMMIT" ]]; then
    echo "Legendary Explorer checkout mismatch: expected $PINNED_COMMIT, got $actual" >&2
    exit 1
fi
