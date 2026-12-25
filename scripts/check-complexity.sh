#!/usr/bin/env bash
# The clippy gate: no warnings anywhere in the workspace, and no function over
# clippy's cognitive complexity threshold (clippy.toml, 25) unless the baseline
# names it.
#
# One pass does both. Cargo caches clippy per flag set, so a separate
# `-- -D warnings` run re-checks every crate this one just checked. This script
# fails on any warning itself, which is what -D warnings would do.
#
# Why: the 2026-09 cleanup brought every production function under 25; by
# 2026-09-24 eleven had crept back over. The lint is allow-by-default, so
# nothing flagged them.
#
# Test tables that are long but flat carry #[allow(clippy::cognitive_complexity)]
# at the function. The baseline holds functions still waiting on a refactor,
# one `path::fn_name` per line; names, not line numbers, so edits elsewhere in
# the file do not break it. Remove an entry once its function is under 25.
#
# Usage: bash scripts/check-complexity.sh

set -euo pipefail

if ! command -v python3 >/dev/null 2>&1; then
    echo "── complexity: python3 not installed; plain clippy only"
    cd "$(dirname "$0")/.."
    exec cargo clippy --workspace --all-targets -- -D warnings
fi

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BASELINE="$ROOT/scripts/complexity-baseline.txt"

MESSAGES="$(mktemp)"
trap 'rm -f "$MESSAGES"' EXIT

cd "$ROOT"
status=0
cargo clippy --workspace --all-targets --message-format=json -- -W clippy::cognitive_complexity \
    >"$MESSAGES" || status=$?

python3 - "$ROOT" "$BASELINE" "$MESSAGES" "$status" <<'EOF'
import json, re, sys, pathlib
root, baseline = pathlib.Path(sys.argv[1]), pathlib.Path(sys.argv[2])
allowed = {l.strip() for l in baseline.read_text().splitlines()
           if l.strip() and not l.startswith('#')}
over = {}
lints = []
for line in open(sys.argv[3]):
    try:
        msg = json.loads(line).get('message') or {}
    except ValueError:
        continue
    if (msg.get('code') or {}).get('code') != 'clippy::cognitive_complexity':
        # Skip rustc's "N warnings emitted" summary. The lib and its test build
        # report the same finding twice, so drop repeats.
        text = msg.get('rendered') or ''
        summary = re.search(r'\d+ warnings? emitted', msg.get('message', ''))
        if msg.get('level') in ('error', 'warning') and not summary and text not in lints:
            lints.append(text)
        continue
    span = next(s for s in msg['spans'] if s['is_primary'])
    src = (root / span['file_name']).read_text().splitlines()[span['line_start'] - 1]
    m = re.search(r'\bfn\s+(\w+)', src)
    key = f"{span['file_name']}::{m.group(1) if m else span['line_start']}"
    score = re.search(r'\((\d+/\d+)\)', msg['message'])
    over[key] = f"{span['file_name']}:{span['line_start']} ({score.group(1) if score else '?'})"
print(''.join(lints), file=sys.stderr, end='')
if sys.argv[4] != '0':
    print(f'FAIL: cargo clippy exited {sys.argv[4]}', file=sys.stderr)
    sys.exit(1)
if lints:
    print(f'FAIL: {len(lints)} clippy warning(s); warnings are denied', file=sys.stderr)
    sys.exit(1)
new = sorted(k for k in over if k not in allowed)
for k in sorted(allowed - over.keys()):
    print(f'note: {k} is under the threshold now; drop it from {baseline.name}')
if new:
    print('FAIL: functions over the cognitive complexity threshold:', file=sys.stderr)
    for k in new:
        print(f'  {over[k]}  {k.rsplit("::", 1)[1]}', file=sys.stderr)
    print('Split them, or for a flat test table add #[allow(clippy::cognitive_complexity)].',
          file=sys.stderr)
    sys.exit(1)
print(f'ok: no clippy warnings; {len(over)} over threshold, all in {baseline.name}')
EOF
