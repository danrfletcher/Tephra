#!/usr/bin/env bash
# PR-17 container verification: the "Remote sources" reference in
# docs/ARCHITECTURE.md is what a real Linux tephrad answers (G19, F1, F8).
#
# There is no UI to photograph (F8), so every step is a terminal transcript
# under verify/remote-pr-17/ (override with OUT_DIR) that ends in `exit: <code>`.
#
# What it does, inside the Linux `desktop-<slug>` container (slug: SLUG,
# default atlas-27) and nowhere else:
#
#   - builds tephrad, tephractl and the fake servers for Linux in the official
#     `rust` image, WITH the test credential store (the one build feature the
#     daemon needs for `test_credential_file`);
#   - `scripts/linux-tephrad.sh start <slug> --no-source`, then starts the fake
#     GitHub and the fake Drive (`remote_reference_fake`, loopback only, on ports
#     the system picks), writes the test-only `github_api_url`, `drive_api_url`
#     and `test_credential_file` keys into that run's config.toml, restarts
#     that run's tephrad, and signs in with the test file store;
#   - compares what it sees with the samples of the reference. A sample is the
#     block of that name under "## Remote sources"; the comparison is exact
#     except for the clock and the commit id (checked for type only) and the
#     fields it is told to compare by shape (a row of `source list` carries the
#     sizes of this run).
#
#   01-auth-status.txt     `tephractl auth status`: signed in to both, no token
#   02-source-add-list.txt `source add github|drive`, `source list --json`, the
#                          `remote` state with 0 bytes cached, and `find`: no
#                          file under the source's cache folder (F1)
#   03-fetch-and-rpc.txt   `fetch` then `ls`: `cached`, the printed path inside
#                          the cache root; raw `curl` of each documented call
#                          against the reference
#   04-offline-active.txt  the fake cut off: `offline`; back: `active`
#   05-linux-tests.txt     `scripts/linux-tephrad.sh test <slug> --all`
#
# The poll interval is 60 s of real time, so a whole run takes about fifteen
# minutes, most of it two builds. The script exits non-zero if any transcript
# disagrees with the documented sample. Everything it starts runs in the
# container; their PIDs are recorded and only those PIDs are stopped on exit.
set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
OUT_DIR="${OUT_DIR:-$ROOT/verify/remote-pr-17}"
SLUG="${SLUG:-atlas-27}"
CONTAINER="desktop-$SLUG"
RUN="/tmp/tephra-linux/$SLUG"
# This script's own data dir, made new on every run and removed at the end:
# the run of `linux-tephrad.sh start` keeps its own and is not read or changed.
XDGDATA="$RUN/pr17-xdg-data"
DATA="$XDGDATA/tephra"
# Cores for the two cargo builds (the Mac is shared).
BUILD_JOBS="${BUILD_JOBS:-4}"
# A poll takes one interval (60 s) plus the time a poll takes.
POLL_WAIT="${POLL_WAIT:-200}"
IMAGE="${TEPHRA_RUST_IMAGE:-rust:1-bookworm}"
CARGO_VOLUME="${TEPHRA_CARGO_VOLUME:-tephra-linux-cargo}"
TARGET_VOLUME="${TEPHRA_TARGET_VOLUME:-tephra-linux-target}"

# Made-up sign-ins: both fakes accept any token. Neither may appear anywhere.
GH_TOKEN_TEXT="ghp_remotepr17fakegithubtoken0000000000"
GOOGLE_TOKEN_TEXT="ya29.remotepr17fakegoogletoken0000000000"

WORK="$(mktemp -d "${TMPDIR:-/tmp}/remote-pr17-verify.XXXXXX")"
FAKE_PID=""
HOLDER_PID=""
FAILED=0

cx() { docker exec "$CONTAINER" "$@"; }
# Runs a shell snippet in the container with the run's own HOME and XDG dirs.
cxrun() {
  docker exec -e "HOME=$RUN/home" -e "XDG_DATA_HOME=$XDGDATA" -e "XDG_CONFIG_HOME=$RUN/xdg-config" "$CONTAINER" sh -c "$1"
}

cleanup() {
  # Only what this script started, by recorded PID.
  for pid in "$FAKE_PID" "$HOLDER_PID"; do
    if [ -n "$pid" ]; then
      cx kill "$pid" >/dev/null 2>&1 || true
    fi
  done
  "$ROOT/scripts/linux-tephrad.sh" stop "$SLUG" >/dev/null 2>&1 || true
  cx rm -rf "$XDGDATA" "$RUN/fake.in" "$RUN/fake.pid" "$RUN/holder.pid" "$RUN/fake.url" >/dev/null 2>&1 || true
  rm -rf "$WORK"
}
trap cleanup EXIT

fail() {
  echo "remote-pr-17.sh: FAIL: $*" >&2
  FAILED=1
  finish
}

finish() {
  # Every transcript that exists ends in an exit line, also after a failure.
  for f in "$OUT_DIR"/0[1-5]-*.txt; do
    [ -e "$f" ] || continue
    tail -n 1 "$f" | grep -q '^exit: ' || printf 'exit: 1\n' >>"$f"
  done
  exit "$FAILED"
}

mkdir -p "$OUT_DIR"
rm -f "$OUT_DIR"/*.txt

# transcript <file> <shown command> <command words...>: the command line as
# shown and its output, appended to <file>. Never fails by itself; the checks
# after it do.
LAST_CODE=0
transcript() {
  local file="$1" shown="$2"
  shift 2
  local out code=0
  out="$("$@" 2>&1)" || code=$?
  LAST_CODE=$code
  {
    printf '$ %s\n' "$shown"
    printf '%s\n' "$out"
    [ "$code" = 0 ] || printf '(exit %s)\n' "$code"
  } >>"$OUT_DIR/$file"
  LAST_OUT="$out"
}
LAST_OUT=""
note() { printf '%s\n' "$2" >>"$OUT_DIR/$1"; }
done_with() { printf 'exit: %s\n' "${2:-0}" >>"$OUT_DIR/$1"; }

# ---- the comparison with the reference -----------------------------------------------

# compare <live json file> <sample name> <part> <mode> [pick key=value] [key,key...]
#   part: result (response.result), response (the whole response, or the error),
#         row, entry (what the sample shows of one row or entry)
#   mode: exact (every value equal, clock and commit id by type) | shape (same
#         keys and types, and the listed keys equal)
compare() {
  python3 - "$ROOT/docs/ARCHITECTURE.md" "$DATA" "$@" <<'PY'
import json, re, sys

doc_path, data_dir, live_path, sample, part, mode = sys.argv[1:7]
pick = sys.argv[7] if len(sys.argv) > 7 else ""
keys = [k for k in (sys.argv[8].split(",") if len(sys.argv) > 8 else []) if k]
VOLATILE = {"last_scanned_at", "commit", "mtime", "modified_at", "last_sync"}

doc = open(doc_path, encoding="utf-8").read()
start = doc.index("\n## Remote sources\n")
end = doc.find("\n## ", start + 5)
section = doc[start:end if end >= 0 else len(doc)]
blocks = [json.loads(b) for b in re.findall(r"```json\n(.*?)\n```", section, re.S)]
wanted = [b for b in blocks if b.get("sample") == sample]
if len(wanted) != 1:
    sys.exit(f"the reference has {len(wanted)} samples called {sample!r}")
sample_block = wanted[0]
if part == "result":
    want = sample_block["response"]["result"]
elif part == "response":
    want = sample_block["response"]
else:
    want = sample_block[part]

raw = open(live_path, encoding="utf-8").read().replace(data_dir, "/data/tephra")
live = json.loads(raw)
if part == "result" and isinstance(live, dict) and "jsonrpc" in live:
    live = live.get("result", live)
if part in ("response",) and isinstance(live, dict):
    live = {k: v for k, v in live.items() if k not in ("jsonrpc", "id")}
if pick:
    k, v = pick.split("=", 1)
    items = live.get("entries", []) if isinstance(live, dict) else live
    found = [x for x in items if str(x.get(k)) == v]
    if len(found) != 1:
        sys.exit(f"{len(found)} items with {k}={v} in the live answer")
    live = found[0]

errors = []

def kind(x):
    return type(x).__name__ if not isinstance(x, (int, float)) or isinstance(x, bool) else "number"

def walk(path, w, l, exact):
    if kind(w) != kind(l):
        errors.append(f"{path}: the reference has {kind(w)}, the run {kind(l)}")
        return
    if isinstance(w, dict):
        for k in sorted(set(w) | set(l)):
            if k not in w:
                errors.append(f"{path}.{k}: the run has a field the reference does not show")
            elif k not in l:
                errors.append(f"{path}.{k}: the reference shows a field the run does not have")
            else:
                walk(f"{path}.{k}", w[k], l[k], exact and k not in VOLATILE or k in keys)
    elif isinstance(w, list):
        if exact and len(w) != len(l):
            errors.append(f"{path}: the reference has {len(w)} items, the run {len(l)}")
        for i, (a, b) in enumerate(zip(w, l)):
            walk(f"{path}[{i}]", a, b, exact)
    elif exact and w != l:
        errors.append(f"{path}: the reference has {w!r}, the run {l!r}")

walk("", want, live, mode == "exact")
if errors:
    print(f"DISAGREES with the sample {sample!r}:")
    for e in errors:
        print("  " + e)
    sys.exit(1)
print(f"matches the sample {sample!r} ({mode})")
PY
}

# check <transcript> <live file> <compare args...>: runs the comparison, puts
# its verdict in the transcript, and fails the script on a disagreement.
check() {
  local file="$1" live="$2"
  shift 2
  local out code=0
  out="$(compare "$live" "$@" 2>&1)" || code=$?
  note "$file" "# $out"
  [ "$code" = 0 ] || fail "$file: $out"
}

# rpc <method> <params json> <out file>: a raw JSON-RPC call from inside the
# container with the run's bearer token (the token file is read there, and its
# text is not on this command line or in a transcript).
rpc() {
  local method="$1" params="$2" out="$3"
  printf '{"jsonrpc":"2.0","id":1,"method":"%s","params":%s}' "$method" "$params" |
    docker exec -i "$CONTAINER" sh -c "curl -s -H \"Authorization: Bearer \$(cat $DATA/token)\" -H 'Content-Type: application/json' --data-binary @- http://$ADDR/rpc" >"$out"
}

# raw <transcript> <method> <params json> <sample> <part> <mode> [pick] [keys]:
# a documented call by curl, shown, then compared.
raw() {
  local file="$1" method="$2" params="$3" sample="$4"
  shift 4
  local live="$WORK/raw.json"
  rpc "$method" "$params" "$live"
  {
    printf '$ curl -s -H "Authorization: Bearer <token file>" -d %s http://%s/rpc\n' "'{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"$method\",\"params\":$params}'" "$ADDR"
    python3 -c 'import json,sys; print(json.dumps(json.load(open(sys.argv[1])), indent=2, sort_keys=True))' "$live" 2>&1 | sed "s#$DATA#/data/tephra#g"
  } >>"$OUT_DIR/$file"
  check "$file" "$live" "$sample" "$@"
}

until_cond() {
  local seconds="$1" what="$2"
  shift 2
  for _ in $(seq 1 "$seconds"); do
    if "$@" >/dev/null 2>&1; then return 0; fi
    sleep 1
  done
  fail "timed out (${seconds}s) waiting for: $what"
}

# ---- build ------------------------------------------------------------------------------

echo "== build for Linux (with the test credential store)"
docker info >/dev/null 2>&1 || { echo "remote-pr-17.sh: Docker is not running" >&2; exit 1; }
state="$(docker inspect -f '{{.State.Running}}' "$CONTAINER" 2>/dev/null || true)"
[ "$state" = "true" ] || { echo "remote-pr-17.sh: the container $CONTAINER is not running" >&2; exit 1; }
BIN_OUT="$WORK/linux-bin"
mkdir -p "$BIN_OUT"
docker image inspect "$IMAGE" >/dev/null 2>&1 || docker pull -q "$IMAGE" >/dev/null || { echo "cannot pull $IMAGE" >&2; exit 1; }
FEATURES="tephrad/test-credential-store,tephractl/test-credential-store,tephra-remote/test-support"
docker run --rm \
  -v "$ROOT":/src:ro -v "$CARGO_VOLUME":/cargo-cache -v "$TARGET_VOLUME":/target -v "$BIN_OUT":/out \
  -e CARGO_HOME=/cargo-cache -e CARGO_TARGET_DIR=/target -w /src "$IMAGE" sh -c \
  "set -e; cargo build --release --locked -j $BUILD_JOBS -p tephrad -p tephractl -p tephra-remote --features $FEATURES --bins --example remote_reference_fake && cp /target/release/tephrad /target/release/tephractl /target/release/examples/remote_reference_fake /out/" ||
  { echo "remote-pr-17.sh: the Linux build failed" >&2; exit 1; }

echo "== start tephrad in $CONTAINER (no source)"
START_OUT="$(LINUX_TEPHRAD_OUT="$BIN_OUT" "$ROOT/scripts/linux-tephrad.sh" start "$SLUG" --no-source 2>&1)" ||
  { echo "$START_OUT" >&2; echo "remote-pr-17.sh: start failed" >&2; exit 1; }
echo "$START_OUT" | head -n 2

# ---- the fakes, inside the container, steered through a pipe ---------------------------

docker cp "$BIN_OUT/remote_reference_fake" "$CONTAINER:$RUN/bin/remote_reference_fake" >/dev/null || { echo "cannot copy the fake" >&2; exit 1; }
cx sh -c "chmod +x $RUN/bin/remote_reference_fake && rm -f $RUN/fake.in $RUN/fake.url $RUN/fake.out && mkfifo $RUN/fake.in"
docker exec -d "$CONTAINER" sh -c "echo \$\$ > $RUN/holder.pid; exec sleep 86400 > $RUN/fake.in"
docker exec -d "$CONTAINER" sh -c "echo \$\$ > $RUN/fake.pid; exec $RUN/bin/remote_reference_fake $RUN/fake.url < $RUN/fake.in > $RUN/fake.out 2> $RUN/fake.err"
for _ in $(seq 1 100); do
  cx test -s "$RUN/fake.url" 2>/dev/null && break
  sleep 0.2
done
cx test -s "$RUN/fake.url" || { cx cat "$RUN/fake.err" >&2; echo "remote-pr-17.sh: the fake never wrote its URLs" >&2; exit 1; }
FAKE_PID="$(cx cat "$RUN/fake.pid")"
HOLDER_PID="$(cx cat "$RUN/holder.pid")"
echo "fake pid $FAKE_PID, holder pid $HOLDER_PID (in $CONTAINER)"
GITHUB_URL="$(cx sh -c "sed -n 's/^github //p' $RUN/fake.url")"
DRIVE_URL="$(cx sh -c "sed -n 's/^drive //p' $RUN/fake.url")"
for u in "$GITHUB_URL" "$DRIVE_URL"; do
  case "$u" in
    http://127.0.0.1:*) ;;
    *) echo "remote-pr-17.sh: a fake is not on loopback: $u" >&2; exit 1 ;;
  esac
done

# fake <command>: one command, and its answer line.
fake() {
  local before after=0
  before="$(cx sh -c "wc -l < $RUN/fake.out")"
  cx sh -c "echo '$1' > $RUN/fake.in"
  for _ in $(seq 1 100); do
    after="$(cx sh -c "wc -l < $RUN/fake.out")"
    [ "$after" -gt "$before" ] && break
    sleep 0.1
  done
  [ "$after" -gt "$before" ] || fail "the fake did not answer: $1"
  case "$(cx sh -c "tail -n 1 $RUN/fake.out")" in ok*) ;; *) fail "the fake refused: $1" ;; esac
}

# ---- point tephrad at the fakes and restart it ----------------------------------------

CONFIG="$RUN/xdg-config/tephra/config.toml"
"$ROOT/scripts/linux-tephrad.sh" stop "$SLUG" >/dev/null || { echo "cannot stop tephrad" >&2; exit 1; }
cx sh -c "rm -rf $XDGDATA && mkdir -p $XDGDATA/tephra"
cx sh -c "printf 'listen_addr = \"127.0.0.1:0\"\ndata_dir = \"%s\"\nlog_level = \"info\"\ngithub_api_url = \"%s\"\ndrive_api_url = \"%s\"\ntest_credential_file = \"credentials.json\"\n' '$DATA' '$GITHUB_URL' '$DRIVE_URL' > $CONFIG"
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
[ -n "$ADDR" ] || { cx cat "$RUN/tephrad.log" >&2; echo "remote-pr-17.sh: tephrad did not come back" >&2; exit 1; }
case "$ADDR" in
  127.0.0.1:*) ;;
  *) echo "remote-pr-17.sh: tephrad is not on loopback: $ADDR" >&2; exit 1 ;;
esac
[ "$ADDR" != "127.0.0.1:4812" ] || { echo "remote-pr-17.sh: tephrad took the default port" >&2; exit 1; }
echo "tephrad listens on $ADDR in $CONTAINER"

ctl() { cxrun "$RUN/bin/tephractl --addr $ADDR $*"; }

# Sign in with the test file store: Google by writing the file (its sign-in
# opens a browser), GitHub by the command, a token on stdin.
cx sh -c "umask 077; printf '{\"google\":\"%s\"}\n' '$GOOGLE_TOKEN_TEXT' > $DATA/credentials.json"
printf '%s\n' "$GH_TOKEN_TEXT" | docker exec -i -e "HOME=$RUN/home" -e "XDG_DATA_HOME=$XDGDATA" -e "XDG_CONFIG_HOME=$RUN/xdg-config" "$CONTAINER" "$RUN/bin/tephractl" auth github - >"$WORK/auth.out" 2>&1 ||
  { cat "$WORK/auth.out" >&2; echo "remote-pr-17.sh: sign-in failed" >&2; exit 1; }

source_status() { ctl source list --json | python3 -c "import json,sys; print(next((s['status'] for s in json.load(sys.stdin) if s['name']==sys.argv[1]),''))" "$1"; }
is_status() { [ "$(source_status "$1")" = "$2" ]; }

# ---- 01: signed in to both, no token ------------------------------------------------------

: >"$OUT_DIR/01-auth-status.txt"
transcript 01-auth-status.txt "tephractl auth status" cxrun "$RUN/bin/tephractl auth status"
[ "$LAST_CODE" = 0 ] || fail "auth status exited $LAST_CODE"
printf '%s' "$LAST_OUT" | grep -qi 'github.*signed in' || fail "auth status does not say signed in to GitHub"
printf '%s' "$LAST_OUT" | grep -qi 'google.*signed in' || fail "auth status does not say signed in to Google"
printf '%s' "$LAST_OUT" | grep -qF "$GH_TOKEN_TEXT" && fail "auth status shows the GitHub token"
printf '%s' "$LAST_OUT" | grep -qF "$GOOGLE_TOKEN_TEXT" && fail "auth status shows the Google token"
transcript 01-auth-status.txt "tephractl auth status --json" cxrun "$RUN/bin/tephractl auth status --json"
done_with 01-auth-status.txt 0

# ---- 02: add both sources, list, F1 ---------------------------------------------------------

: >"$OUT_DIR/02-source-add-list.txt"
transcript 02-source-add-list.txt "tephractl source add github github-atlas danrfletcher/atlas --json" ctl source add github github-atlas danrfletcher/atlas --json
[ "$LAST_CODE" = 0 ] || fail "source add github exited $LAST_CODE"
printf '%s' "$LAST_OUT" >"$WORK/live.json"
check 02-source-add-list.txt "$WORK/live.json" "source.add_github" result exact
transcript 02-source-add-list.txt "tephractl source add drive gdrive Notes --json" ctl source add drive gdrive Notes --json
[ "$LAST_CODE" = 0 ] || fail "source add drive exited $LAST_CODE"
printf '%s' "$LAST_OUT" >"$WORK/live.json"
check 02-source-add-list.txt "$WORK/live.json" "source.add_drive" result exact
until_cond 90 "github-atlas active" is_status github-atlas active
until_cond 90 "gdrive active" is_status gdrive active
transcript 02-source-add-list.txt "tephractl source list --json" ctl source list --json
[ "$LAST_CODE" = 0 ] || fail "source list exited $LAST_CODE"
printf '%s' "$LAST_OUT" >"$WORK/live.json"
check 02-source-add-list.txt "$WORK/live.json" "source.list row: github, active" row shape "name=github-atlas" "name,kind,status,cache,cache_bytes,git_bytes,not_pushed,behind,index_done,index_total"
check 02-source-add-list.txt "$WORK/live.json" "source.list row: drive, active" row shape "name=gdrive" "name,kind,status,cache,cache_bytes,git_bytes,not_pushed,behind,index_done,index_total"
transcript 02-source-add-list.txt "tephractl ls github-atlas -r --json" ctl ls github-atlas -r --json
printf '%s' "$LAST_OUT" >"$WORK/live.json"
check 02-source-add-list.txt "$WORK/live.json" "unit.list entry: remote" entry exact "id=@github-atlas:README.md"
python3 - "$WORK/live.json" <<'PY' >>"$OUT_DIR/02-source-add-list.txt" || fail "an uncached entry has a path, or is not remote"
import json, sys
entries = json.load(open(sys.argv[1]))["entries"]
files = [e for e in entries if "state" in e]
bad = [e for e in files if e["state"] != "remote" or e["cache_bytes"] != 0 or any(k in e for k in ("path", "local_path", "file"))]
if bad or not files:
    print("# FAIL: not every file is remote with 0 bytes and no path:", bad)
    sys.exit(1)
print(f"# {len(files)} files, every one `remote`, 0 bytes cached, no path field")
PY
# F1: nothing under the source's cache folders after listing and indexing.
transcript 02-source-add-list.txt "find $DATA/remote -type f" cxrun "find $DATA/remote -type f"
[ -z "$LAST_OUT" ] || fail "F1: files exist under $DATA/remote after listing and indexing: $LAST_OUT"
note 02-source-add-list.txt "# no file under remote/ (F1)"
done_with 02-source-add-list.txt 0

# ---- 03: fetch, then the documented calls by curl ---------------------------------------------

: >"$OUT_DIR/03-fetch-and-rpc.txt"
transcript 03-fetch-and-rpc.txt "tephractl fetch @github-atlas:README.md" ctl fetch @github-atlas:README.md
[ "$LAST_CODE" = 0 ] || fail "fetch exited $LAST_CODE"
FETCHED="$LAST_OUT"
case "$FETCHED" in
  "$DATA/remote/github-atlas/clone/README.md") note 03-fetch-and-rpc.txt "# the printed path is inside the cache root" ;;
  *) fail "fetch printed $FETCHED, not a path inside $DATA/remote/github-atlas/clone/" ;;
esac
transcript 03-fetch-and-rpc.txt "cat $FETCHED" cx cat "$FETCHED"
transcript 03-fetch-and-rpc.txt "tephractl ls github-atlas -r --json" ctl ls github-atlas -r --json
printf '%s' "$LAST_OUT" >"$WORK/live.json"
check 03-fetch-and-rpc.txt "$WORK/live.json" "unit.list entry: cached" entry exact "id=@github-atlas:README.md"
transcript 03-fetch-and-rpc.txt "find $DATA/remote -type f" cxrun "find $DATA/remote -type f | sort"
[ "$LAST_OUT" = "$DATA/remote/github-atlas/clone/README.md" ] || fail "F1: the cache holds more than what was fetched: $LAST_OUT"

# The documented calls, in the order the reference's scenarios made them.
raw 03-fetch-and-rpc.txt unit.fetch '{"unit":"@github-atlas:README.md"}' "unit.fetch" result exact
raw 03-fetch-and-rpc.txt unit.list '{"folder":"docs","source":"github-atlas"}' "unit.list" result exact
raw 03-fetch-and-rpc.txt unit.fetch '{"unit":"@gdrive:Budget"}' "unit.fetch refused: not_fetchable, Google Sheet" response exact
raw 03-fetch-and-rpc.txt unit.fetch '{"unit":"@gdrive:Meeting.md"}' "unit.fetch refused: not_fetchable, Google Doc" response exact
raw 03-fetch-and-rpc.txt block.ensure_id '{"line":1,"unit":"@gdrive:Budget"}' "block.ensure_id refused: Google Sheet" response exact
raw 03-fetch-and-rpc.txt unit.pin '{"unit":"@github-atlas:docs/"}' "unit.pin" result exact
raw 03-fetch-and-rpc.txt unit.unpin '{"unit":"@github-atlas:docs/"}' "unit.unpin" result exact
raw 03-fetch-and-rpc.txt cache.status '{}' "cache.status" result shape "" "limit,limit_bytes,over_limit,idle_seconds"
raw 03-fetch-and-rpc.txt cache.set_limit '{"limit":"5 GB"}' "cache.set_limit" result shape "" "limit,limit_bytes,previous,over_limit"
# The refusal says what the limit stays, so it comes after the change, as in the reference.
raw 03-fetch-and-rpc.txt cache.set_limit '{"limit":"abc"}' "cache.set_limit refused: bad_limit" response exact
raw 03-fetch-and-rpc.txt source.add_github '{"name":"GitHub-Atlas","repo":"danrfletcher/atlas"}' "source.add_github refused: name_taken" response exact
raw 03-fetch-and-rpc.txt source.add_github '{"name":"notes/work","repo":"danrfletcher/atlas"}' "source.add_github refused: invalid_name" response exact
raw 03-fetch-and-rpc.txt source.add_github '{"name":"x","repo":"danrfletcher"}' "source.add_github refused: pick_one_repo" response shape "" "code,reason"
raw 03-fetch-and-rpc.txt source.set_cache '{"cache":false,"name":"gdrive"}' "source.set_cache" result shape "" "name,cache,was"
# Put it back (the reference shows the change to `false` only).
rpc source.set_cache '{"cache":true,"name":"gdrive"}' "$WORK/restore.json"
note 03-fetch-and-rpc.txt "# source.set_cache back to true (not a sample of the reference)"

# Tokens: nowhere in the transcripts so far, the daemon's log, or its data
# dir other than the credential file itself.
for t in "$GH_TOKEN_TEXT" "$GOOGLE_TOKEN_TEXT"; do
  grep -rqF "$t" "$OUT_DIR" && fail "a token is in a transcript"
  cx grep -qF "$t" "$RUN/tephrad.log" && fail "a token is in the daemon's log"
  cx grep -rqF "$t" "$DATA" --exclude=credentials.json && fail "a token is in the data dir outside credentials.json"
done
note 03-fetch-and-rpc.txt "# no token in the transcripts, the daemon's log or the data dir (the credential file apart)"
done_with 03-fetch-and-rpc.txt 0

# ---- 04: offline and back --------------------------------------------------------------------------

: >"$OUT_DIR/04-offline-active.txt"
transcript 04-offline-active.txt "tephractl source list" ctl source list
fake down
note 04-offline-active.txt "# the fake servers are cut off (both ports refuse connections)"
until_cond "$POLL_WAIT" "github-atlas offline" is_status github-atlas offline
transcript 04-offline-active.txt "tephractl source list" ctl source list
transcript 04-offline-active.txt "tephractl source list --json" ctl source list --json
printf '%s' "$LAST_OUT" >"$WORK/live.json"
check 04-offline-active.txt "$WORK/live.json" "source.list row: github, offline" row shape "name=github-atlas" "name,kind,status,status_reason"
fake up
note 04-offline-active.txt "# the fake servers are back, on the same ports"
until_cond "$POLL_WAIT" "github-atlas active again" is_status github-atlas active
transcript 04-offline-active.txt "tephractl source list" ctl source list
transcript 04-offline-active.txt "tephractl source list --json" ctl source list --json
printf '%s' "$LAST_OUT" >"$WORK/live.json"
check 04-offline-active.txt "$WORK/live.json" "source.list row: github, active" row shape "name=github-atlas" "name,kind,status"
done_with 04-offline-active.txt 0

# ---- 05: the rename race tests still pass ------------------------------------------------------------

: >"$OUT_DIR/05-linux-tests.txt"
code=0
(
  printf '$ scripts/linux-tephrad.sh test %s --all\n' "$SLUG"
  "$ROOT/scripts/linux-tephrad.sh" test "$SLUG" --all 2>&1 | tail -n 40
  exit "${PIPESTATUS[0]}"
) >>"$OUT_DIR/05-linux-tests.txt" 2>&1 || code=$?
done_with 05-linux-tests.txt "$code"
[ "$code" = 0 ] || fail "scripts/linux-tephrad.sh test --all exited $code"

echo "all five transcripts are in $OUT_DIR and agree with the reference"
echo "[human at Review] an Atlas-side reader follows the README Linux section from a clean container and the reference reads clearly for Atlas's author: not checked by this script"
finish
