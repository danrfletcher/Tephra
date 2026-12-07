#!/usr/bin/env bash
# PR-14 container verification: a rename on GitHub is fixed by one API commit
# (G16, GP10, E26, F2, F3).
#
# Builds the workspace, starts a throwaway tephrad (own XDG config/data dir, a
# free loopback port it picks itself, never the default 4812) against the
# fake GitHub of `tephra-remote/examples/fix_fake` (loopback only, driven
# through a pipe) and a REAL git clone whose `origin` is a local bare
# repository standing in for GitHub's git side (the fake's two sides are
# separate: this script mirrors Dan's rename, and Tephra's commit, into the
# bare repository, as the one real GitHub does by itself). Each transcript
# goes to verify/remote-pr-14/*.txt (override the folder with OUT_DIR).
#
#   01-checkpoint1.txt  `source list`: github-atlas active, a clean clone,
#                       README.md linking docs/setup.md
#   02-checkpoint2.txt  Dan renames docs/setup.md and pushes; after one sync
#                       `fixes` shows the entry, and the tip of the branch is
#                       Tephra's commit with the exact message
#   03-checkpoint3.txt  the clean clone fast-forwarded: `git log -1`, the new
#                       link in README.md, a reflog with no rebase, merge,
#                       reset or force entry
#   04-checkpoint4.txt  the same with an unpushed local commit: only a fetch,
#                       `source list` prints `behind by 1 (Tephra fix)`, HEAD
#                       and the working tree untouched, `git push` fails
#   05-fence.txt        what reached the server: nothing but the commit's own
#                       writes, no DELETE, and no token in anything
#
# The poll interval is 60 s of real time, so a whole run takes about eight
# minutes. Every transcript ends with an "exit: <code>" line. The script exits
# non-zero if any result is wrong. It starts two processes (tephrad and the
# fake), records their PIDs and stops only those PIDs on exit.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
OUT_DIR="${OUT_DIR:-$ROOT/verify/remote-pr-14}"
# Waiting for a poll: one interval plus the time a poll and a fix take.
POLL_WAIT="${POLL_WAIT:-130}"
# A made-up sign-in: the fake accepts any token. It must appear nowhere.
TOKEN="ghp_pr14verifyFAKEtoken0123456789abcdefXYZ"
SRC=github-atlas

WORK="$(mktemp -d "${TMPDIR:-/tmp}/remote-pr14-verify.XXXXXX")"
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
  echo "remote-pr-14.sh: FAIL: $*" >&2
  exit 1
}

echo "== build"
FEATURES="tephrad/test-credential-store,tephractl/test-credential-store,tephra-remote/test-support"
(cd "$ROOT" && cargo build -p tephrad -p tephractl -p tephra-remote --features "$FEATURES" --bins --example fix_fake)
# Copies, so a `cargo test` run in the same checkout while this script waits
# cannot replace the daemon (it would be built without the test credential
# store).
mkdir -p "$WORK/bin"
cp "$ROOT/target/debug/tephrad" "$ROOT/target/debug/tephractl" "$ROOT/target/debug/examples/fix_fake" "$WORK/bin/"
TEPHRAD="$WORK/bin/tephrad"
TEPHRACTL="$WORK/bin/tephractl"
FAKE="$WORK/bin/fix_fake"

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

# fake <command...>: one command, and wait (bounded) for its answer line. The
# answer is left in $FAKE_ANSWER.
FAKE_ANSWER=""
fake() {
  local before after=0
  before="$(wc -l <"$WORK/fake.out")"
  echo "$*" >&7
  for _ in $(seq 1 100); do
    after="$(wc -l <"$WORK/fake.out")"
    [ "$after" -gt "$before" ] && break
    sleep 0.1
  done
  [ "$after" -gt "$before" ] || fail "the fake did not answer: $*"
  FAKE_ANSWER="$(tail -n 1 "$WORK/fake.out")"
  case "$FAKE_ANSWER" in ok*) ;; *) fail "the fake refused: $FAKE_ANSWER" ;; esac
}

# ---- tephrad ----------------------------------------------------------------

export XDG_CONFIG_HOME="$WORK/xdg-config"
export XDG_DATA_HOME="$WORK/xdg-data"
mkdir -p "$XDG_CONFIG_HOME/tephra" "$XDG_DATA_HOME/tephra"
cat >"$XDG_CONFIG_HOME/tephra/config.toml" <<EOF
listen_addr = "$ADDR"
data_dir = "$XDG_DATA_HOME/tephra"
log_level = "info"
github_api_url = "$GITHUB_URL"
test_credential_file = "credentials.json"
EOF

ctl() { "$TEPHRACTL" --addr "$ADDR" "$@"; }

echo "== start tephrad on $ADDR"
"$TEPHRAD" --config "$XDG_CONFIG_HOME/tephra/config.toml" >>"$WORK/tephrad.log" 2>&1 &
DAEMON_PID=$!
echo "tephrad pid $DAEMON_PID"
ready=""
for _ in $(seq 1 100); do
  kill -0 "$DAEMON_PID" 2>/dev/null || { cat "$WORK/tephrad.log" >&2; fail "tephrad exited early"; }
  if ctl source list >/dev/null 2>&1; then ready=1; break; fi
  sleep 0.2
done
[ -n "$ready" ] || fail "tephrad did not answer on $ADDR"
# `auth` commands take no --addr: they read the same config.toml.
printf '%s\n' "$TOKEN" | "$TEPHRACTL" auth github - >"$WORK/auth.out" 2>&1 || { cat "$WORK/auth.out" >&2; fail "sign-in failed"; }

mkdir -p "$OUT_DIR"
rm -f "$OUT_DIR"/*.txt

# transcript <file> <command words...>: the command line and its output,
# appended to <file>. The exit line is written by `done_with`.
transcript() {
  local file="$1"
  shift
  {
    local code=0
    local out
    printf '$ %s\n' "$*"
    out="$("$@" 2>&1)" || code=$?
    printf '%s\n' "$out"
    [ "$code" = 0 ] || printf '(exit %s)\n' "$code"
  } >>"$OUT_DIR/$file"
  return 0
}
note() { printf '%s\n' "$2" >>"$OUT_DIR/$1"; }
done_with() { printf 'exit: 0\n' >>"$OUT_DIR/$1"; }

# ---- git: Dan's side ---------------------------------------------------------

GIT_AUTHOR="-c user.name=Dan -c user.email=dan@example.com -c commit.gpgsign=false -c protocol.file.allow=always"
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null GIT_TERMINAL_PROMPT=0
# shellcheck disable=SC2086
gitin() { local dir="$1"; shift; git $GIT_AUTHOR -C "$dir" "$@"; }

BARE="$WORK/origin.git"
MIRROR="$WORK/mirror"
CLONE="$XDG_DATA_HOME/tephra/remote/$SRC/clone"
OLD1=docs/setup.md
NEW1=docs/install.md
OLD2=docs/install.md
NEW2=docs/guide.md
msg() { printf 'Tephra: update links after rename %s \xe2\x86\x92 %s' "$1" "$2"; }

# until_cond <seconds> <description> <command...>: wait (bounded) until the
# command succeeds.
until_cond() {
  local seconds="$1" what="$2" i
  shift 2
  for i in $(seq 1 "$seconds"); do
    if "$@" >/dev/null 2>&1; then return 0; fi
    sleep 1
  done
  fail "timed out (${seconds}s) waiting for: $what"
}

fix_count() { ctl fixes | grep -c ' applied' || true; }
fixes_applied_ge() { [ "$(fix_count)" -ge "$1" ]; }
tip_is() { fake last; case "$FAKE_ANSWER" in *"$1") return 0 ;; *) return 1 ;; esac; }
clone_subject_is() { [ "$(gitin "$CLONE" log -1 --format=%s 2>/dev/null)" = "$1" ]; }

# mirror_to_git <message>: the fake's tip as the next commit of the bare
# repository (a rename by Dan, or the commit Tephra made).
mirror_to_git() {
  fake tree "$MIRROR"
  gitin "$MIRROR" add -A
  gitin "$MIRROR" commit -q --allow-empty -m "$1"
  gitin "$MIRROR" push -q origin main
}

# ---- 01: checkpoint 1 -------------------------------------------------------

: >"$OUT_DIR/01-checkpoint1.txt"
ctl source add github "$SRC" danrfletcher/atlas >/dev/null || fail "source add failed"
until_cond 60 "$SRC active" sh -c "'$TEPHRACTL' --addr '$ADDR' source list | grep -Eq '^${SRC}[[:space:]]+active'"
git init -q --bare -b main "$BARE"
git init -q -b main "$MIRROR"
gitin "$MIRROR" remote add origin "$BARE"
mirror_to_git first
mkdir -p "$(dirname "$CLONE")"
git $GIT_AUTHOR clone -q -b main "$BARE" "$CLONE"
# One sync, so the daemon has looked at the clone.
polls() { fake dump; grep -c '/commits/' "$WORK/requests.log" || true; }
wait_poll() {
  local start i
  start="$(polls)"
  for i in $(seq 1 "$POLL_WAIT"); do
    [ "$(polls)" -gt "$start" ] && { sleep 3; return 0; }
    sleep 1
  done
  fail "no poll reached the server within $POLL_WAIT s"
}
wait_poll
transcript 01-checkpoint1.txt ctl source list
transcript 01-checkpoint1.txt cat "$CLONE/README.md"
transcript 01-checkpoint1.txt git -C "$CLONE" status --short --branch
ctl source list | grep -Eq "^${SRC}[[:space:]]+active" || fail "$SRC is not active"
ctl source list | grep -q 'not pushed\|behind' && fail "the clone is not clean and in step"
grep -q "\[\[@$SRC:$OLD1\]\]" "$CLONE/README.md" || fail "README.md does not link $OLD1"
[ -z "$(gitin "$CLONE" status --porcelain)" ] || fail "the clone is not clean"
done_with 01-checkpoint1.txt

# ---- 02: checkpoint 2 -------------------------------------------------------

: >"$OUT_DIR/02-checkpoint2.txt"
README_STATE_BEFORE="$(ctl ls "$SRC" -r | grep -F README.md || true)"
fake rename "$OLD1" "$NEW1"
mirror_to_git "rename"
note 02-checkpoint2.txt "(Dan renamed $OLD1 to $NEW1 and pushed; waiting for one sync)"
until_cond "$POLL_WAIT" "a fix applied" fixes_applied_ge 1
EXPECT1="$(msg "$OLD1" "$NEW1")"
fake last
transcript 02-checkpoint2.txt ctl fixes
note 02-checkpoint2.txt "tip of the branch on GitHub: $FAKE_ANSWER"
[ "$(ctl fixes | grep -vc '^    commit message: ')" = 1 ] || fail "fixes does not show exactly one entry"
# C33: the entry carries the exact commit message, as the log kept it.
[ "$(ctl fixes | grep -Fxc "    commit message: $EXPECT1")" = 1 ] || fail "fixes does not print the exact commit message '$EXPECT1': $(ctl fixes)"
ctl fixes | grep -Eq " $OLD1 -> $NEW1 \(2 files\) applied" || fail "the fix entry is not applied with two files: $(ctl fixes)"
case "$FAKE_ANSWER" in *" $EXPECT1") ;; *) fail "the commit message is not exact: $FAKE_ANSWER" ;; esac
fake file README.md
note 02-checkpoint2.txt "README.md on GitHub: $FAKE_ANSWER"
case "$FAKE_ANSWER" in *"[[@$SRC:$NEW1]]"*) ;; *) fail "README.md on GitHub has no new link" ;; esac
# F12: the fix's re-read left nothing behind.
transcript 02-checkpoint2.txt ctl ls "$SRC" -r
[ "$(ctl ls "$SRC" -r | grep -F README.md || true)" = "$README_STATE_BEFORE" ] || fail "README.md changed state because of the fix"
done_with 02-checkpoint2.txt

# ---- 03: checkpoint 3 -------------------------------------------------------

: >"$OUT_DIR/03-checkpoint3.txt"
mirror_to_git "$EXPECT1"
note 03-checkpoint3.txt "(the commit is on the git side; waiting for one sync)"
until_cond "$POLL_WAIT" "the clone to have the fix" clone_subject_is "$EXPECT1"
transcript 03-checkpoint3.txt git -C "$CLONE" log -1 --format=%B
transcript 03-checkpoint3.txt cat "$CLONE/README.md"
transcript 03-checkpoint3.txt git -C "$CLONE" status --short --branch
transcript 03-checkpoint3.txt git -C "$CLONE" reflog
grep -q "\[\[@$SRC:$NEW1\]\]" "$CLONE/README.md" || fail "the clone's README.md has no new link"
[ -z "$(gitin "$CLONE" status --porcelain)" ] || fail "the clone is not clean after the fast-forward"
if gitin "$CLONE" reflog | grep -Eiq 'rebase|merge: |reset|force|cherry-pick|revert'; then
  gitin "$CLONE" reflog | grep -Ei 'rebase|merge: |reset|force|cherry-pick|revert' | grep -viq 'fast-forward' && fail "the clone's reflog has a rebase, merge, reset or force entry"
fi
done_with 03-checkpoint3.txt

# ---- 04: checkpoint 4 -------------------------------------------------------

: >"$OUT_DIR/04-checkpoint4.txt"
# Dan renames again from his own clone: the clone has the rename, then a
# commit of his own that is not pushed.
fake rename "$OLD2" "$NEW2"
mirror_to_git "second rename"
until_cond "$POLL_WAIT" "Dan's clone to have the second rename" sh -c "git $GIT_AUTHOR -C '$CLONE' pull -q --ff-only origin main || true; [ \"\$(git -C '$CLONE' log -1 --format=%s)\" = 'second rename' ]"
printf 'mine\n' >"$CLONE/mine.md"
gitin "$CLONE" add mine.md
gitin "$CLONE" commit -q -m "mine"
note 04-checkpoint4.txt "(Dan has an unpushed commit; waiting for the fix)"
until_cond "$POLL_WAIT" "the second fix applied" fixes_applied_ge 2
EXPECT2="$(msg "$OLD2" "$NEW2")"
fake last
case "$FAKE_ANSWER" in *" $EXPECT2") ;; *) fail "the second commit message is not exact: $FAKE_ANSWER" ;; esac
transcript 04-checkpoint4.txt ctl fixes
mirror_to_git "$EXPECT2"
HEAD_BEFORE="$(gitin "$CLONE" rev-parse HEAD)"
TREE_BEFORE="$(gitin "$CLONE" status --porcelain=v1 -uall)"
note 04-checkpoint4.txt "(the fix commit is on the git side; waiting for one sync)"
until_cond "$POLL_WAIT" "source list to say behind by 1 (Tephra fix)" sh -c "'$TEPHRACTL' --addr '$ADDR' source list | grep -q 'behind by 1 (Tephra fix)'"
transcript 04-checkpoint4.txt ctl source list
transcript 04-checkpoint4.txt git -C "$CLONE" log --oneline -3
transcript 04-checkpoint4.txt git -C "$CLONE" status --short --branch
[ "$(gitin "$CLONE" rev-parse HEAD)" = "$HEAD_BEFORE" ] || fail "HEAD of the clone moved"
[ "$(gitin "$CLONE" status --porcelain=v1 -uall)" = "$TREE_BEFORE" ] || fail "the working tree of the clone changed"
grep -q "\[\[@$SRC:$NEW1\]\]" "$CLONE/README.md" || fail "the working tree was changed by Tephra (README.md)"
PUSH_CODE=0
PUSH_OUT="$(gitin "$CLONE" push origin main 2>&1)" || PUSH_CODE=$?
{ printf '$ git push origin main\n%s\n(exit %s)\n' "$PUSH_OUT" "$PUSH_CODE"; } >>"$OUT_DIR/04-checkpoint4.txt"
[ "$PUSH_CODE" != 0 ] || fail "Dan's push was not rejected"
if gitin "$CLONE" reflog | grep -Eiq 'rebase|merge: |reset|force|cherry-pick|revert'; then fail "the clone's reflog has a rebase, merge, reset or force entry"; fi
done_with 04-checkpoint4.txt

# ---- 05: the fence ------------------------------------------------------------

: >"$OUT_DIR/05-fence.txt"
fake dump
{
  echo "requests that were not a GET:"
  grep -v '^GET ' "$WORK/requests.log" || true
  echo "(a blob, a tree, a commit and one ref update per fix; no DELETE, no push of a ref but heads/main)"
} >>"$OUT_DIR/05-fence.txt"
if grep -q '^DELETE ' "$WORK/requests.log"; then fail "a DELETE reached the server"; fi
if grep -v '^GET ' "$WORK/requests.log" | grep -Ev '/git/(blobs|trees|commits)$|/git/refs/heads/main$' | grep -q .; then
  fail "a write reached the server that is not a blob, tree, commit or an update of heads/main"
fi
[ "$(grep -c '^PATCH .*/git/refs/heads/main$' "$WORK/requests.log")" = 2 ] || fail "not exactly two ref updates (one per rename)"
if grep -rq "$TOKEN" "$OUT_DIR" "$WORK/tephrad.log" "$WORK/fake.out" "$WORK/requests.log" "$WORK/auth.out" 2>/dev/null; then
  fail "the token appears in a log, a transcript or an answer"
fi
done_with 05-fence.txt

for f in "$OUT_DIR"/*.txt; do
  tail -n 1 "$f" | grep -q '^exit: [0-9]*$' || fail "$(basename "$f") does not end with an exit line"
done

echo "== PR-14 verification passed; transcripts in $OUT_DIR"
