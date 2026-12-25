#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."

PROFILE="devel"
for arg in "$@"; do
    case "$arg" in
        --release) PROFILE="default" ;;
        --devel) PROFILE="devel" ;;
        *)
            echo "Использование: bash online/build-app.sh [--devel|--release]" >&2
            exit 2
            ;;
    esac
done

if [[ -d _build ]]; then
    meson setup _build --reconfigure --prefix="$PWD/_install" -Dprofile="$PROFILE" -Dcli=false
else
    meson setup _build --prefix="$PWD/_install" -Dprofile="$PROFILE" -Dcli=false
fi
meson compile -C _build
meson install -C _build
