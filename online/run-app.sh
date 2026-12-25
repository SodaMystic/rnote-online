#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
if [[ ! -x _install/bin/rnote ]]; then
    echo "Сначала выполните: bash online/build-app.sh" >&2
    exit 1
fi
export GSETTINGS_SCHEMA_DIR="${GSETTINGS_SCHEMA_DIR:-$PWD/_install/share/glib-2.0/schemas}"
export RNOTE_DATA_DIR="${RNOTE_DATA_DIR:-$PWD/_install/share}"
export RNOTE_LOCALE_DIR="${RNOTE_LOCALE_DIR:-$PWD/_install/share/locale}"
export RNOTE_LIB_DIR="${RNOTE_LIB_DIR:-$PWD/_install/lib}"
exec "$PWD/_install/bin/rnote" "$@"
