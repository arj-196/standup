#!/usr/bin/env bash
# Capture the help baseline (rust-port-plan.md P0-6): `standup -h` and every
# user-facing `standup <sub> -h`, at COLUMNS=80, piped, NO_COLOR, into one text
# file each. Hidden entry points (`_brief`, `_complete`) are not captured.
#
#   parity/capture_help.sh [binary] [outdir]
#
# Defaults: the Python entry point, into parity/help-baseline/. Point it at the
# Rust binary and another directory to compare by eye (§ 8 D5).
set -eu
HERE="$(cd "$(dirname "$0")" && pwd -P)"
ROOT="$(dirname "$HERE")"
BIN="${1:-$ROOT/.venv/bin/standup}"
DIR="${2:-$HERE/help-baseline}"
mkdir -p "$DIR"
SCRATCH="$(mktemp -d "${TMPDIR:-/tmp}/standup-help.XXXXXX")"   # an empty HOME
trap 'rm -rf "$SCRATCH"' EXIT

capture() {   # capture <file> <argv…>
  local file="$1"; shift
  (cd "$SCRATCH" && env -i HOME="$SCRATCH" PATH=/usr/bin:/bin TZ=UTC LC_ALL=C.UTF-8 \
     COLUMNS=80 NO_COLOR=1 TERM=dumb "$BIN" "$@") > "$DIR/$file" 2>&1 < /dev/null
}

capture standup.txt -h
for sub in cost session diff audit watch completion install uninstall; do
  capture "standup-$sub.txt" "$sub" -h
done
ls "$DIR"
