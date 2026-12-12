#!/usr/bin/env bash
# tephra-3 PR-7 container verification: the WHOLE Google Drive as one source,
# listed in seconds with nothing read (G5, GP3 listing half, E7, E13).
#
# Built like pr-10.sh: builds the workspace, starts a throwaway tephrad (own
# XDG config/data dir, a free loopback port it picks itself, never the default
# 4812) against the fake Drive (`tephra-remote/examples/drive_fake` with its
# third argument `shared`: My Drive, three Shared Drives of which two are
# called Team, and what is shared with the account), and saves each transcript
# to verify/whole-drive-listing/*.txt (override with OUT_DIR). No real Google
# call is made: the sign-in is a made-up token in a throwaway credential file.
#
#   01-whole.txt     `source add drive gdrive`, then `ls gdrive` shows the three
#                    roots My Drive/, Shared Drives/ and Shared with me/
#   02-paths.txt     `ls gdrive -r`: Team and Team (2) under Shared Drives/, the
#                    two Report.md under Shared with me/ as Report and
#                    Report (2), the shortcut by name
#   03-my-drive-only.txt
#                    on a fresh daemon `source add drive gd2 --no-shared-drives
#                    --no-shared-with-me` lists only My Drive/, and the fake
#                    saw no Shared Drives request and no sharedWithMe query
#   04-nothing-read.txt
#                    no content read (no alt=media, no /export), no request that
#                    was not a GET, no `@drive` in any request, no file under
#                    remote/, and 0 bytes cached
#   05 (real Drive)  is a HUMAN step: this script cannot reach Google. With a
#                    real account: `tephractl auth google`, then
#                    `tephractl source add drive gdrive`.
#
# Every transcript ends with an "exit: <code>" line. The script exits non-zero
# if any result is wrong. It starts two processes per daemon run (tephrad and
# the fake Drive), records their PIDs and stops only those PIDs on exit.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
OUT_DIR="${OUT_DIR:-$ROOT/verify/whole-drive-listing}"
# A made-up sign-in. It must appear nowhere in an output.
TOKEN="ya29.VERIFY_not_a_real_google_token"

WORK="$(mktemp -d "${TMPDIR:-/tmp}/wdl-verify.XXXXXX")"
DAEMON_PID=""
FAKE_PID=""

cleanup() {
  exec 7>&- 2>/dev/null || true
  for pid in "$DAEMON_PID" "$FAKE_PID"; do
    if [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null; then
      kill "$pid" 2>/dev/null || true
      wait "$pid" 2>/dev/null || true
    fi
  done
  rm -rf "$WORK"
}
trap cleanup EXIT

fail() {
  echo "whole-drive-listing.sh: FAIL: $*" >&2
  exit 1
}

echo "== build"
FEATURES="tephrad/test-credential-store,tephractl/test-credential-store,tephra-remote/test-support"
(cd "$ROOT" && cargo build -p tephrad -p tephractl -p tephra-remote --features "$FEATURES" --bins --example drive_fake)
TARGET_DIR="$(cd "$ROOT" && cargo metadata --format-version 1 --no-deps | python3 -c 'import json,sys; print(json.load(sys.stdin)["target_directory"])')"
# Copies, so a `cargo test` run in the same checkout while this script runs
# cannot replace the daemon with one built without the test credential store.
mkdir -p "$WORK/bin"
cp "$TARGET_DIR/debug/tephrad" "$TARGET_DIR/debug/tephractl" "$TARGET_DIR/debug/examples/drive_fake" "$WORK/bin/"
TEPHRAD="$WORK/bin/tephrad"
TEPHRACTL="$WORK/bin/tephractl"
FAKE="$WORK/bin/drive_fake"

# A free loopback port: bind it once to prove nothing holds it.
pick_port() {
  python3 - <<'PY'
import random, socket
for _ in range(200):
    port = random.randint(20000, 60000)
    s = socket.socket()
    try:
        s.bind(("127.0.0.1", port))
    except OSError:
        continue
    finally:
        s.close()
    print(port)
    break
else:
    raise SystemExit("no free port found")
PY
}

mkdir -p "$OUT_DIR"
rm -f "$OUT_DIR"/*.txt

# run_world <label>: a fresh fake Drive (shared tree) and a fresh daemon with
# its own config and data dir, on its own port. Sets ADDR, DRIVE_URL, XDG_*.
run_world() {
  local label="$1"
  stop_world
  local dir="$WORK/$label"
  mkdir -p "$dir"
  PORT="$(pick_port)"
  [ "$PORT" != "4812" ] || fail "picked the product's default port"
  ADDR="127.0.0.1:$PORT"
  REQ_LOG="$dir/requests.log"

  mkfifo "$dir/fake.in"
  "$FAKE" "$dir/url" "$REQ_LOG" shared <"$dir/fake.in" >"$dir/fake.out" 2>"$dir/fake.err" &
  FAKE_PID=$!
  exec 7>"$dir/fake.in"
  echo "fake pid $FAKE_PID"
  for _ in $(seq 1 100); do
    [ -s "$dir/url" ] && break
    kill -0 "$FAKE_PID" 2>/dev/null || { cat "$dir/fake.err" >&2; fail "the fake exited early"; }
    sleep 0.1
  done
  [ -s "$dir/url" ] || fail "the fake never wrote its URL"
  DRIVE_URL="$(cat "$dir/url")"
  case "$DRIVE_URL" in
    http://127.0.0.1:*) ;;
    *) fail "the fake is not on loopback: $DRIVE_URL" ;;
  esac
  FAKE_OUT="$dir/fake.out"

  export XDG_CONFIG_HOME="$dir/xdg-config"
  export XDG_DATA_HOME="$dir/xdg-data"
  mkdir -p "$XDG_CONFIG_HOME/tephra" "$XDG_DATA_HOME/tephra"
  cat >"$XDG_CONFIG_HOME/tephra/config.toml" <<EOF
listen_addr = "$ADDR"
data_dir = "$XDG_DATA_HOME/tephra"
log_level = "info"
drive_api_url = "$DRIVE_URL"
test_credential_file = "credentials.json"
EOF
  ( umask 077; printf '{"google":"%s"}' "$TOKEN" >"$XDG_DATA_HOME/tephra/credentials.json" )

  "$TEPHRAD" --config "$XDG_CONFIG_HOME/tephra/config.toml" >>"$dir/tephrad.log" 2>&1 &
  DAEMON_PID=$!
  echo "tephrad pid $DAEMON_PID on $ADDR"
  local ready=""
  for _ in $(seq 1 100); do
    kill -0 "$DAEMON_PID" 2>/dev/null || { cat "$dir/tephrad.log" >&2; fail "tephrad exited early"; }
    if ctl source list >/dev/null 2>&1; then ready=1; break; fi
    sleep 0.2
  done
  [ -n "$ready" ] || fail "tephrad did not answer on $ADDR"
  LOGS+=("$dir/tephrad.log" "$dir/fake.out" "$dir/requests.log")
}

stop_world() {
  { exec 7>&-; } 2>/dev/null || true
  for pid in "$DAEMON_PID" "$FAKE_PID"; do
    if [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null; then
      kill "$pid" 2>/dev/null || true
      wait "$pid" 2>/dev/null || true
    fi
  done
  DAEMON_PID=""
  FAKE_PID=""
}

LOGS=()
ctl() { "$TEPHRACTL" --addr "$ADDR" "$@"; }

# fake <command...>: one command, and wait (bounded) for its answer line.
fake() {
  local before after
  before="$(wc -l <"$FAKE_OUT")"
  echo "$*" >&7
  for _ in $(seq 1 100); do
    after="$(wc -l <"$FAKE_OUT")"
    [ "$after" -gt "$before" ] && break
    sleep 0.1
  done
  [ "$after" -gt "$before" ] || fail "the fake did not answer: $*"
  tail -n 1 "$FAKE_OUT" | grep -q '^ok' || fail "the fake refused: $(tail -n 1 "$FAKE_OUT")"
}

# transcript <file> <command words...>: the command line, its output and its
# exit code, in that order, appended to <file>.
transcript() {
  local file="$1"
  shift
  local code=0 out
  {
    printf '$ %s\n' "$*"
    out="$("$@" 2>&1)" || code=$?
    printf '%s\n' "$out"
    printf 'exit: %s\n' "$code"
  } >>"$OUT_DIR/$file"
  return 0
}
end() { printf 'exit: 0\n' >>"$OUT_DIR/$1"; }

now() { python3 -c 'import time; print(time.time())'; }

# ---- 01: the whole Drive, three roots -------------------------------------------

echo "== 01 whole Drive"
run_world whole
: >"$OUT_DIR/01-whole.txt"
STARTED="$(now)"
transcript 01-whole.txt ctl source add drive gdrive
ADDED="$(now)"
grep -q 'Registered Google Drive source "gdrive"' "$OUT_DIR/01-whole.txt" || fail "no success line: $(cat "$OUT_DIR/01-whole.txt")"
grep -q 'all remote, 0 bytes cached' "$OUT_DIR/01-whole.txt" || fail "the listing is not all remote with 0 bytes cached"
python3 - "$STARTED" "$ADDED" <<'PY' || fail "the add took more than 30 s"
import sys
sys.exit(0 if float(sys.argv[2]) - float(sys.argv[1]) < 30 else 1)
PY
transcript 01-whole.txt ctl ls gdrive
LS="$(ctl ls gdrive)"
for root in "My Drive" "Shared Drives" "Shared with me"; do
  printf '%s\n' "$LS" | grep -qF -- "$root" || fail "ls gdrive does not show $root"
done
transcript 01-whole.txt ctl source list
ctl source list | grep -Eq '^gdrive[[:space:]]' || fail "source list does not show gdrive"
end 01-whole.txt

# ---- 02: paths ----------------------------------------------------------------------

echo "== 02 paths"
: >"$OUT_DIR/02-paths.txt"
transcript 02-paths.txt ctl ls gdrive -r
ALL="$(ctl ls gdrive -r)"
# `ls -r` prints a tree: a name's root is the root line above it.
section_of() {
  printf '%s\n' "$ALL" | python3 -c '
import re, sys
want = sys.argv[1]
roots = ("My Drive", "Shared Drives", "Shared with me")
rows = []
for line in sys.stdin:
    m = re.match(r"^(\S+)\s+(\S+)\s+(\S+)\s+(\S+)\s+(\S+)\s(\s*)(.*)$", line.rstrip("\n"))
    if m:
        rows.append((len(m.group(6)), m.group(7)))
top = min(i for i, _ in rows)
root = ""
for indent, name in rows:
    if indent == top and name in roots:
        root = name
    if name == want:
        print(root)
        break
' "$1"
}
want() {
  local name="$1" root="$2" got
  got="$(section_of "$name")"
  [ "$got" = "$root" ] || fail "ls gdrive -r: '$name' is under '$got', expected '$root'"
}
want "Plan.md" "My Drive"
want "deep.md" "My Drive"
want "Inbox.md" "My Drive"
want "Link" "My Drive"
want "Spec.md" "Shared Drives"
want "Two.md" "Shared Drives"
want "Run.md" "Shared Drives"
want "Team (2)" "Shared Drives"
want "a.md" "Shared with me"
want "Report.md" "Shared with me"
want "Report (2).md" "Shared with me"
# Same-named Shared Drives: the later one is Team (2), the earlier is Team.
printf '%s\n' "$ALL" | grep -Eq '[[:space:]]Team$' || fail "no plain Team"
end 02-paths.txt

# ---- 04 (taken before 03: the first daemon is still up) ---------------------------------

echo "== 04 nothing read"
: >"$OUT_DIR/04-nothing-read.txt"
fake dump
{
  echo "content reads (none expected):"
  grep -E 'alt=media|/export' "$REQ_LOG" || true
  echo "(end)"
  echo "requests that were not a GET (none expected):"
  grep -v '^GET ' "$REQ_LOG" || true
  echo "(end)"
  echo "requests that carry @drive (none expected):"
  grep -F '@drive' "$REQ_LOG" || true
  echo "(end)"
  echo "files under the data dir's remote/ folder (none expected):"
  find "$XDG_DATA_HOME/tephra/remote" -type f 2>/dev/null || true
  echo "(end)"
} >>"$OUT_DIR/04-nothing-read.txt"
if grep -Eq 'alt=media|/export' "$REQ_LOG"; then fail "the listing read content"; fi
if grep -v '^GET ' "$REQ_LOG" | grep -q .; then fail "a request that was not a GET reached the fake"; fi
if grep -qF '@drive' "$REQ_LOG"; then fail "@drive was sent as a folder id"; fi
[ -z "$(find "$XDG_DATA_HOME/tephra/remote" -type f 2>/dev/null)" ] || fail "a file was written under remote/"
transcript 04-nothing-read.txt ctl source list
ctl source list | grep -q 'cached 0 bytes' || fail "source list does not say 0 bytes cached"
# The Shared Drives and Shared with me requests were made, with the wide flag.
grep -q '/drive/v3/drives' "$REQ_LOG" || fail "no Shared Drives request"
grep -q 'sharedWithMe' "$REQ_LOG" || fail "no Shared with me request"
grep -q 'startPageToken.*supportsAllDrives=true' "$REQ_LOG" || fail "the start token was not asked with supportsAllDrives=true"
end 04-nothing-read.txt

# ---- 03: My Drive only, on a fresh daemon -----------------------------------------------

echo "== 03 My Drive only"
run_world mydrive
: >"$OUT_DIR/03-my-drive-only.txt"
transcript 03-my-drive-only.txt ctl source add drive gd2 --no-shared-drives --no-shared-with-me
grep -q 'Registered Google Drive source "gd2"' "$OUT_DIR/03-my-drive-only.txt" || fail "gd2 was not added: $(cat "$OUT_DIR/03-my-drive-only.txt")"
transcript 03-my-drive-only.txt ctl ls gd2
transcript 03-my-drive-only.txt ctl ls gd2 -r
LS2="$(ctl ls gd2)"
printf '%s\n' "$LS2" | grep -qF "My Drive" || fail "gd2 does not show My Drive"
if printf '%s\n' "$LS2" | grep -qE "Shared Drives|Shared with me"; then fail "gd2 shows a root that was switched off"; fi
fake dump
{
  echo "requests to the Shared Drives route or with sharedWithMe (none expected):"
  grep -E '/drive/v3/drives|sharedWithMe' "$REQ_LOG" || true
  echo "(end)"
} >>"$OUT_DIR/03-my-drive-only.txt"
if grep -Eq '/drive/v3/drives|sharedWithMe' "$REQ_LOG"; then fail "a request for a switched-off root was sent"; fi
end 03-my-drive-only.txt

# ---- the token is nowhere ---------------------------------------------------------------

stop_world
for f in "${LOGS[@]}"; do
  if [ -f "$f" ] && grep -qF -- "$TOKEN" "$f"; then fail "the token appears in $(basename "$f")"; fi
done
if grep -rqF -- "$TOKEN" "$OUT_DIR"; then fail "the token appears in a transcript"; fi
for f in "$OUT_DIR"/*.txt; do
  tail -n 1 "$f" | grep -q '^exit: [0-9]*$' || fail "$(basename "$f") does not end with an exit line"
done

echo "== whole-Drive listing verification passed; transcripts in $OUT_DIR"
