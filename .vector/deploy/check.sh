# shellcheck shell=bash
# Shared by .vector/deploy/deploy and .vector/deploy/health: the watchdog
# and the one read-only check of the running tephrad. Sourced, not run.
# The caller's cwd is the deployed checkout. Works with macOS /bin/bash 3.2
# and on Linux; no `timeout` or `setsid`.
#
# The check holds when `daemon status --json` shows installed, running,
# signed by "Tephra Local" and ~/Documents readable, the local sources are
# right (see hook_check), and after 15 s the pid is the same and all of
# that holds again.

# A caller's TEPHRA_* overrides (label, paths) would point the CLI at
# something other than the real daemon, and the cargo variables would move
# the build away from target/release.
for hook_var in ${!TEPHRA_@}; do
  unset "$hook_var"
done
unset hook_var CARGO_TARGET_DIR CARGO_BUILD_TARGET

# Seconds. The DEPLOY_HOOK_* variables exist so the tests can shorten them.
CHECK_DEADLINE=${DEPLOY_HOOK_CHECK_DEADLINE:-60}
CHECK_POLL=${DEPLOY_HOOK_POLL:-2}
CHECK_STABLE=${DEPLOY_HOOK_STABLE:-15}
CALL_LIMIT=${DEPLOY_HOOK_CALL_LIMIT:-10}

CLI="$PWD/target/release/tephractl"
TAB=$(printf '\t')
CHILD_GROUP=

# run_limited <seconds> <command...>: runs the command in its own process
# group and kills the whole group if it is still running after <seconds>.
# Returns the command's exit code, or 124 (and sets TIMED_OUT=1) on a kill.
run_limited() {
  local limit=$1 deadline pid grace
  shift
  TIMED_OUT=0
  deadline=$((SECONDS + limit))
  # Job control gives the background job its own process group.
  set -m
  "$@" </dev/null &
  pid=$!
  set +m
  CHILD_GROUP=$pid
  while kill -0 "$pid" 2>/dev/null; do
    if [ "$SECONDS" -gt "$deadline" ]; then
      TIMED_OUT=1
      kill -TERM -- "-$pid" 2>/dev/null
      grace=0
      while [ "$grace" -lt 20 ] && kill -0 -- "-$pid" 2>/dev/null; do
        sleep 0.1
        grace=$((grace + 1))
      done
      kill_child_group
      wait "$pid" 2>/dev/null
      return 124
    fi
    sleep 0.1
  done
  CHILD_GROUP=
  wait "$pid" 2>/dev/null
}

kill_child_group() {
  [ -n "$CHILD_GROUP" ] && kill -KILL -- "-$CHILD_GROUP" 2>/dev/null
  CHILD_GROUP=
}

# The job's own group does not get a signal sent to the hook's group.
trap 'kill_child_group; exit 1' INT TERM HUP

# Prints "<status><TAB><name>" for each local source (a row with no `kind`)
# of the pretty-printed `source list --json` on stdin. Fails on anything
# that is not a complete list.
local_sources() {
  awk '
    NR == 1 { if ($0 == "[]") empty = 1; else if ($0 != "[") bad = 1; last = $0; next }
    { last = $0 }
    $0 == "  {" { name = ""; status = ""; remote = 0; next }
    $0 == "  }" || $0 == "  }," {
      if (name == "" || status == "") bad = 1
      else if (!remote) print status "\t" name
      next
    }
    /^    "name": "/ { name = $0; sub(/^    "name": "/, "", name); sub(/",?$/, "", name) }
    /^    "status": "/ { status = $0; sub(/^    "status": "/, "", status); sub(/",?$/, "", status) }
    /^    "kind": / { remote = 1 }
    END { if (NR == 0 || bad || (!empty && last != "]")) exit 1 }
  '
}

# One CLI call's limit: CALL_LIMIT, cut to what is left before $1.
call_limit() {
  local left=$(($1 - SECONDS))
  [ "$left" -gt "$CALL_LIMIT" ] && left=$CALL_LIMIT
  [ "$left" -lt 1 ] && left=1
  echo "$left"
}

status_has() {
  printf '%s\n' "$1" | grep -Eq "^  \"$2\": $3,?\$"
}

# check_once <deadline>: one look. Sets CHECK_PID and LOCAL_ACTIVE (names of
# the active local sources) on success, CHECK_WHY on failure.
check_once() {
  local status list rows field name
  status=$(run_limited "$(call_limit "$1")" "$CLI" daemon status --json 2>/dev/null) || {
    CHECK_WHY="daemon status failed or did not answer"
    return 1
  }
  for field in 'installed true' 'running true' 'signed_by "Tephra Local"' 'documents_readable true'; do
    name=${field%% *}
    if ! status_has "$status" "$name" "${field#* }"; then
      CHECK_WHY="daemon status: $name is not ${field#* }"
      return 1
    fi
  done
  CHECK_PID=$(printf '%s\n' "$status" | sed -n 's/^  "pid": \([0-9][0-9]*\),\{0,1\}$/\1/p')
  if [ -z "$CHECK_PID" ]; then
    CHECK_WHY="daemon status: no pid"
    return 1
  fi
  list=$(run_limited "$(call_limit "$1")" "$CLI" source list --json 2>/dev/null) || {
    CHECK_WHY="source list failed or did not answer"
    return 1
  }
  rows=$(printf '%s\n' "$list" | local_sources) || {
    CHECK_WHY="source list: unreadable answer"
    return 1
  }
  if [ "$SOURCE_RULE" = required ]; then
    while IFS= read -r name; do
      [ -z "$name" ] && continue
      if ! printf '%s\n' "$rows" | grep -qxF "active$TAB$name"; then
        CHECK_WHY="local source $name is no longer active"
        return 1
      fi
    done <<EOF
$REQUIRED_SOURCES
EOF
  elif printf '%s\n' "$rows" | grep -q "^permission_denied$TAB"; then
    CHECK_WHY="a local source is permission_denied"
    return 1
  fi
  LOCAL_ACTIVE=$(printf '%s\n' "$rows" | sed -n "s/^active$TAB//p")
}

# hook_check <rule> [names]: the whole check, polled until CHECK_DEADLINE.
# Rule `required`: every local source in [names] (one per line) is still
# active. Rule `none_denied` (there is no healthy state to compare with):
# no local source is permission_denied.
hook_check() {
  local deadline first
  SOURCE_RULE=$1
  REQUIRED_SOURCES=${2:-}
  CHECK_WHY="not checked"
  deadline=$((SECONDS + CHECK_DEADLINE))
  while :; do
    if check_once "$deadline"; then
      first=$CHECK_PID
      if [ $((SECONDS + CHECK_STABLE)) -gt "$deadline" ]; then
        # An earlier pass's reason says more than the clock running out.
        [ "$CHECK_WHY" = "not checked" ] && CHECK_WHY="no time left to see the pid stay the same"
        return 1
      fi
      sleep "$CHECK_STABLE"
      if check_once "$deadline"; then
        [ "$CHECK_PID" = "$first" ] && return 0
        CHECK_WHY="the pid changed from $first to $CHECK_PID"
      fi
    fi
    [ "$SECONDS" -ge "$deadline" ] && return 1
    sleep "$CHECK_POLL"
  done
}
