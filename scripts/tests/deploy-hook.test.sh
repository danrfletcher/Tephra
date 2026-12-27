#!/usr/bin/env bash
# Tests for the deploy and health hooks in .vector/deploy. Each case runs the
# real scripts, under /bin/bash, in a temp checkout with a temp HOME. `cargo`,
# `launchctl` and `security` are stubs on PATH, and the cargo stub "builds" a stub
# `tephractl` into the checkout's target/release, so it needs no Rust, no
# macOS tool and no network, and never touches a real daemon.
#
# The stubs model the daemon: what runs is a copy of the installed binary
# taken at `launchctl bootstrap`, and words in that copy decide how it
# behaves (BROKEN, NULLDOCS, CRASHLOOP, HANG, LOSE). So a restore only helps
# when the hook really puts the old file back and reloads the agent.
#
# Run: scripts/tests/deploy-hook.test.sh

set -u

REPO=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
WORK=$(mktemp -d "${TMPDIR:-/tmp}/deploy-hook-test.XXXXXX")
WORK=$(cd "$WORK" && pwd -P)
trap 'rm -rf "$WORK"' EXIT

REAL_GIT=$(command -v git)
MARKER="MARKER-TOKEN-0123456789abcdef"
LABEL=com.danrfletcher.tephrad
mkdir -p "$WORK/bin" "$WORK/stubs"

export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1
unset VECTOR_DEPLOY_SHA VECTOR_DEPLOY_PREV_SHA

# ---- stubs -----------------------------------------------------------------

cat >"$WORK/bin/cargo" <<'STUB'
#!/bin/bash
echo "cargo $*" >>"$STATE/calls"
env | grep -E '^(TEPHRA_|CARGO_TARGET_DIR|CARGO_BUILD_TARGET)' >>"$STATE/leaked-env"
sleep "${STUB_BUILD_SLEEP:-0}"
[ "${STUB_BUILD:-ok}" = fail ] && exit 101
mkdir -p target/release
echo "tephrad ${STUB_NEW:-v2}" >target/release/tephrad
cp "$STUBS/tephractl" target/release/tephractl
STUB

cat >"$WORK/bin/launchctl" <<'STUB'
#!/bin/bash
echo "launchctl $*" >>"$STATE/calls"
case "$1" in
  print) [ -f "$STATE/running" ] || exit 113 ;;
  bootout) rm -f "$STATE/running" ;;
  bootstrap)
    case "${STUB_BOOTSTRAP:-ok}" in
      fail) exit 5 ;;
      once) [ -f "$STATE/bootstrap-failed" ] || { touch "$STATE/bootstrap-failed"; exit 5; } ;;
    esac
    cp "$HOME/Library/Application Support/tephra/bin/tephrad" "$STATE/running" ;;
esac
STUB

# The keychain: the signing identity is there unless STUB_IDENTITY=missing.
cat >"$WORK/bin/security" <<'STUB'
#!/bin/bash
echo "security $*" >>"$STATE/calls"
[ "$*" = "find-certificate -c Tephra Local" ] || exit 2
[ "${STUB_IDENTITY:-present}" = present ] || exit 44
STUB

# The hooks must run no git command at all.
cat >"$WORK/bin/git" <<'STUB'
#!/bin/bash
echo "git $*" >>"$STATE/calls"
exit 1
STUB

cat >"$WORK/stubs/tephractl" <<'STUB'
#!/bin/bash
echo "tephractl $*" >>"$STATE/calls"
env | grep -E '^(TEPHRA_|CARGO_TARGET_DIR|CARGO_BUILD_TARGET)' >>"$STATE/leaked-env"
bin="$HOME/Library/Application Support/tephra/bin/tephrad"
plist="$HOME/Library/LaunchAgents/com.danrfletcher.tephrad.plist"
running=$(cat "$STATE/running" 2>/dev/null)

# A process that ignores SIGTERM, to prove the whole group is killed.
stall() {
  /bin/sh -c 'trap "" TERM; exec sleep 60' &
  echo $! >>"$STATE/stalled-pids"
  wait
}

case "$*" in
  "daemon status --json")
    case "$running" in *HANG*) stall ;; esac
    installed=false; up=false; pid=null; signer=null; docs=null
    [ -f "$plist" ] && installed=true
    [ -f "$bin" ] && signer='"Tephra Local"'
    if [ -n "$running" ]; then
      up=true; pid=4242; docs=true
      case "$running" in
        *BROKEN*) docs=false ;;
        *NULLDOCS*) docs=null ;;
        *CRASHLOOP*) echo x >>"$STATE/looped"; pid=$((5000 + $(wc -l <"$STATE/looped"))) ;;
      esac
    fi
    printf '{\n  "binary": null,\n  "documents_readable": %s,\n  "installed": %s,\n  "last_exit": null,\n  "pid": %s,\n  "plist": null,\n  "running": %s,\n  "signed_by": %s\n}\n' \
      "$docs" "$installed" "$pid" "$up" "$signer" ;;
  "source list --json")
    if [ ! -s "$STATE/sources" ]; then echo '[]'; exit 0; fi
    echo '['
    total=$(grep -c . "$STATE/sources"); n=0
    while read -r name status kind; do
      n=$((n + 1))
      case "$running" in *LOSE*) [ "$name" = notes ] && status=offline ;; esac
      echo '  {'
      if [ "$kind" = indexing ]; then printf '    "index_done": 1,\n    "index_total": 9,\n'; fi
      if [ "$kind" = github ]; then
        printf '    "kind": "github",\n'
        printf '    "skipped_repos": [\n      {\n        "name": "notes",\n        "status": "active"\n      }\n    ],\n'
      fi
      printf '    "last_scanned_at": 1,\n    "name": "%s",\n    "path": "/p/%s",\n    "status": "%s"\n' "$name" "$name" "$status"
      if [ "$n" = "$total" ]; then echo '  }'; else echo '  },'; fi
    done <"$STATE/sources"
    echo ']' ;;
  "daemon install")
    case "${STUB_INSTALL:-ok}" in
      nochange) echo "tephractl: codesign failed" >&2; exit 1 ;;
      hang) stall ;;
    esac
    mkdir -p "$(dirname "$bin")" "$(dirname "$plist")"
    cp "$(dirname "$0")/tephrad" "$bin"
    echo "plist of $(cat "$bin")" >"$plist"
    [ -n "${STUB_SOURCES_AFTER:-}" ] && printf '%s\n' "$STUB_SOURCES_AFTER" >"$STATE/sources"
    if [ "${STUB_INSTALL:-ok}" = unloaded ]; then
      rm -f "$STATE/running"
      echo "tephractl: launchctl bootstrap failed" >&2
      exit 1
    fi
    cp "$bin" "$STATE/running" ;;
  *) exit 2 ;;
esac
STUB
chmod +x "$WORK/bin/"* "$WORK/stubs/tephractl"

# ---- the temp checkout ------------------------------------------------------

CHECKOUT="$WORK/checkout"
mkdir -p "$CHECKOUT/.vector"
cp -R "$REPO/.vector/deploy" "$CHECKOUT/.vector/deploy"
echo 'target/' >"$CHECKOUT/.gitignore"
commit() {
  "$REAL_GIT" -C "$CHECKOUT" add -A &&
    "$REAL_GIT" -C "$CHECKOUT" -c user.name=t -c user.email=t@t commit -qm "$1"
}
"$REAL_GIT" -C "$CHECKOUT" init -q && commit first || exit 1
OLDER=$("$REAL_GIT" -C "$CHECKOUT" rev-parse HEAD)
echo newer >"$CHECKOUT/newer" && commit second || exit 1
NEWER=$("$REAL_GIT" -C "$CHECKOUT" rev-parse HEAD)

# ---- helpers ----------------------------------------------------------------

PASS=0
FAIL=0
CASE=
CODE=0

ok() {
  PASS=$((PASS + 1))
  echo "ok   - $CASE: $1"
}

bad() {
  FAIL=$((FAIL + 1))
  echo "FAIL - $CASE: $1 (exit=$CODE)"
  sed 's/^/       out: /' "$WORK/out" 2>/dev/null
  sed 's/^/       call: /' "$STATE/calls" 2>/dev/null
}

# is <name> <command...>
is() {
  local name=$1
  shift
  if "$@"; then ok "$name"; else bad "$name"; fi
}
is_not() {
  local name=$1
  shift
  if "$@"; then bad "$name"; else ok "$name"; fi
}

exited() { [ "$CODE" = "$1" ]; }
failed() { [ "$CODE" != 0 ]; }
said() { grep -qF -- "$1" "$WORK/out"; }
last_line() { [ "$(tail -n 1 "$WORK/out")" = "$1" ]; }
calls() { grep -c -- "^$1" "$STATE/calls" 2>/dev/null; }
called() { [ "$(calls "$1")" -gt 0 ]; }
count() { [ "$(calls "$1")" = "$2" ]; }
same() { cmp -s "$1" "$2"; }
holds() { [ "$(cat "$1" 2>/dev/null)" = "$2" ]; }
all_dead() {
  local pid
  [ -s "$STATE/stalled-pids" ] || return 1
  while read -r pid; do
    kill -0 "$pid" 2>/dev/null && return 1
  done <"$STATE/stalled-pids"
  return 0
}
clean_checkout() { [ -z "$("$REAL_GIT" -C "$CHECKOUT" status --porcelain)" ]; }

# fresh <case> [installed|none|binary|plist]: a new HOME and daemon state.
# `installed` (default) is a healthy daemon running "tephrad v1".
N=0
fresh() {
  CASE=$1
  N=$((N + 1))
  export HOME="$WORK/$N/home" STATE="$WORK/$N/state" STUBS="$WORK/stubs"
  unset STUB_BUILD STUB_BUILD_SLEEP STUB_NEW STUB_INSTALL STUB_BOOTSTRAP STUB_SOURCES_AFTER STUB_IDENTITY
  BIN="$HOME/Library/Application Support/tephra/bin/tephrad"
  PLIST="$HOME/Library/LaunchAgents/$LABEL.plist"
  BIN_BACKUP="$BIN.previous"
  PLIST_BACKUP="$(dirname "$BIN")/plist.previous"
  mkdir -p "$(dirname "$BIN")" "$(dirname "$PLIST")" "$HOME/.local/share/tephra" "$STATE"
  echo "$MARKER" >"$HOME/.local/share/tephra/token"
  echo "notes active" >"$STATE/sources"
  rm -rf "$CHECKOUT/target"
  local what=${2:-installed}
  case "$what" in installed | binary) echo "tephrad v1" >"$BIN" ;; esac
  case "$what" in installed | plist) echo "plist of tephrad v1" >"$PLIST" ;; esac
  if [ "$what" = installed ]; then cp "$BIN" "$STATE/running"; fi
  cp "$BIN" "$STATE/bin.before" 2>/dev/null
  cp "$PLIST" "$STATE/plist.before" 2>/dev/null
}

# Never run a hook against the real HOME, launchctl or keychain.
guard() {
  case "$HOME" in "$WORK"/*) ;; *) echo "abort: HOME is not the temp folder" >&2; exit 2 ;; esac
  [ "$(PATH="$WORK/bin:$PATH" command -v launchctl)" = "$WORK/bin/launchctl" ] ||
    { echo "abort: launchctl is not the stub" >&2; exit 2; }
  [ "$(PATH="$WORK/bin:$PATH" command -v security)" = "$WORK/bin/security" ] ||
    { echo "abort: security is not the stub" >&2; exit 2; }
}

# hook <deploy|health> [env assignments...]: runs it with the checkout as cwd.
# Output (both streams) in $WORK/out, the exit code in $CODE.
hook() {
  local name=$1
  shift
  guard
  (cd "$CHECKOUT" && env PATH="$WORK/bin:$PATH" \
    DEPLOY_HOOK_CHECK_DEADLINE=5 DEPLOY_HOOK_POLL=0.2 DEPLOY_HOOK_STABLE=1 \
    DEPLOY_HOOK_CALL_LIMIT=3 DEPLOY_HOOK_INSTALL_LIMIT=2 DEPLOY_HOOK_BOOTSTRAP_LIMIT=2 \
    "$@" /bin/bash ".vector/deploy/$name") >"$WORK/out" 2>&1
  CODE=$?
  cat "$WORK/out" >>"$WORK/all-out"
}
deploy() { hook deploy VECTOR_DEPLOY_SHA="$NEWER" "$@"; }

# The daemon is back on v1, by restore.
restored() {
  is "exits non-zero" failed
  is "last line" last_line "restored and healthy"
  is "binary restored" same "$BIN" "$STATE/bin.before"
  is "plist restored" same "$PLIST" "$STATE/plist.before"
  is "running the old binary" same "$STATE/running" "$STATE/bin.before"
  is "binary backup stays" same "$BIN_BACKUP" "$STATE/bin.before"
  is "plist backup stays" same "$PLIST_BACKUP" "$STATE/plist.before"
  is "bootstrapped, not kickstarted" called "launchctl bootstrap"
  is_not "no kickstart" called "launchctl kickstart"
}

# Installed files and daemon were left alone.
untouched() {
  is "binary untouched" same "$BIN" "$STATE/bin.before"
  is "plist untouched" same "$PLIST" "$STATE/plist.before"
  is_not "no bootout" called "launchctl bootout"
  is_not "no bootstrap" called "launchctl bootstrap"
}

no_backup() {
  is_not "no binary backup" test -e "$BIN_BACKUP"
  is_not "no plist backup" test -e "$PLIST_BACKUP"
}

# Every file under HOME, the checkout and the daemon state, with contents.
snapshot() {
  (cd "$WORK" && find "$N/home" "$N/state" checkout -type f ! -name calls ! -name leaked-env -exec cksum {} + | sort)
}

# ---- success paths ----------------------------------------------------------

fresh "committed modes"
modes=$("$REAL_GIT" -C "$REPO" ls-files -s .vector/deploy/deploy .vector/deploy/health | cut -c1-6 | tr '\n' ' ')
is "deploy and health are 100755" [ "$modes" = "100755 100755 " ]

fresh "healthy redeploy"
guard
(cd "$CHECKOUT" && PATH="$WORK/bin:$PATH" VECTOR_DEPLOY_SHA="$NEWER" \
  TEPHRA_LAUNCHD_LABEL=x.test TEPHRA_DATA=/elsewhere CARGO_TARGET_DIR=/elsewhere CARGO_BUILD_TARGET=x \
  DEPLOY_HOOK_STABLE=1 ./.vector/deploy/deploy) >"$WORK/out" 2>&1
CODE=$?
cat "$WORK/out" >>"$WORK/all-out"
is "exits 0 when started directly" exited 0
is "cargo arguments" grep -qx "cargo build --release --locked" "$STATE/calls"
is_not "overrides are unset for every child" test -s "$STATE/leaked-env"
is "install once" count "tephractl daemon install" 1
is "binary backup is the old binary" same "$BIN_BACKUP" "$STATE/bin.before"
is "plist backup is the old plist" same "$PLIST_BACKUP" "$STATE/plist.before"
is "new binary installed" holds "$BIN" "tephrad v2"
is "checkout stays clean" clean_checkout
hook health
is "health after deploy" exited 0
is "checkout still clean" clean_checkout
deploy
is "same source deploys again" exited 0
is "and installs again" count "tephractl daemon install" 2

fresh "older commit"
"$REAL_GIT" -C "$CHECKOUT" checkout -q "$OLDER"
hook deploy VECTOR_DEPLOY_SHA="$OLDER" VECTOR_DEPLOY_PREV_SHA="$NEWER"
is "exits 0" exited 0
is "checkout clean" clean_checkout
"$REAL_GIT" -C "$CHECKOUT" checkout -q "$NEWER"

fresh "first install" none
deploy
is "exits 0" exited 0
is "installed" holds "$BIN" "tephrad v2"
no_backup

for partial in binary plist; do
  fresh "only a $partial" "$partial"
  deploy
  is "exits 0" exited 0
  no_backup

  fresh "only a $partial, install fails" "$partial"
  deploy STUB_INSTALL=nochange
  is "exits non-zero" failed
  is "says nothing was restored" said "nothing restored"
  is_not "no bootstrap" called "launchctl bootstrap"
  if [ "$partial" = binary ]; then
    is "binary left" same "$BIN" "$STATE/bin.before"
  else
    is "plist left" same "$PLIST" "$STATE/plist.before"
  fi
  no_backup
done

fresh "unhealthy before"
echo "tephrad BROKEN" >"$STATE/running"
echo "older binary" >"$BIN_BACKUP"
echo "older plist" >"$PLIST_BACKUP"
deploy
is "exits 0" exited 0
is "older binary backup kept" holds "$BIN_BACKUP" "older binary"
is "older plist backup kept" holds "$PLIST_BACKUP" "older plist"

fresh "remote source ignored"
printf 'gh permission_denied github\nnotes active\n' >"$STATE/sources"
deploy
is "deploy passes" exited 0
is "took a backup" test -e "$BIN_BACKUP"
hook health
is "health passes" exited 0

fresh "inactive and indexing sources"
printf 'notes active indexing\nold offline\nslow stale\n' >"$STATE/sources"
deploy STUB_SOURCES_AFTER="$(printf 'notes active indexing\nold permission_denied\nslow offline')"
is "a source that was not active before is ignored" exited 0
is "took a backup" test -e "$BIN_BACKUP"

fresh "no sources"
: >"$STATE/sources"
deploy
is "exits 0" exited 0

# ---- failure paths ----------------------------------------------------------

# Without the identity `daemon install` would start creating one, so it must
# never be reached: not on a Mac with nothing installed, nor on one with.
for what in none installed; do
  fresh "no signing identity, $what" "$what"
  deploy STUB_IDENTITY=missing
  is "exits non-zero" failed
  is "says why" said "no \"Tephra Local\" signing identity"
  is "looked it up" called "security find-certificate"
  is_not "no build" called "cargo"
  is_not "install never called" called "tephractl daemon install"
  no_backup
  if [ "$what" = installed ]; then
    untouched
  else
    is_not "nothing installed" test -e "$BIN"
  fi
done

fresh "build failure"
echo "older binary" >"$BIN_BACKUP"
deploy STUB_BUILD=fail
is "exits non-zero" failed
untouched
is_not "install never called" called "tephractl daemon install"
is "older backup untouched" holds "$BIN_BACKUP" "older binary"

fresh "over the build budget"
deploy DEPLOY_HOOK_BUILD_BUDGET=1 STUB_BUILD_SLEEP=3
is "exits non-zero" failed
is "says why" said "not installing"
untouched
is_not "install never called" called "tephractl daemon install"

# A PATH with the tools the hook uses and no cargo, launchctl stubbed.
mkdir -p "$WORK/nocargo"
for tool in awk bash cat cmp cp dirname env grep id mkdir mv sed sleep; do
  ln -s "$(command -v "$tool")" "$WORK/nocargo/$tool"
done
cp "$WORK/bin/launchctl" "$WORK/bin/security" "$WORK/nocargo/"

fresh "missing cargo"
hook deploy VECTOR_DEPLOY_SHA="$NEWER" PATH="$WORK/nocargo"
is "exits non-zero" failed
is "says why" said "cargo is neither"
is_not "nothing was called" test -s "$STATE/calls"

fresh "cargo from ~/.cargo/bin"
mkdir -p "$HOME/.cargo/bin"
cp "$WORK/bin/cargo" "$HOME/.cargo/bin/cargo"
hook deploy VECTOR_DEPLOY_SHA="$NEWER" PATH="$WORK/nocargo"
is "exits 0" exited 0
is "cargo ran" called "cargo build"

for sha in unset empty; do
  fresh "$sha VECTOR_DEPLOY_SHA"
  before=$(snapshot)
  if [ "$sha" = unset ]; then
    hook deploy
  else
    hook deploy VECTOR_DEPLOY_SHA=
  fi
  is "exits non-zero" failed
  is_not "no stub was called" test -s "$STATE/calls"
  is "nothing written" [ "$before" = "$(snapshot)" ]
done

fresh "install fails with the agent unloaded"
deploy STUB_INSTALL=unloaded
restored

fresh "bootstrap is retried"
deploy STUB_INSTALL=unloaded STUB_BOOTSTRAP=once
restored
is "two bootstraps" count "launchctl bootstrap" 2

fresh "install fails and changes nothing"
deploy STUB_INSTALL=nochange
is "exits non-zero" failed
is "says nothing to restore" said "nothing to restore"
untouched

fresh "install hangs"
deploy STUB_INSTALL=hang
is "exits non-zero" failed
is "says to unlock the keychain" said "unlock the keychain"
is "says to queue a deploy" said "deploy.py request"
is "no child survives" all_dead
untouched
is "old daemon still running" same "$STATE/running" "$STATE/bin.before"

fresh "a status call hangs"
deploy STUB_NEW=HANG
restored
is "no child survives" all_dead

fresh "the pid keeps changing"
deploy STUB_NEW=CRASHLOOP
is "says so" said "the pid changed"
restored

fresh "an active source is lost"
deploy STUB_NEW=LOSE
is "names it" said "notes is no longer active"
restored

fresh "documents not readable"
deploy STUB_NEW=BROKEN
is "install itself succeeded" said "the new daemon fails the check"
restored

fresh "documents readability unknown"
deploy STUB_NEW=NULLDOCS
restored

fresh "restore fails at bootstrap"
deploy STUB_INSTALL=unloaded STUB_BOOTSTRAP=fail
is "exits non-zero" failed
is "last line" last_line "restore failed"
is "backup stays" same "$BIN_BACKUP" "$STATE/bin.before"

fresh "restore fails the check"
deploy STUB_SOURCES_AFTER="notes offline"
is "exits non-zero" failed
is "bootstrapped" called "launchctl bootstrap"
is "re-checked" said "the restored daemon fails the check"
is "last line" last_line "restore failed"

fresh "stale backup is never restored"
echo "tephrad BROKEN" >"$STATE/running"
echo "older binary" >"$BIN_BACKUP"
echo "older plist" >"$PLIST_BACKUP"
deploy STUB_INSTALL=unloaded
is "exits non-zero" failed
is "says nothing was restored" said "no backup was saved by this run; nothing restored"
is "prints the older binary backup" said "$BIN_BACKUP"
is "prints the older plist backup" said "$PLIST_BACKUP"
is "new binary left in place" holds "$BIN" "tephrad v2"
is "older backup unchanged" holds "$BIN_BACKUP" "older binary"
is_not "no bootstrap" called "launchctl bootstrap"

fresh "a denied source before the deploy"
echo "notes permission_denied" >"$STATE/sources"
deploy
is "exits non-zero" failed
is "says why" said "permission_denied"
no_backup

# ---- health -----------------------------------------------------------------

fresh "health"
mkdir -p "$CHECKOUT/target/release"
cp "$WORK/stubs/tephractl" "$CHECKOUT/target/release/tephractl"

# health_is <pass|fail> <name>: runs health without VECTOR_DEPLOY_SHA and
# checks that no file changed.
health_is() {
  local before
  CASE="health, $2"
  before=$(snapshot)
  hook health
  if [ "$1" = pass ]; then is "exits 0" exited 0; else is "exits non-zero" failed; fi
  is "changes no file" [ "$before" = "$(snapshot)" ]
}
health_is pass "healthy"
is_not "calls no cargo or bootstrap" grep -Eq '^(cargo|launchctl|tephractl daemon install)' "$STATE/calls"
echo "notes permission_denied" >"$STATE/sources"
health_is fail "denied source"
echo "notes offline" >"$STATE/sources"
health_is pass "offline source"
rm "$STATE/running"
health_is fail "not running"
rm "$CHECKOUT/target/release/tephractl"
health_is fail "no CLI"
is "says it is missing" said "is missing"

# ---- fences -----------------------------------------------------------------

CASE="fences"
is_not "the token is never printed" grep -qF "$MARKER" "$WORK/all-out"
is_not "never uninstalls" grep -rq "daemon uninstall" "$WORK"/[0-9]*/state
is_not "never runs git" grep -rq "^git " "$WORK"/[0-9]*/state

echo
echo "$PASS passed, $FAIL failed"
[ "$FAIL" = 0 ]
