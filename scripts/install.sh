#!/bin/sh
set -eu
DM_INSTALL_CWD=$(pwd -P)
export DM_INSTALL_CWD
CDPATH='' cd -- "$(dirname "$0")/.."
DM_INSTALL_SKILL_DIR="$PWD/skills/dm"
export DM_INSTALL_SKILL_DIR
exec cargo run --quiet --release --locked --bin dm -- install "$@"
