#!/usr/bin/env bash
# Soak a second headroom-proxy on :8797 against a fake upstream on :8811 and
# log its RSS while it drives waves of real-shaped sessions and then idles.
#
# usage: [WAVES=n] soak.sh LABEL BINARY IDLE_SECS SESSIONS TURNS [extra proxy flags...]
#
# SOAK_ROOT (default /tmp/hr-soak) holds the runs; SNAPSHOTS (default
# $SOAK_ROOT/snapshots) is a directory of replay-store JSON files whose
# `originals` arrays become the sessions; copy them from --replay-store-dir.
# The proxy runs under a throwaway HOME in $SOAK_ROOT/run-LABEL, with the flags
# of ~/.headroom-flags.sh minus routes, auth and listen addresses, so it never
# touches the live proxy's stores. Never point it at port 8787.
set -u
here=$(cd "$(dirname "$0")" && pwd)
label=$1 bin=$2 idle=$3 sess=$4 turns=$5; shift 5
root=${SOAK_ROOT:-/tmp/hr-soak}; snaps=${SNAPSHOTS:-$root/snapshots}
run=$root/run-$label; rm -rf "$run"; mkdir -p "$run/home"
if [ ! -s "$root/flags.soak" ]; then
  # shellcheck disable=SC2016  # expanded by the inner bash, not this one
  env -i HOME=/SOAK_HOME PATH=/usr/bin:/bin bash -c \
    'source "$0" >/dev/null 2>&1; printf "%s\n" "${HEADROOM_FLAGS[@]}"' "$HOME/.headroom-flags.sh" \
    | python3 -I "$here/merge_flags.py" --drop /dev/stdin > "$root/flags.soak"
fi
python3 -I "$here/fake_upstream.py" 8811 & up=$!
# Paths in the flags file point under /SOAK_HOME; each run gets its own.
mapfile -t flags < <(sed "s#/SOAK_HOME#$run/home#g" "$root/flags.soak" \
  | python3 -I "$here/merge_flags.py" /dev/stdin \
    --ctx-capture=true --ctx-offload=true --ctx-inject=true "$@")
env -i HOME="$run/home" PATH=/usr/bin:/bin HEADROOM_NO_ML=0 HEADROOM_MODEL_ROUTER_ENABLED=0 \
  HEADROOM_MEMORY_MODE=tool HEADROOM_MEMORY_INJECT_TOOLS=1 \
  "$bin" --listen 127.0.0.1:8797 --upstream http://127.0.0.1:8811 \
  "${flags[@]}" > "$run/proxy.log" 2>&1 & px=$!
for _ in $(seq 60); do curl -sf localhost:8797/healthz >/dev/null && break; sleep 1; done
curl -sf localhost:8797/healthz >/dev/null || {
  echo "proxy did not start"; tail -3 "$run/proxy.log"; kill "$px" "$up" 2>/dev/null; exit 1; }
rss() { awk '/VmRSS|VmHWM/{printf "%s=%dMB ",$1,$2/1024}' "/proc/$px/status"; }
t0=$(date +%s)
echo "start $(rss)" | tee "$run/rss.txt"
for wave in $(seq "${WAVES:-1}"); do
  python3 -I "$here/drive.py" 8797 "$snaps" "$sess" "$turns" 10 "$label-w$wave" \
    | sed "s/^/wave$wave /" | tee -a "$run/rss.txt"
  echo "t=$(( $(date +%s)-t0 ))s wave$wave after-drive $(rss)" | tee -a "$run/rss.txt"
  curl -s localhost:8797/debug/memory > "$run/debug-memory-w$wave-after-drive.json"
  end=$(( $(date +%s) + idle ))
  while [ "$(date +%s)" -lt "$end" ]; do
    sleep 30; echo "t=$(( $(date +%s)-t0 ))s wave$wave idle $(rss)" | tee -a "$run/rss.txt"
  done
  curl -s localhost:8797/debug/memory > "$run/debug-memory-w$wave-end.json"
done
kill "$px" "$up"; wait 2>/dev/null
