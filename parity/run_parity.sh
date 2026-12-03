#!/usr/bin/env bash
# Parity harness: run every case in cases.txt through the Python and the Rust
# binary over the fixture corpus, and diff stdout, stderr and exit code.
#
#   parity/run_parity.sh [--python-only] [-j N] [case-name-or-view-prefix …]
#
# Default: Python vs Rust; exit 0 only on zero diff.
# --python-only: Python twice (two separate passes, each run cold), diffed
#   against itself — proves the corpus and harness are deterministic.
# A selector matches a case name exactly, or as a prefix (`diff` → diff-*).
#
# Each case runs in the matrix of rust-port-plan.md § 4:
#   plain (NO_COLOR=1, piped) and color (stdout on a pty, ptyrun.py)
#   × COLUMNS 80, 120, 40  × cold cache (wiped) then warm cache.
# Outputs land in parity/out/<side>/<case>/<variant>/{stdout,stderr,exit}.
# Build the corpus first: uv run python parity/build_corpus.py
set -u

HERE="$(cd "$(dirname "$0")" && pwd -P)"
ROOT="$(dirname "$HERE")"
CORPUS="$HERE/corpus"
OUT="$HERE/out"
CASES="$HERE/cases.txt"
PY_BIN="${STANDUP_PY:-$ROOT/.venv/bin/standup}"
PY_INTERP="$ROOT/.venv/bin/python"
RS_BIN="${STANDUP_RS:-$ROOT/rust/target/debug/standup-rs}"
JOBS="${PARITY_JOBS:-6}"

MODES="plain color"
WIDTHS="80 120 40"
CACHES="cold warm"

python_only=0
selectors=()
while [ $# -gt 0 ]; do
  case "$1" in
    --python-only) python_only=1 ;;
    -j) shift; JOBS="$1" ;;
    -h|--help) sed -n '2,17p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    -*) echo "run_parity: unknown option $1" >&2; exit 2 ;;
    *) selectors+=("$1") ;;
  esac
  shift
done

die() { echo "run_parity: $*" >&2; exit 2; }

[ -f "$CORPUS/now.txt" ] || die "no corpus — run: uv run python parity/build_corpus.py"
[ -x "$PY_BIN" ] || die "no Python entry point at $PY_BIN — run: uv sync"
[ -x "$PY_INTERP" ] || die "no venv python at $PY_INTERP — run: uv sync"
NOW="$(tr -d '[:space:]' < "$CORPUS/now.txt")"

if [ "$python_only" = 1 ]; then
  SIDES="python-a python-b"
else
  SIDES="python rust"
  if [ ! -x "$RS_BIN" ]; then
    PATH="$HOME/.cargo/bin:$PATH" command -v cargo >/dev/null 2>&1 \
      || die "no Rust binary at $RS_BIN and no cargo to build it"
    (cd "$ROOT/rust" && PATH="$HOME/.cargo/bin:$PATH" cargo build -q) \
      || die "cargo build failed"
  fi
fi

GIT_DIR_OF_GIT="$(dirname "$(command -v git)")" || die "git not found"
SAFE_PATH="$GIT_DIR_OF_GIT:/usr/bin:/bin:/usr/sbin:/sbin"

# ── case selection ──────────────────────────────────────────────────────────

selected() {   # selected <name> → 0 if the selectors pick it
  [ ${#selectors[@]} -eq 0 ] && return 0
  local s
  for s in "${selectors[@]}"; do
    case "$1" in "$s"|"$s"-*) return 0 ;; esac
  done
  return 1
}

CASE_LIST="$(mktemp "${TMPDIR:-/tmp}/parity-cases.XXXXXX")"
trap 'rm -f "$CASE_LIST"' EXIT
grep -v '^[[:space:]]*#' "$CASES" | grep -v '^[[:space:]]*$' | while read -r name home cwd flags rest; do
  selected "$name" && printf '%s\t%s\t%s\t%s\t%s\n' "$name" "$home" "$cwd" "$flags" "$rest"
done > "$CASE_LIST"
[ -s "$CASE_LIST" ] || die "no case matches: ${selectors[*]:-}"

dupes="$(cut -f1 "$CASE_LIST" | sort | uniq -d)"
[ -z "$dupes" ] || die "duplicate case names: $dupes"

# ── running ─────────────────────────────────────────────────────────────────

bin_for() { case "$1" in rust) echo "$RS_BIN" ;; *) echo "$PY_BIN" ;; esac; }

# run_variant <side> <name> <home> <cwd> <mode> <width> <cache> <argv…>
run_variant() {
  local side="$1" name="$2" home="$3" cwd="$4" mode="$5" width="$6" cache="$7"
  shift 7
  local homedir="$CORPUS/$home/home"
  local dir="$OUT/$side/$name/$mode-$width-$cache"
  local bin; bin="$(bin_for "$side")"
  mkdir -p "$dir"
  [ "$cache" = cold ] && rm -rf "$homedir/.standup/cache"
  local envs=(HOME="$homedir" PATH="$SAFE_PATH" TZ=UTC LC_ALL=C.UTF-8 LANG=C.UTF-8
              STANDUP_NOW="$NOW" COLUMNS="$width" LINES=50 TERM=xterm-256color
              PAGER=cat GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null
              GIT_CEILING_DIRECTORIES="$CORPUS/$home" GIT_TERMINAL_PROMPT=0)
  local code
  if [ "$mode" = plain ]; then
    (cd "$homedir/$cwd" && env -i "${envs[@]}" NO_COLOR=1 "$bin" "$@") \
      > "$dir/stdout" 2> "$dir/stderr" < /dev/null
    code=$?
  else
    (cd "$homedir/$cwd" && env -i "${envs[@]}" COLORTERM=truecolor \
      "$PY_INTERP" "$HERE/ptyrun.py" --cols "$width" --stderr "$dir/stderr" -- "$bin" "$@") \
      > "$dir/stdout" < /dev/null
    code=$?
  fi
  echo "$code" > "$dir/exit"
}

# run_home <home>: every selected case of one home, every side, sequentially —
# homes are independent (own HOME, own cache), so they run in parallel
run_home() {
  local want="$1" side name home cwd flags rest
  for side in $SIDES; do
    while IFS=$'\t' read -r name home cwd flags rest; do
      [ "$home" = "$want" ] || continue
      [ -d "$CORPUS/$home/home/$cwd" ] || { echo "run_parity: $name: no dir $home/home/$cwd" >&2; continue; }
      rm -rf "$OUT/$side/$name"
      # {VAR} placeholders from the home's vars.txt
      local vars="$CORPUS/$home/vars.txt" k v
      while IFS='=' read -r k v; do
        rest="${rest//\{$k\}/$v}"
      done < "$vars"
      case "$rest" in *"{"*"}"*) echo "run_parity: $name: unresolved placeholder in: $rest" >&2 ;; esac
      eval "set -- $rest"
      local mode width cache
      for mode in $MODES; do
        for width in $WIDTHS; do
          for cache in $CACHES; do
            run_variant "$side" "$name" "$home" "$cwd" "$mode" "$width" "$cache" "$@"
          done
        done
      done
    done < "$CASE_LIST"
  done
}

homes="$(cut -f2 "$CASE_LIST" | sort -u)"
running=0
for h in $homes; do
  [ -d "$CORPUS/$h/home" ] || die "no fixture home $h — rebuild the corpus"
  run_home "$h" &
  running=$((running + 1))
  if [ "$running" -ge "$JOBS" ]; then wait; running=0; fi
done
wait

# ── comparing ───────────────────────────────────────────────────────────────

strip_sgr() { perl -pe 's/\e\[[0-9;:]*m//g' "$1"; }

set -- $SIDES
A="$1"; B="$2"
pass=0; fail=0; total_variants=0; bad_variants=0
printf '%-6s %-28s %s\n' RESULT CASE DETAIL
while IFS=$'\t' read -r name home cwd flags rest; do
  n=0; bad=0; first=""
  for mode in $MODES; do
    for width in $WIDTHS; do
      for cache in $CACHES; do
        v="$mode-$width-$cache"
        da="$OUT/$A/$name/$v"; db="$OUT/$B/$name/$v"
        n=$((n + 1))
        diffs=""
        for f in stdout stderr exit; do
          if [ ! -f "$da/$f" ] || [ ! -f "$db/$f" ]; then
            diffs="$diffs $f(missing)"
          elif [ "$mode" = color ] && [ "$f" != exit ] && [[ ",$flags," == *,sgr,* ]]; then
            cmp -s <(strip_sgr "$da/$f") <(strip_sgr "$db/$f") || diffs="$diffs $f(text)"
          else
            cmp -s "$da/$f" "$db/$f" || diffs="$diffs $f"
          fi
        done
        if [ -n "$diffs" ]; then
          bad=$((bad + 1))
          [ -z "$first" ] && first="$v:$diffs"
        fi
      done
    done
  done
  total_variants=$((total_variants + n)); bad_variants=$((bad_variants + bad))
  if [ "$bad" -eq 0 ]; then
    pass=$((pass + 1)); printf '%-6s %-28s %d/%d variants\n' PASS "$name" "$n" "$n"
  else
    fail=$((fail + 1)); printf '%-6s %-28s %d/%d differ; first %s\n' FAIL "$name" "$bad" "$n" "$first"
  fi
done < "$CASE_LIST"

echo
echo "sides: $A vs $B · cases: $((pass + fail)) · PASS $pass · FAIL $fail · variants differing: $bad_variants/$total_variants"
echo "outputs: $OUT/{$A,$B}/<case>/<variant>/  (diff -u them to read a failure)"
[ "$fail" -eq 0 ]
