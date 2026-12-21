#!/bin/bash
# statusline-usage-dump
input=$(cat)
echo "$input" | jq -c '{
  rate_limits: .rate_limits,
  context_window: .context_window,
  model: .model,
  ts: now
}' > /tmp/claude-usage-latest.json 2>/dev/null

fmt_reset() {
  local ts=$1
  [ -z "$ts" ] || [ "$ts" = "null" ] && return
  local now diff h m
  now=$(date +%s)
  diff=$((ts - now))
  [ "$diff" -le 0 ] && { printf "0m"; return; }
  h=$((diff / 3600))
  m=$(((diff % 3600) / 60))
  if [ "$h" -gt 0 ]; then printf "%dh%02dm" "$h" "$m"; else printf "%dm" "$m"; fi
}

fmt_tokens() {
  local n=$1
  [ -z "$n" ] || [ "$n" = "null" ] && { printf "?"; return; }
  if [ "$n" -ge 1000 ]; then
    awk -v n="$n" 'BEGIN{printf "%.1fk", n/1000}'
  else
    printf "%d" "$n"
  fi
}

five_pct=$(echo "$input" | jq -r '.rate_limits.five_hour.used_percentage // empty')
five_reset=$(echo "$input" | jq -r '.rate_limits.five_hour.resets_at // empty')
week_pct=$(echo "$input" | jq -r '.rate_limits.seven_day.used_percentage // empty')
week_reset=$(echo "$input" | jq -r '.rate_limits.seven_day.resets_at // empty')

# Claude Code fills `rate_limits` only for Anthropic subscription auth, so a
# session on a routed model (codex, spark) reports none and the 5h/7d segments
# would vanish mid-session. Keep the last values we did see and show them
# marked `~`.
# They stay meaningful until their own reset time, which is an absolute stamp,
# so a stale reading expires on its own rather than going quietly wrong.
cache="$HOME/.claude/rate-limits-cache.json"
stale=""
if [ -n "$five_pct" ] || [ -n "$week_pct" ]; then
  echo "$input" | jq -c '.rate_limits' >"$cache" 2>/dev/null
elif [ -f "$cache" ]; then
  stale="~"
  five_pct=$(jq -r '.five_hour.used_percentage // empty' "$cache" 2>/dev/null)
  five_reset=$(jq -r '.five_hour.resets_at // empty' "$cache" 2>/dev/null)
  week_pct=$(jq -r '.seven_day.used_percentage // empty' "$cache" 2>/dev/null)
  week_reset=$(jq -r '.seven_day.resets_at // empty' "$cache" 2>/dev/null)
  now_s=$(date +%s)
  [ -n "$five_reset" ] && [ "$five_reset" -le "$now_s" ] 2>/dev/null && five_pct=""
  [ -n "$week_reset" ] && [ "$week_reset" -le "$now_s" ] 2>/dev/null && week_pct=""
fi

ctx_in=$(echo "$input" | jq -r '.context_window.current_usage.input_tokens // 0')
ctx_cc=$(echo "$input" | jq -r '.context_window.current_usage.cache_creation_input_tokens // 0')
ctx_cr=$(echo "$input" | jq -r '.context_window.current_usage.cache_read_input_tokens // 0')
ctx_size=$(echo "$input" | jq -r '.context_window.context_window_size // 0')
case "$ctx_size" in '' | null | *[!0-9]*) ctx_size=0 ;; esac
ctx_used=$((ctx_in + ctx_cc + ctx_cr))
# Some payloads carry only the flat total; use it when the parts sum to zero.
if [ "$ctx_used" -eq 0 ]; then
  ctx_total=$(echo "$input" | jq -r '.context_window.total_input_tokens // 0')
  case "$ctx_total" in '' | null | *[!0-9]*) ctx_total=0 ;; esac
  [ "$ctx_total" -gt 0 ] 2>/dev/null && ctx_used=$ctx_total
fi
# Routed models report no (or zero-sized) context_window, so the ctx segment
# vanishes. The proxy knows each routed model's window (its model registry)
# and serves the session's newest routed turn at /model-context; ask it when
# usage is present but the size is missing. Proxy down or an unregistered
# model: no segment, same as before.
if [ "$ctx_size" -eq 0 ] && [ "$ctx_used" -gt 0 ] 2>/dev/null; then
  ctx_url="${HEADROOM_MODEL_CONTEXT_URL:-http://127.0.0.1:8787/model-context}"
  ctx_session=$(printf '%s' "$input" | jq -r '.session_id // empty')
  ctx_model=$(printf '%s' "$input" | jq -r '.model.id // .model.display_name // empty')
  ctx_size=$(curl -s --max-time 1 -G \
    --data-urlencode "session=$ctx_session" \
    --data-urlencode "model=$ctx_model" \
    "$ctx_url" 2>/dev/null | jq -r '.context_window // 0' 2>/dev/null)
  case "$ctx_size" in '' | null | *[!0-9]*) ctx_size=0 ;; esac
fi

cwd=$(echo "$input" | jq -r '.workspace.project_dir // .cwd // empty')

dir_line=""
if [ -n "$cwd" ]; then
  dir_line="dir:${cwd#"$HOME"/}"
fi

# Session model, short: Claude Code hands the full id (`claude-opus-4-8`);
# the `claude-` prefix carries no information, so drop it for width.
# Prefer .id (plain); display_name sometimes carries ANSI styling.
model_id=$(echo "$input" | jq -r '.model.id // empty')
[ -z "$model_id" ] && model_id=$(echo "$input" | jq -r '.model.display_name // empty' | sed "s/$(printf '\033')\[[0-9;]*m//g")
model_short=${model_id#claude-}

# Provider color for the model name, as truecolor RGB (256-color palette
# entries render inconsistently across terminals): Meta blue #0082FB for
# spark/muse, Anthropic orange #D97757 for opus/sonnet/haiku, bright white
# for OpenAI-routed (gpt/codex/o-series), X light blue #1D9BF0 for grok,
# teal #2DD4BF for SubQ, DeepSeek violet-blue #4D6BFE, GLM green #10B981,
# violet #A855F7 for Union. Anything else stays default.
model_color=""
case "$model_short" in
  *spark*|*muse*) model_color="0;130;251" ;;
  *savant*|*subq*) model_color="45;212;191" ;;
  *opus*|*sonnet*|*haiku*|*fable*|*mythos*) model_color="217;119;87" ;;
  *gpt*|*codex*|*o1*|*o3*|*o4*) model_color="255;255;255" ;;
  *grok*) model_color="29;155;240" ;;
  *deepseek*) model_color="77;107;254" ;;
  *glm*) model_color="16;185;129" ;;
  *union*) model_color="168;85;247" ;;
esac

parts=()
if [ -n "$model_short" ] && [ "$model_short" != "null" ]; then
  if [ -n "$model_color" ]; then
    parts+=("$(printf 'model:\033[38;2;%sm%s\033[0m' "$model_color" "$model_short")")
  else
    parts+=("model:$model_short")
  fi
fi
if [ -n "$five_pct" ]; then
  r=$(fmt_reset "$five_reset")
  s="5h:$(printf '%.0f' "$five_pct")%${stale}"
  [ -n "$r" ] && s="$s(${r})"
  parts+=("$s")
fi
if [ -n "$week_pct" ]; then
  r=$(fmt_reset "$week_reset")
  s="7d:$(printf '%.0f' "$week_pct")%${stale}"
  [ -n "$r" ] && s="$s(${r})"
  parts+=("$s")
fi
if [ "$ctx_used" -gt 0 ] && [ "$ctx_size" -gt 0 ]; then
  parts+=("ctx:$(fmt_tokens "$ctx_used")/$(fmt_tokens "$ctx_size")")
fi

[ -n "$dir_line" ] && echo "$dir_line"
(IFS=' '; echo "${parts[*]}")
