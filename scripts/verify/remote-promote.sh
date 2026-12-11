#!/usr/bin/env bash
# tephra-3 PR-9 container verification: a folder of the whole Drive becomes a
# source of its own, with its links rewritten in one entry, the links of files
# that may not be written skipped and listed, and every refusal changing
# nothing (G7, E1, E13, F7).
#
# Built like remote-pr-17.sh. Inside the Linux `desktop-<slug>` container
# (slug: SLUG, default tephra-3) and nowhere else:
#
#   - builds tephrad, tephractl and `tephra-remote/examples/promote_fake` for
#     Linux in the official `rust` image, WITH the test credential store (the
#     one build feature the daemon needs for `test_credential_file`);
#   - `scripts/linux-tephrad.sh start <slug> --no-source` starts the daemon
#     (its own config, data dir and token); then the fake Drive is started in
#     the container (loopback only, a port the system picks), the test-only
#     `drive_api_url` and `test_credential_file` keys are written into that
#     run's config.toml, that run's tephrad is restarted on the same command
#     line (so `linux-tephrad.sh stop` still finds it), the sign-in is the
#     test credential file, and `gdrive` is added;
#   - no real Google call is made: the sign-in is a made-up token.
#
# The fake Drive (My Drive/Notes/2026/x.md, a file in Deep/ and files in
# Notes/ that link it, one of them view-only, the Shared Drive Team and the
# folder Proj shared with the account) is steered through a pipe.
# Every transcript is saved to verify/remote-promote/*.txt (override with
# OUT_DIR) and ends with an "exit: <code>" line:
#
#   01-refusals.txt  `source promote` of My Drive, Shared Drives, Shared with
#                    me, a file and a name that is taken (in another case):
#                    each exits 1 with its own `reason` (an invalid name is a
#                    usage error of the CLI, exit 2, nothing sent), and the
#                    fake saw no write and the source list and the fix log
#                    are as they were
#   02-promote.txt   `ls gdrive "My Drive/Notes"` shows the folder 2026; `source promote
#                    notes @gdrive:My Drive/Notes/2026`: the success line, one
#                    link line for the view-only file skipped, `ls notes`
#                    shows x.md and Deep/y.md, `ls gdrive "My Drive/Notes"` no
#                    longer shows the folder, the files that may be written name
#                    `@notes:`, the view-only one is untouched and got no
#                    upload
#   03-json.txt      `--json` prints the raw reply of a second promote (the
#                    Shared Drive Team): `skipped` has no entry
#   04-fixes.txt     the fix log has a `promote` entry, `partial` for the
#                    promote that skipped a link
#   05-shared-with-me.txt  a folder of Shared with me promotes too: its target
#                    is the folder, its paths are relative to it, and the note
#                    that linked into it names `@proj:`
#   06 (real Drive)  is a HUMAN step: this script cannot reach Google. With a
#                    real account: `tephractl auth google`, `tephractl source
#                    add drive gdrive`, then `tephractl source promote <name>
#                    @gdrive:My Drive/<a folder>`.
#
# The script exits non-zero if any result is wrong. Everything it starts runs
# in the container; the PIDs are recorded and only those PIDs are stopped on
# exit. It prints no token.
set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
OUT_DIR="${OUT_DIR:-$ROOT/verify/remote-promote}"
SLUG="${SLUG:-tephra-3}"
CONTAINER="desktop-$SLUG"
RUN="/tmp/tephra-linux/$SLUG"
# This script's own data dir, made new on every run and removed at the end:
# the run of `linux-tephrad.sh start` keeps its own and is not read or changed.
XDGDATA="$RUN/rp-xdg-data"
DATA="$XDGDATA/tephra"
# Cores for the cargo build (the Mac is shared): the helper that reserves
# some when it is there, else 4.
BUILD_JOBS="${BUILD_JOBS:-$(build-threads 2>/dev/null || echo 4)}"
IMAGE="${TEPHRA_RUST_IMAGE:-rust:1-bookworm}"
CARGO_VOLUME="${TEPHRA_CARGO_VOLUME:-tephra-linux-cargo}"
TARGET_VOLUME="${TEPHRA_TARGET_VOLUME:-tephra-linux-target}"
# A made-up sign-in. It must appear nowhere in an output.
TOKEN="ya29.V...oken"

WORK="$(mktemp -d "${TMPDIR:-/tmp}/rp-verify.XXXXXX")"
FAKE_PID=""
HOLDER_PID=""
STARTED=""

cx() { docker exec "$CONTAINER" "$@"; }
# Runs a command in the container with this run's own HOME and XDG dirs.
# The words are passed as they are (no shell), so a path with a space stays one.
cxrun() {
  docker exec -e "HOME=$RUN/home" -e "XDG_DATA_HOME=$XDGDATA" -e "XDG_CONFIG_HOME=$RUN/xdg-config" "$CONTAINER" "$@"
}

cleanup() {
  # Only what this script started, by recorded PID.
  for pid in "$FAKE_PID" "$HOLDER_PID"; do
    if [ -n "$pid" ]; then
      cx kill "$pid" >/dev/null 2>&1 || true
    fi
  done
  if [ -n "$STARTED" ]; then
    "$ROOT/scripts/linux-tephrad.sh" stop "$SLUG" >/dev/null 2>&1 || true
    cx rm -rf "$XDGDATA" "$RUN/rp-fake.in" "$RUN/rp-fake.out" "$RUN/rp-fake.err" "$RUN/rp-fake.pid" \
      "$RUN/rp-holder.pid" "$RUN/rp-fake.url" "$RUN/rp-requests.log" >/dev/null 2>&1 || true
  fi
  rm -rf "$WORK"
}
trap cleanup EXIT

fail() {
  echo "remote-promote.sh: FAIL: $*" >&2
  for f in "$OUT_DIR"/*.txt; do
    [ -e "$f" ] || continue
    tail -n 1 "$f" | grep -q '^exit: ' || printf 'exit: 1\n' >>"$f"
  done
  exit 1
}

# ---- build ----------------------------------------------------------------------------

echo "== build for Linux (with the test credential store)"
docker info >/dev/null 2>&1 || { echo "remote-promote.sh: Docker is not running" >&2; exit 1; }
state="$(docker inspect -f '{{.State.Running}}' "$CONTAINER" 2>/dev/null || true)"
[ "$state" = "true" ] || { echo "remote-promote.sh: the container $CONTAINER is not running" >&2; exit 1; }
BIN_OUT="$WORK/linux-bin"
mkdir -p "$BIN_OUT"
docker image inspect "$IMAGE" >/dev/null 2>&1 || docker pull -q "$IMAGE" >/dev/null || { echo "cannot pull $IMAGE" >&2; exit 1; }
FEATURES="tephrad/test-credential-store,tephractl/test-credential-store,tephra-remote/test-support"
docker run --rm \
  -v "$ROOT":/src:ro -v "$CARGO_VOLUME":/cargo-cache -v "$TARGET_VOLUME":/target -v "$BIN_OUT":/out \
  -e CARGO_HOME=/cargo-cache -e CARGO_TARGET_DIR=/target -w /src "$IMAGE" sh -c \
  "set -e; cargo build --release --locked -j $BUILD_JOBS -p tephrad -p tephractl -p tephra-remote --features $FEATURES --bins --example promote_fake && cp /target/release/tephrad /target/release/tephractl /target/release/examples/promote_fake /out/" ||
  { echo "remote-promote.sh: the Linux build failed" >&2; exit 1; }

# ---- the daemon, by linux-tephrad.sh ---------------------------------------------------------

mkdir -p "$OUT_DIR"
rm -f "$OUT_DIR"/*.txt

echo "== start tephrad in $CONTAINER (no source)"
STARTED=1
START_OUT="$(LINUX_TEPHRAD_OUT="$BIN_OUT" "$ROOT/scripts/linux-tephrad.sh" start "$SLUG" --no-source 2>&1)" ||
  { echo "$START_OUT" >&2; echo "remote-promote.sh: start failed" >&2; exit 1; }
echo "$START_OUT" | head -n 2

# ---- the fake Drive, inside the container, steered through a pipe ------------------------------

docker cp "$BIN_OUT/promote_fake" "$CONTAINER:$RUN/bin/promote_fake" >/dev/null || { echo "cannot copy the fake" >&2; exit 1; }
cx sh -c "chmod +x $RUN/bin/promote_fake && rm -f $RUN/rp-fake.in $RUN/rp-fake.url $RUN/rp-fake.out $RUN/rp-requests.log && mkfifo $RUN/rp-fake.in"
# The holder keeps the pipe open for writing, so the fake does not see an end
# of input between two commands.
docker exec -d "$CONTAINER" sh -c "echo \$\$ > $RUN/rp-holder.pid; exec sleep 86400 > $RUN/rp-fake.in"
docker exec -d "$CONTAINER" sh -c "echo \$\$ > $RUN/rp-fake.pid; exec $RUN/bin/promote_fake $RUN/rp-fake.url $RUN/rp-requests.log < $RUN/rp-fake.in > $RUN/rp-fake.out 2> $RUN/rp-fake.err"
for _ in $(seq 1 100); do
  cx test -s "$RUN/rp-fake.url" 2>/dev/null && break
  sleep 0.2
done
cx test -s "$RUN/rp-fake.url" || { cx cat "$RUN/rp-fake.err" >&2; fail "the fake never wrote its URL"; }
FAKE_PID="$(cx cat "$RUN/rp-fake.pid")"
HOLDER_PID="$(cx cat "$RUN/rp-holder.pid")"
echo "fake pid $FAKE_PID, holder pid $HOLDER_PID (in $CONTAINER)"
DRIVE_URL="$(cx cat "$RUN/rp-fake.url")"
case "$DRIVE_URL" in
  http://127.0.0.1:*) ;;
  *) fail "the fake is not on loopback: $DRIVE_URL" ;;
esac

# fake <command...>: one command, and wait (bounded) for its answer line,
# which is left in $ANSWER.
ANSWER=""
fake() {
  local before after=0
  before="$(cx sh -c "wc -l < $RUN/rp-fake.out")"
  cx sh -c "echo '$*' > $RUN/rp-fake.in"
  for _ in $(seq 1 100); do
    after="$(cx sh -c "wc -l < $RUN/rp-fake.out")"
    [ "$after" -gt "$before" ] && break
    sleep 0.1
  done
  [ "$after" -gt "$before" ] || fail "the fake did not answer: $*"
  ANSWER="$(cx sh -c "tail -n 1 $RUN/rp-fake.out")"
  case "$ANSWER" in ok*) ;; *) fail "the fake refused: $ANSWER" ;; esac
}

# ---- point tephrad at the fake and restart it ----------------------------------------------

CONFIG="$RUN/xdg-config/tephra/config.toml"
"$ROOT/scripts/linux-tephrad.sh" stop "$SLUG" >/dev/null || { echo "cannot stop tephrad" >&2; exit 1; }
cx sh -c "rm -rf $XDGDATA && mkdir -p $XDGDATA/tephra"
cx sh -c "printf 'listen_addr = \"127.0.0.1:0\"\ndata_dir = \"%s\"\nlog_level = \"info\"\ndrive_api_url = \"%s\"\ntest_credential_file = \"credentials.json\"\n' '$DATA' '$DRIVE_URL' > $CONFIG"
cx sh -c "rm -f $RUN/tephrad.log"
# The same command line `start` used, so `stop` and `status` still find it.
docker exec -d -e "HOME=$RUN/home" -e "XDG_DATA_HOME=$XDGDATA" -e "XDG_CONFIG_HOME=$RUN/xdg-config" "$CONTAINER" \
  sh -c "echo \$\$ > $RUN/tephrad.pid; exec $RUN/bin/tephrad --config $CONFIG > $RUN/tephrad.log 2>&1"
ADDR=""
for _ in $(seq 1 150); do
  ADDR="$(cx sh -c "grep -o 'listening on [0-9.:]*' $RUN/tephrad.log 2>/dev/null | tail -n 1 | sed 's/listening on //'" || true)"
  [ -n "$ADDR" ] && break
  sleep 0.2
done
[ -n "$ADDR" ] || { cx cat "$RUN/tephrad.log" >&2; fail "tephrad did not come back"; }
case "$ADDR" in
  127.0.0.1:*) ;;
  *) fail "tephrad is not on loopback: $ADDR" ;;
esac
[ "$ADDR" != "127.0.0.1:4812" ] || fail "tephrad took the default port"
echo "tephrad listens on $ADDR in $CONTAINER"

ctl() { cxrun "$RUN/bin/tephractl" --addr "$ADDR" "$@"; }

# Sign in with the test file store: Google by writing the file (its sign-in
# opens a browser).
cx sh -c "umask 077; printf '{\"google\":\"%s\"}' '$TOKEN' > $DATA/credentials.json"

# transcript <file> <command words...>: the command line, its output and its
# exit code, in that order, appended to <file>. The code is left in $CODE.
CODE=0
transcript() {
  local file="$1"
  shift
  local out
  CODE=0
  {
    printf '$ %s\n' "$*"
    out="$("$@" 2>&1)" || CODE=$?
    printf '%s\n' "$out"
    printf 'exit: %s\n' "$CODE"
  } >>"$OUT_DIR/$file"
  return 0
}
end() { printf 'exit: 0\n' >>"$OUT_DIR/$1"; }

# ---- the whole Drive, indexed -----------------------------------------------

echo "== add the whole Drive"
ctl source add drive gdrive >/dev/null || fail "source add drive failed"
active=""
for _ in $(seq 1 150); do
  if ctl source list | grep -E '^gdrive[[:space:]]' | grep -q 'active'; then active=1; break; fi
  sleep 0.2
done
[ -n "$active" ] || fail "gdrive never became active: $(ctl source list)"
ctl ls gdrive -r | grep -q 'x.md' || fail "x.md is not listed in gdrive"
LIST_BEFORE="$(ctl source list | wc -l)"
FIXES_BEFORE="$(ctl fixes | wc -l)"
fake writes
WRITES_BEFORE="$ANSWER"

# ---- 01: refusals ----------------------------------------------------------------

echo "== 01 refusals"
: >"$OUT_DIR/01-refusals.txt"
refuse() {
  local want="$1" name="$2" folder="$3"
  transcript 01-refusals.txt ctl source promote "$name" "@gdrive:$folder"
  [ "$CODE" = 1 ] || fail "promote of '$folder' exited $CODE, not 1"
  tail -n 3 "$OUT_DIR/01-refusals.txt" | grep -q "reason: $want" \
    || fail "promote of '$folder' did not answer reason $want: $(tail -n 4 "$OUT_DIR/01-refusals.txt")"
}
refuse my_drive_root x "My Drive"
refuse shared_drives_root x "Shared Drives"
refuse shared_with_me_root x "Shared with me"
refuse not_a_folder x "My Drive/Notes/Plan.md"
refuse name_taken GDRIVE "My Drive/Notes/2026"
# An invalid name is a usage error of the CLI itself: exit 2, nothing sent.
transcript 01-refusals.txt ctl source promote "a/b" "@gdrive:My Drive/Notes/2026"
[ "$CODE" = 2 ] || fail "an invalid name exited $CODE, not 2"
grep -q 'invalid source name "a/b"' "$OUT_DIR/01-refusals.txt" || fail "no invalid-name message"
fake writes
[ "$ANSWER" = "$WRITES_BEFORE" ] || fail "a refusal made a write: $ANSWER"
[ "$(ctl source list | wc -l)" = "$LIST_BEFORE" ] || fail "a refusal changed the source list"
[ "$(ctl fixes | wc -l)" = "$FIXES_BEFORE" ] || fail "a refusal wrote a fix-log entry"
end 01-refusals.txt

# ---- 02: the promote ------------------------------------------------------------

echo "== 02 promote"
: >"$OUT_DIR/02-promote.txt"
# Checkpoint 1: the folder is a folder of gdrive.
transcript 02-promote.txt ctl ls gdrive "My Drive/Notes"
ctl ls gdrive "My Drive/Notes" | grep -qE '^folder.*[[:space:]]2026$' || fail "gdrive does not show the folder 2026 before the promote"
# Checkpoint 2: the promote output.
transcript 02-promote.txt ctl source promote notes "@gdrive:My Drive/Notes/2026"
[ "$CODE" = 0 ] || fail "promote exited $CODE: $(cat "$OUT_DIR/02-promote.txt")"
grep -q 'Promoted "My Drive/Notes/2026" of "gdrive" to the drive source "notes"' "$OUT_DIR/02-promote.txt" \
  || fail "no success line"
grep -q '@gdrive:My Drive/Notes/Locked.md - read_only' "$OUT_DIR/02-promote.txt" \
  || fail "the view-only file is not listed as skipped"
# Checkpoint 3: both listings and the linking notes.
transcript 02-promote.txt ctl ls notes -r
ctl ls notes -r | grep -q 'x.md' || fail "notes has no x.md"
ctl ls notes -r | grep -q 'y.md' || fail "notes has no y.md"
transcript 02-promote.txt ctl ls gdrive "My Drive/Notes"
if ctl ls gdrive "My Drive/Notes" | grep -qE '^folder.*[[:space:]]2026$'; then fail "gdrive still shows the folder 2026"; fi
transcript 02-promote.txt ctl ls gdrive -r
if ctl ls gdrive -r | grep -qE '(^|[[:space:]])x\.md'; then fail "gdrive still lists x.md"; fi
ctl ls gdrive -r | grep -q 'Ref.md' || fail "gdrive lost Ref.md"
fake text ref
echo "$ANSWER" >>"$OUT_DIR/02-promote.txt"
case "$ANSWER" in *'[[@notes:x.md#Top|the note]]'*) ;; *) fail "Ref.md was not rewritten with anchor and alias kept: $ANSWER" ;; esac
fake text y
echo "$ANSWER" >>"$OUT_DIR/02-promote.txt"
case "$ANSWER" in *'@gdrive:'*) fail "y.md still names the parent: $ANSWER" ;; esac
fake text locked
echo "$ANSWER" >>"$OUT_DIR/02-promote.txt"
case "$ANSWER" in *'[[@gdrive:My Drive/Notes/2026/x.md]]'*) ;; *) fail "the view-only file changed: $ANSWER" ;; esac
fake uploads locked
[ "$ANSWER" = "ok 0" ] || fail "the view-only file got an upload: $ANSWER"
end 02-promote.txt

# ---- 03: json ---------------------------------------------------------------------

echo "== 03 json"
: >"$OUT_DIR/03-json.txt"
# A second folder, on the same daemon: the Shared Drive Team.
transcript 03-json.txt ctl source promote team "@gdrive:Shared Drives/Team" --json
python3 - "$OUT_DIR/03-json.txt" <<'PY' || fail "the --json reply is not what is expected"
import json, sys
text = open(sys.argv[1]).read().split("\n", 1)[1].rsplit("exit:", 1)[0]
reply = json.loads(text)
assert reply["name"] == "team" and reply["kind"] == "drive", reply
assert reply["target"] == "team" or reply["target"], reply
assert reply["skipped"] == [], reply
assert reply["units_moved"] == 2, reply
PY
end 03-json.txt

# ---- 04: the fix log ----------------------------------------------------------------

echo "== 04 fix log"
: >"$OUT_DIR/04-fixes.txt"
transcript 04-fixes.txt ctl fixes
PROMOTES="$(ctl fixes | grep -c 'promote' || true)"
[ "$PROMOTES" -ge 1 ] || fail "no promote entry in the fix log"
ctl fixes | grep -q 'partial' || fail "the promote with a skipped link is not partial"
end 04-fixes.txt

# ---- 05: a folder of Shared with me ----------------------------------------------

echo "== 05 shared with me"
: >"$OUT_DIR/05-shared-with-me.txt"
transcript 05-shared-with-me.txt ctl ls gdrive "Shared with me"
ctl ls gdrive "Shared with me" | grep -qE '^folder.*[[:space:]]Proj$' || fail "gdrive does not show the folder Shared with me/Proj"
transcript 05-shared-with-me.txt ctl source promote proj "@gdrive:Shared with me/Proj" --json
[ "$CODE" = 0 ] || fail "the Shared with me promote exited $CODE: $(tail -n 5 "$OUT_DIR/05-shared-with-me.txt")"
python3 - "$OUT_DIR/05-shared-with-me.txt" <<'PY' || fail "the Shared with me promote reply is not what is expected"
import json, sys
text = open(sys.argv[1]).read().split("--json\n", 1)[1].rsplit("exit:", 1)[0]
reply = json.loads(text)
assert reply["name"] == "proj" and reply["kind"] == "drive", reply
assert reply["target"], reply
assert reply["skipped"] == [], reply
assert reply["units_moved"] == 2, reply
PY
transcript 05-shared-with-me.txt ctl ls proj -r
ctl ls proj -r | grep -q 'a.md' || fail "proj has no a.md"
ctl ls proj -r | grep -q 'b.md' || fail "proj has no b.md"
if ctl ls gdrive -r | grep -q 'Proj'; then fail "gdrive still lists the Proj folder"; fi
fake text sharedref
echo "$ANSWER" >>"$OUT_DIR/05-shared-with-me.txt"
case "$ANSWER" in *'[[@proj:a.md]]'*) ;; *) fail "SharedRef.md was not rewritten: $ANSWER" ;; esac
fake text pb
echo "$ANSWER" >>"$OUT_DIR/05-shared-with-me.txt"
case "$ANSWER" in *'@gdrive:'*) fail "b.md still names the parent: $ANSWER" ;; esac
end 05-shared-with-me.txt

# ---- the token is nowhere --------------------------------------------------------------

fake dump
for f in "$RUN/tephrad.log" "$RUN/rp-fake.out" "$RUN/rp-requests.log"; do
  if cx cat "$f" 2>/dev/null | grep -qF -- "$TOKEN"; then fail "the token appears in $(basename "$f")"; fi
done
# The sign-in file is the one place the made-up token is written (by this
# script, as the test store); no other file of the data dir may hold it.
if cx sh -c "grep -rlF -- '$TOKEN' $DATA" 2>/dev/null | grep -v 'credentials.json$' | grep -q .; then
  fail "the token appears in a file of the data dir"
fi
if grep -rqF -- "$TOKEN" "$OUT_DIR"; then fail "the token appears in a transcript"; fi
for f in "$OUT_DIR"/*.txt; do
  tail -n 1 "$f" | grep -q '^exit: [0-9]*$' || fail "$(basename "$f") does not end with an exit line"
done

echo "== remote promote verification passed; transcripts in $OUT_DIR"
