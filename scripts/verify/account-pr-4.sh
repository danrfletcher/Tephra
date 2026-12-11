#!/usr/bin/env bash
# tephra-3 PR-4 verification: the first index of a whole-account GitHub
# source reads ONE tarball per repo (G2, GP2, E2, E12).
#
# Builds the workspace, starts a throwaway tephrad (own XDG config/data dir,
# a free loopback port it picks itself, never the default 4812) against
# `tephra-remote/examples/account_fake` (a 209-repo account signed in as
# `danrfletcher`, loopback only, driven through a pipe), and saves each
# transcript to verify/account-pr-4/*.txt (override with OUT_DIR):
#
#   01-cut.txt       the download of the second repo is cut: `source list`
#                    shows the source offline, one repo read
#   02-restart.txt   tephrad is restarted: the repo that finished is not
#                    asked for again, the cut one and the rest are, and the
#                    source becomes active
#   03-full.txt      the source is removed and added again with no cut: 208
#                    tarball requests (one per repo that has a commit, none
#                    for the empty one), each at the listed commit sha, no
#                    blob or contents request, no Authorization header on
#                    a download, `ls` shows the three owners, `search`
#                    finds a block of each, nothing under <data>/remote,
#                    the daemon's own TMPDIR (empty at the start) is still
#                    empty and no .tar, .gz or .tgz file is on disk, and
#                    the binary, the LFS pointer and the symlink of
#                    danrfletcher/repo-100 are listed by name
#
# Every transcript ends with an "exit: <code>" line. The script exits
# non-zero if any result is wrong. It starts two processes (tephrad and the
# fake), records their PIDs and stops only those PIDs on exit.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
OUT_DIR="${OUT_DIR:-$ROOT/verify/account-pr-4}"
# A made-up sign-in: the fake accepts any token. It must appear nowhere.
TOKEN="ghp_account_pr4_verify_0000000000000000"

WORK="$(mktemp -d "${TMPDIR:-/tmp}/account-pr4-verify.XXXXXX")"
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
  echo "account-pr-4.sh: FAIL: $*" >&2
  exit 1
}

echo "== build"
FEATURES="tephrad/test-credential-store,tephractl/test-credential-store,tephra-remote/test-support"
(cd "$ROOT" && cargo build -p tephrad -p tephractl -p tephra-remote --features "$FEATURES" --bins --example account_fake)
TARGET="${CARGO_TARGET_DIR:-$ROOT/target}"
mkdir -p "$WORK/bin"
cp "$TARGET/debug/tephrad" "$TARGET/debug/tephractl" "$TARGET/debug/examples/account_fake" "$WORK/bin/"
TEPHRAD="$WORK/bin/tephrad"
TEPHRACTL="$WORK/bin/tephractl"
FAKE="$WORK/bin/account_fake"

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
PORT="$(pick_port)"
[ "$PORT" != "4812" ] || fail "picked the product's default port"
ADDR="127.0.0.1:$PORT"

# ---- the fake, steered through a pipe ---------------------------------------

mkfifo "$WORK/fake.in"
"$FAKE" "$WORK/url" "$WORK/requests.log" <"$WORK/fake.in" >"$WORK/fake.out" 2>"$WORK/fake.err" &
FAKE_PID=$!
exec 7>"$WORK/fake.in"
echo "fake pid $FAKE_PID"
for _ in $(seq 1 100); do
  [ -s "$WORK/url" ] && break
  kill -0 "$FAKE_PID" 2>/dev/null || { cat "$WORK/fake.err" >&2; fail "the fake exited early"; }
  sleep 0.1
done
[ -s "$WORK/url" ] || fail "the fake never wrote its URL"
GITHUB_URL="$(cat "$WORK/url")"
case "$GITHUB_URL" in
  http://127.0.0.1:*) ;;
  *) fail "the fake is not on loopback: $GITHUB_URL" ;;
esac

fake() {
  local before after
  before="$(wc -l <"$WORK/fake.out")"
  echo "$*" >&7
  for _ in $(seq 1 100); do
    after="$(wc -l <"$WORK/fake.out")"
    [ "$after" -gt "$before" ] && break
    sleep 0.1
  done
  [ "$after" -gt "$before" ] || fail "the fake did not answer: $*"
  tail -n 1 "$WORK/fake.out" | grep -q '^ok ' || fail "the fake refused: $(tail -n 1 "$WORK/fake.out")"
}

# ---- tephrad ----------------------------------------------------------------

export XDG_CONFIG_HOME="$WORK/xdg-config"
export XDG_DATA_HOME="$WORK/xdg-data"
mkdir -p "$XDG_CONFIG_HOME/tephra" "$XDG_DATA_HOME/tephra"
cat >"$XDG_CONFIG_HOME/tephra/config.toml" <<CFG
listen_addr = "$ADDR"
data_dir = "$XDG_DATA_HOME/tephra"
log_level = "info"
github_api_url = "$GITHUB_URL"
test_credential_file = "credentials.json"
CFG

ctl() { "$TEPHRACTL" --addr "$ADDR" "$@"; }

start_daemon() {
  # The daemon's TMPDIR is a directory of its own, empty at the start (F1).
  mkdir -p "$WORK/daemon-tmp"
  TMPDIR="$WORK/daemon-tmp" "$TEPHRAD" --config "$XDG_CONFIG_HOME/tephra/config.toml" >>"$WORK/tephrad.log" 2>&1 &
  DAEMON_PID=$!
  echo "tephrad pid $DAEMON_PID"
  local ready=""
  for _ in $(seq 1 100); do
    kill -0 "$DAEMON_PID" 2>/dev/null || { cat "$WORK/tephrad.log" >&2; fail "tephrad exited early"; }
    if ctl source list >/dev/null 2>&1; then ready=1; break; fi
    sleep 0.2
  done
  [ -n "$ready" ] || fail "tephrad did not answer on $ADDR"
}

stop_daemon() {
  kill "$DAEMON_PID" 2>/dev/null || true
  wait "$DAEMON_PID" 2>/dev/null || true
  DAEMON_PID=""
}

echo "== start tephrad on $ADDR"
start_daemon
printf '%s\n' "$TOKEN" | "$TEPHRACTL" auth github - >"$WORK/auth.out" 2>&1 || { cat "$WORK/auth.out" >&2; fail "sign-in failed"; }

mkdir -p "$OUT_DIR"
rm -f "$OUT_DIR"/*.txt

transcript() {
  local file="$1"
  shift
  {
    local code=0
    local out
    printf '$ %s\n' "$*"
    out="$("$@" 2>&1)" || code=$?
    printf '%s\n' "$out"
    printf 'exit: %s\n' "$code"
  } >>"$OUT_DIR/$file"
  return 0
}

until_list() {
  local seconds="$1" pattern="$2" i
  for i in $(seq 1 "$seconds"); do
    if ctl source list 2>/dev/null | grep -Eq "$pattern"; then return 0; fi
    sleep 1
  done
  return 1
}

dump() {
  fake dump
  cp "$WORK/requests.log" "$1"
}

# ---- 01: a download cut part way ---------------------------------------------

echo "== 01 the second download is cut"
fake skip
fake cut 1
transcript 01-cut.txt ctl source add github gh
grep -q '^exit: 0$' "$OUT_DIR/01-cut.txt" || fail "source add github exited non-zero"
until_list 120 '^gh[[:space:]]+offline' || { ctl source list >&2; fail "gh did not go offline"; }
transcript 01-cut.txt ctl source list
dump "$WORK/after-cut.log"
N_CUT="$(grep -c ' /repos/.*/tarball/' "$WORK/after-cut.log" || true)"
[ "$N_CUT" = "2" ] || fail "expected 2 tarball requests before the cut stopped the pass, saw $N_CUT"
FIRST="$(grep -m1 ' /repos/.*/tarball/' "$WORK/after-cut.log" | sed -E 's#.* /repos/([^/]+/[^/]+)/tarball/.*#\1#')"
echo "finished before the cut: $FIRST"
{ echo "tarball requests before the stop: $N_CUT"; echo "first repo (finished): $FIRST"; } >>"$OUT_DIR/01-cut.txt"

# ---- 02: restart --------------------------------------------------------------

echo "== 02 restart"
stop_daemon
fake clear
start_daemon
until_list 180 '^gh[[:space:]]+active' || { ctl source list >&2; fail "gh did not become active after the restart"; }
transcript 02-restart.txt ctl source list
dump "$WORK/after-restart.log"
N_AGAIN="$(grep -c ' /repos/.*/tarball/' "$WORK/after-restart.log" || true)"
[ "$N_AGAIN" = "207" ] || fail "expected 207 tarball requests after the restart (208 minus the finished one), saw $N_AGAIN"
if grep -q " /repos/$FIRST/tarball/" "$WORK/after-restart.log"; then
  fail "the finished repo $FIRST was asked for again"
fi
{ echo "tarball requests after the restart: $N_AGAIN"; echo "the finished repo was not asked for again"; } >>"$OUT_DIR/02-restart.txt"

# ---- 03: a whole first index ----------------------------------------------------

echo "== 03 a whole index"
transcript 03-full.txt ctl source remove gh
fake clear
transcript 03-full.txt ctl source add github gh
until_list 180 '^gh[[:space:]]+active' || { ctl source list >&2; fail "gh did not become active"; }
transcript 03-full.txt ctl source list
ctl source list | grep -q 'github (all repos)' || fail "source list does not say github (all repos)"
dump "$WORK/full.log"
N_FULL="$(grep -c ' /repos/.*/tarball/' "$WORK/full.log" || true)"
[ "$N_FULL" = "208" ] || fail "expected 208 tarball requests, saw $N_FULL"
grep -Eq ' /repos/[^ ]*/(git/blobs|contents)/' "$WORK/full.log" && fail "a blob or contents request was made"
grep -q ' /repos/danrfletcher/empty-repo/tarball/' "$WORK/full.log" && fail "the empty repo was asked for a tarball"
# The listed commit sha is 40 hex characters at the end of every path.
grep ' /repos/.*/tarball/' "$WORK/full.log" | grep -Evq '/tarball/[0-9a-f]{40}( auth)?$' && fail "a tarball path does not end at a commit sha"
grep -q '^download .* auth' "$WORK/full.log" && fail "a download carried an Authorization header"
grep -c '^download ' "$WORK/full.log" | grep -q '^208$' || fail "expected 208 downloads"
{
  echo "tarball requests: $N_FULL"
  echo "blob or contents requests: 0"
  echo "downloads with an Authorization header: 0"
} >>"$OUT_DIR/03-full.txt"
transcript 03-full.txt ctl ls gh
for owner in danrfletcher northcoders nueral-dev; do
  ctl ls gh | grep -Eq "[[:space:]]$owner\$" || fail "ls gh does not show the folder $owner"
done
# The fake puts one word in each repo's notes: owner/repo-1 is ownerrepo1.
for repo in danrfletcher/repo-100 northcoders/course-05 nueral-dev/service-03; do
  word="$(printf '%s' "$repo" | tr -cd 'A-Za-z0-9')"
  transcript 03-full.txt ctl search "$word"
  ctl search "$word" | grep -q "$repo" || fail "search did not find a block of $repo"
done
[ -z "$(find "$XDG_DATA_HOME/tephra/remote" -type f 2>/dev/null)" ] || fail "a file was written under <data>/remote"
# The test credential store's own file is where a sign-in is kept; nothing
# else may hold the token.
LEAKS="$(grep -rl "$TOKEN" "$XDG_DATA_HOME" "$XDG_CONFIG_HOME" "$WORK/tephrad.log" "$OUT_DIR" 2>/dev/null | grep -v '/credentials.json$' || true)"
[ -z "$LEAKS" ] || fail "the token is in: $LEAKS"
echo "files under <data>/remote: 0" >>"$OUT_DIR/03-full.txt"
# F1: the daemon's TMPDIR is still empty, and no .tar, .gz or .tgz file is in
# it or in the data dir.
[ -z "$(find "$WORK/daemon-tmp" -mindepth 1 2>/dev/null)" ] || fail "the daemon's TMPDIR is not empty: $(find "$WORK/daemon-tmp" -mindepth 1)"
ARCHIVES="$(find "$WORK/daemon-tmp" "$XDG_DATA_HOME" -type f \( -iname '*.tar' -o -iname '*.gz' -o -iname '*.tgz' \) 2>/dev/null)"
[ -z "$ARCHIVES" ] || fail "an archive is on disk: $ARCHIVES"
{ echo "files in the daemon's TMPDIR: 0"; echo "archives (.tar .gz .tgz) in TMPDIR or the data dir: 0"; } >>"$OUT_DIR/03-full.txt"

# The odd entries of danrfletcher/repo-100 (a binary, an LFS pointer, a
# symlink) are kept listed by name and none of them was read.
transcript 03-full.txt ctl ls gh danrfletcher/repo-100 -r
LISTED="$(ctl ls gh danrfletcher/repo-100 -r)"
printf '%s\n' "$LISTED" | grep -Eq '^binary .*[[:space:]]logo\.png$' || fail "ls does not list the binary logo.png"
printf '%s\n' "$LISTED" | grep -Eq '[[:space:]]model\.md[[:space:]]+\[lfs_pointer\]$' || fail "ls does not list the LFS pointer model.md as lfs_pointer"
printf '%s\n' "$LISTED" | grep -Eq '[[:space:]]link\.md[[:space:]]+\[symlink\]$' || fail "ls does not list the symlink link.md as symlink"
echo "kept by name, unread: assets/logo.png (binary) notes/model.md (LFS pointer) link.md (symlink)" >>"$OUT_DIR/03-full.txt"

echo "== done: transcripts in $OUT_DIR"
