#!/usr/bin/env bash
# Background observer segment for the Claude Code statusline.
#
# The proxy's observer reviews the session in the background and appends notes
# to the agent; this segment mirrors the newest one to the person, reading
# GET /debug/observer-notes. Prints NOTHING when the observer is off, has no
# notes, or the proxy is unreachable, so it costs no statusline space by
# default.
#
# Shows: 👁 high: unverified-tests
#    or: 👁 2 notes
set -u

NOTES_URL="${HEADROOM_OBSERVER_NOTES_URL:-http://127.0.0.1:8787/debug/observer-notes}"

segment_only=0
if [ "${1:-}" = "--segment" ]; then
    segment_only=1
fi

command -v jq >/dev/null 2>&1 || exit 0
snapshot=$(curl -s --max-time 1 "$NOTES_URL" 2>/dev/null) || exit 0
[ -n "$snapshot" ] || exit 0

enabled=$(printf '%s' "$snapshot" | jq -r '.enabled // false' 2>/dev/null)
[ "$enabled" = "true" ] || exit 0

count=$(printf '%s' "$snapshot" | jq -r '[.sessions[].notes[]] | length' 2>/dev/null)
[ "$count" -gt 0 ] 2>/dev/null || exit 0

if [ "$count" -eq 1 ]; then
    first=$(printf '%s' "$snapshot" | jq -r '[.sessions[].notes[]][0] | "\(.severity): \(.topic)"' 2>/dev/null)
    segment="👁 $first"
else
    segment="👁 $count notes"
fi

if [ "$segment_only" -eq 1 ]; then
    printf '%s\n' "$segment"
else
    input=$(cat 2>/dev/null || true)
    model=$(printf '%s' "$input" | jq -r '.model.display_name // empty' 2>/dev/null)
    [ -n "$model" ] && printf '%s | ' "$model"
    printf '%s\n' "$segment"
fi
