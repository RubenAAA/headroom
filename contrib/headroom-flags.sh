#!/usr/bin/env bash
# The proxy settings that were measured, in one place.
#
# SC2034/SC2054 disabled file-wide: HEADROOM_FLAGS is consumed by sourcing
# (restart-headroom.sh, claude-launcher), never referenced in this file.
# shellcheck disable=SC2034,SC2054
#
# Two things start the headroom proxy: `restart-headroom.sh` after a build, and
# `claude-launcher` when nothing is listening on 8787 — which is what happens
# after every reboot. Whichever starts it decides its flags for its whole life,
# because a proxy already on the port is reused and later flags are ignored.
# Keeping the list in two scripts meant a rebooted machine ran the launcher's
# copy, and the launcher's copy was short of three measured settings.
#
# Both scripts source this file and expand HEADROOM_FLAGS. Listen, upstream and
# the ctx/local-model flags stay with the callers, since those differ by path.
#
# Sourced, not executed. Anything here applies to a proxy that outlives the
# shell that started it, so change it and restart — editing this file alone
# changes nothing about the process already running.

# ON 2026-08-18. The five memory tools are injected into every request and the
# proxy answers the calls itself — Claude Code has never heard of memory_search
# and would reply "No such tool available", so the call must never reach it.
# The suppression is `proxy_owned_tool` in ccr_stream.rs, and its bool is now
# `ctx.memory.is_some()` at line 708. It used to be a hardcoded `false`, which
# is why this export sat at 0 from 2026-08-13: no tools injected, nothing to
# leak. tests/memory_continuation.rs drives the whole proxy over HTTP and proves
# the streamed call is intercepted, so the workaround is retired.
#
# Neither of these has a CLI flag; both have to be exported.
#
# TIMING: injecting the tools changes the tools array, which invalidates the
# cached prefix of EVERY live conversation at once — 239,277 creation tokens on
# a single turn when --prune-drop-tools last moved. Restart at a quiet moment.
export HEADROOM_MEMORY_INJECT_TOOLS=1

# `tool` = the model asks for memories when it wants them. `auto_tail`, the
# previous setting, appended recalled context to the user message on every turn
# whether it was wanted or not; a tool costs zero tokens until it is called.
export HEADROOM_MEMORY_MODE=tool

# Cost-aware auto-routing: tool-less turns go to the free tier instead of
# Claude. Deliberately no `max_input_tokens` bound to start: the router's
# size estimate counts system+tools (tens of thousands of tokens on real
# Claude Code traffic), so any bound needs a day of logs to calibrate.
# Watch `model routing decision` — the reason names the rule, input_tokens
# and has_tools per request — then add e.g. `"max_input_tokens": 30000.
# Expect a low initial fire rate (the client sends tools on most turns);
# that is the rule being conservative, not broken. Broaden later by
# dropping `require_no_tools` for small turns or adding a haiku rule.
# The target MUST be a route alias below; an unknown id would ride the
# default upstream and 404. Disable by unsetting the first line.
#
# Turned off for a few hours on 2026-09-07 as the suspect in a streaming
# failure it had nothing to do with. The real cause was the proxy forwarding
# the client's `accept-encoding` upstream on the passthrough path, so
# Anthropic's brotli-encoded SSE reached a parser that reads raw bytes; that
# is fixed in proxy.rs. Routed turns never had the problem — they build fresh
# upstream headers and ask for no encoding. Back on after an end-to-end check
# on a scratch proxy: a tool-less streamed turn on /v1/messages?beta=true
# returns a complete Anthropic SSE, and a turn with tools stays on Anthropic.
# Grep `model_route_rerouted` to see which turns left, and
# `model_route_served` for what each one then cost: it carries both model
# ids, the upstream's token counts, and whether the turn fell back.
#
# Rule keys, all optional except `to_model`, all ANDed, first match wins:
#   to_model          where a matching turn goes. Must be a route alias below.
#   require_no_tools  skip turns that declare tools.
#   max_input_tokens  skip turns bigger than this, to keep long-context work
#                     off the free tier. The estimate is characters over four
#                     across `messages`, `tools` and `system`, so a large
#                     system prompt counts even on a one-line question.
#   min_input_tokens  the same bound from below, for a route that only pays
#                     off on big turns.
#   max_output_tokens skip turns whose own `max_tokens` exceeds this; a turn
#                     that declares no budget never matches.
#   from_models       restrict the rule to these client model ids.
#   name              the label the decision log prints.
#
# OFF since 2026-11-06. Zen answered all 7,453 requests from Oct 30 to
# Nov 6 with 429 `FreeUsageLimitError` ("Free models work in OpenCode"),
# on every lane, so the rule served nothing. Worse, the 429 hold parked all
# 881 rerouted turns until the client gave up: WebFetch hung. Re-enable
# only after a 200 from the target.
export HEADROOM_MODEL_ROUTER_ENABLED=0
export HEADROOM_MODEL_ROUTES='[{"name": "no-tools->glm", "require_no_tools": true, "to_model": "claude-glm-5.3-flash"}]'

# Zen 429 hold OFF, same date and evidence: 0 of 881 held turns recovered.
# Zen's Retry-After counts down to 00:00 UTC (50525s at 09:57, 38547s at
# 13:17), so it marks a daily quota, not a limit a VPN rotation outlives.
# With the hold on, a `glm` or `spark` agent turn hangs; off, it fails in
# about 2s with Zen's message.
export HEADROOM_RETRY_ZEN_HOLD=false

# The Fireworks key lives in a private env file, never here. Guarded because
# the launcher sources this file under `set -e`: on a machine without a
# Fireworks account, an unguarded source would abort every launch.
if [ -r "$HOME/.config/headroom/fireworks.env" ]; then
  # shellcheck source=/dev/null
  source "$HOME/.config/headroom/fireworks.env"
fi

# Inbound token for callers that are not this machine (a trusted gateway, a
# non-loopback bind). Loopback callers never need it. Private file, never here.
if [ -r "$HOME/.config/headroom/proxy-token.env" ]; then
  # shellcheck source=/dev/null
  source "$HOME/.config/headroom/proxy-token.env"
fi

# How long a routed target is skipped after a turn had to fall back to the
# client's own model, in seconds. Default 300, `0` disables the skip so every
# turn re-probes the routed upstream. A rerouted turn whose upstream answers
# 429, 5xx, or nothing at all is re-sent to the model the client asked for,
# and the target is parked for this window rather than failing the next
# tool-less turn the same way. Grep `model_route_fallback` for the turns that
# fell back and `model_route_cooldown_start` for the window opening.
# export HEADROOM_MODEL_ROUTER_COOLDOWN_SECS=300

HEADROOM_FLAGS=(
  # Master switch for the proxy's memory subsystem, default false. It lived on
  # the `cclaude` command line for weeks and never once took effect: a running
  # proxy ignores flags, so every reuse dropped it, and the live process on
  # 2026-08-11 had neither the flag nor HEADROOM_MEMORY_ENABLED set. Moved here
  # so both start paths carry it.
  --memory true

  # ON 2026-09-20. Fallback project for requests that name no cwd anywhere.
  # Claude Code subagents get a system prompt with no environment block, so
  # ProjectResolver had nothing to resolve and resolve_ccr_workspace returned
  # None. That skipped track_ccr_context_records, leaving the CCR tracker index
  # empty — and with an empty index proactive expansion "can never fire"
  # (routed/transforms.rs). Offloaded tool output still landed in the store but
  # nothing could put it back, so the model saw `<<ctx:...>>` pointers where its
  # own `ls` output had been and re-ran the command instead. Measured on
  # 2026-09-19: 4,485 codex_ccr_workspace_unresolved events, 367,425 records and
  # 1.86 GB offloaded but never indexed, against only 794 ccr_retrieval_calls.
  # This is a last-resort tier: a request that names its own cwd in the system
  # prompt keeps its own project (see system_prompt_cwd_outranks_the_cli_override).
  # Consequence worth knowing: cwd-less subagent turns from *other* repos also
  # land here. Point it at a neutral directory instead if that matters more than
  # keeping this repo's subagents in this repo's workspace.
  --memory-project-root "$HOME/headroom"

  # ON 2026-08-17. The replay store is in memory, so every restart of this proxy
  # threw away the forwarded prefixes and the first turn of each live
  # conversation rebuilt its history: 352,167 tokens over 7 turns, 10% of all
  # failed cache re-use, each landing within minutes of a proxy start
  # (`bench/_wastewhere.py`). With a directory the prefixes are reloaded instead.
  #
  # Costs a few MB per active conversation. Files are swept at each start once
  # they are over an hour old, which is when the provider has dropped the entry
  # they name. Safe to delete the directory at any time — the worst case is one
  # decline per conversation, which is the old behaviour.
  #
  # VERIFIED on the 12:42Z restart of 2026-08-17, the first one with files on
  # disk to read. 76 files present, 37 fresh; the sweep took the other 39. Three
  # prefixes rehydrated within 32 seconds (256, 288 and 142 messages) and there
  # were ZERO replay declines of any kind afterwards. The ten post-restart turns
  # that reached the ledger, depth 259-306, created a mean 1,120 tokens against a
  # 909 settled median for that depth — no restart penalty at all, where the
  # baseline for a 150-400 message conversation inside 300s of a start was 6,018.
  # Look for `prefix_replay_rehydrated` to confirm after any future restart.
  --replay-store-dir "$HOME/.local/state/headroom/replay-prefixes"

  # CTX store: the proxy's default (${HEADROOM_WORKSPACE_DIR:-~/.headroom}/ctx)
  # unless an operator points it elsewhere. A personal profile directory used
  # to be hardcoded here; that is local setup, not a repo default.

  # 15000 -> 8000 on 2026-08-17. A block only offloads if the digest is smaller
  # in TOKENS, and the preview cut now scales with the block, so the floor is
  # what decides how much of the pool is reachable at all. Measured over 4,046
  # forwarded bodies: raw tool_result blocks are 22% of a 135,814-token mean
  # prompt, and the 4-15KB band holds more of them than everything above 15KB.
  # At 8,000 the reachable share of tool_result bytes goes from 27% to 37%
  # (+3.8% of the whole prompt); 4,000 reaches 45% and is the next step if the
  # previews turn out to read well enough.
  #
  # Cache risk: none for the blocks this newly reaches. A result is offloaded on
  # the turn it arrives, while it is still the last message and has never been
  # cached. Frozen history is a different matter and is gated separately below.
  #
  # The cost is readability, not tokens: an 8KB command output becomes a 2KB head
  # plus a `headroom_retrieve` pointer. Raise the floor if that starts to bite.
  #
  # Then 8000 -> 4000 the same day, once the ledger showed where the money is:
  # over 3,446 billed turns, cache READS are 62.8% of the bill and 88.8% of it on
  # prompts past 150k. The bill is prompt size, so bytes are the target, and this
  # band is reached for free — a result is digested on the turn it arrives, while
  # it is still the last message and has never been cached. 4,000 reaches 45% of
  # all tool_result bytes against 37% at 8,000, worth about 1.6% of the bill.
  #
  # 4000 -> 2000 on 2026-08-18. Bash-heavy traffic sits well under the old floor:
  # in one captured body 292 of 301 tool_result blocks were beneath it, 224 KB of
  # 283 KB unreachable whatever the gate decided. Benched over 7,674 turns with
  # `cachesim.py experiment --weights api`, floors against the client baseline:
  #
  #     4000  -2.4%      2000  -2.6%      1200  -2.0%      800  +0.5%
  #
  # It turns over exactly where the arithmetic says it must: the preview is a
  # quarter of the block clamped to a 600-byte floor, so below ~1,200 bytes a
  # digest stops shrinking anything and the footer starts costing more than the
  # block. 2,000 is the last floor where every reached block still pays.
  #
  # Read that -2.4% control before expecting much from this line. Those arms run
  # offload over what we ALREADY forwarded, so 4000 scoring -2.4% is savings we
  # are not taking today; moving the floor is worth about 0.2pp of it.
  #
  # The line below used to blame the PR-J4 boundary gate for the rest. Measured
  # 2026-08-18, that was wrong. Benching the policy with the boundary
  # requirement and again without it gives -11.6% either way — 0.01% apart —
  # because the near-tail window catches a block as it slides through distance
  # 4-7 and a first conversion almost never needs a boundary at all. So the
  # backlog the gate defers is small, and where the rest of that number lives is
  # still an open question.
  #
  # 2000 -> 20000 on 2026-09-24. The cache simulator above prices only what
  # offload saves; `scripts/offload-ledger.py` also prices what it costs. Over
  # 7.4 days, hidden `headroom_retrieve` rounds and re-reads cost 126% of the
  # saving at 2000. The sweep peaks at 20000 under both weight sets, flat from
  # 18000 to 22000. See docs/notes/learnings/offload-loses-at-2000-bytes.md.
  --ctx-offload-min-bytes 20000

  # Spark only, OFF until measured live: replace tool results and large tool_use
  # inputs of at least this many bytes in Spark history older than the newest
  # 20 messages with retrievable digests, on any turn. Spark's input is free, so
  # the rewrite costs nothing; what it can cost is a hidden headroom_retrieve
  # round trip (2.2 s median on Zen) and re-reads, which made 2,000 bytes a loss
  # on Claude (docs/notes/learnings/offload-loses-at-2000-bytes.md). Offline on
  # the 1M-token session: 16% of the old history at 400 to 1,000 bytes. Try 1000,
  # then watch `ctx_offload_spark` and the retrieval rate. 0 = off.
  --ctx-offload-spark-min-bytes 1000

  # ON 2026-08-17. --exclude-tools keeps Read/Grep/Glob results verbatim so the
  # model never edits a file from a summary of it. That argument is about the
  # results in play, and it was being applied to the entire history: raw Read
  # output was 9.9% of the mean prompt with not one block ever digested. Offload
  # is not a summary — the bytes come back from `headroom_retrieve`, which is
  # itself excluded — so past a few messages the protection costs more than it
  # buys. Offloading everything stale at a 4,000-byte floor is 11.4% of the
  # prompt on the same capture.
  #
  # HOW MUCH OF THAT ACTUALLY ARRIVES IS UNMEASURED, and the honest guess is a
  # fraction. Distance from the tail grows, so a block crosses this margin while
  # already inside the cached prefix, and converting it there rewrites the prefix
  # from that point. The code therefore holds the first conversion until the
  # drift detector reports a rebuild boundary — a turn already being rewritten.
  # Live, that is roughly 1 turn in 50, so the backlog converts in occasional
  # batches rather than steadily. Deliberate: converting a block at message 10 of
  # 300 on a quiet turn takes about 1.45 * tokens_after / (0.09 * tokens_saved)
  # turns to pay back, which is hundreds.
  #
  # Verify with `grep ctx_offload_accounting` — blocks_offloaded is this flag
  # working, blocks_deferred is it waiting.
  --ctx-offload-stale-messages 4

  # ON 2026-08-17, and it is what makes the flag above pay. Boundaries turned out
  # to be about 1 turn in 50, so waiting for one harvested nothing: 20 turns
  # after the restart that shipped it, 20 blocks deferred and 0 converted.
  #
  # A window opens the band just past the margin, where the rewrite is cheap
  # enough not to need a boundary. The arithmetic, from 3,545 bodies at depth
  # >= 20: creation bills 1.45 against 0.09 for reads, so a conversion pays back
  # after 16.1 * tokens_after / tokens_saved turns. The last 4 messages are 1,460
  # tokens and a qualifying block there saves 2,280 — a 10-turn payback, against
  # a median conversation of 15 turns and with 51-150-turn conversations holding
  # 58.7% of every cache read we pay for.
  #
  # KEEP IT NARROW. The last 8 messages are already 3,699 tokens, so widening
  # this raises the cost faster than the saving; at 20 messages back the payback
  # is longer than 98% of conversations ever live. 4 is the measured setting.
  #
  # This is the only setting here that spends cache on purpose. If depth-binned
  # creation per turn rises and stays risen, this is the first thing to switch
  # off — `bench/_ttlverdict.py` is the shape of that check.
  --ctx-offload-stale-window 4

  # KEPT ON, 2026-08-17, after nearly being switched off on a bad reading.
  # `bench/ab_replay.py` prices injection at 6.8 points of an 11.5% loss: turn
  # count goes 9.25 -> 10.25, and one run spent a turn on a `Bash` call the task
  # did not need, because the recalled text comes from earlier sessions in this
  # repo and those are full of shell work.
  #
  # That harness cannot see the other side of the trade. Its prompts are scripted,
  # so there is nothing for recall to save; every tool is disallowed, so a tool
  # call it induces is waste by construction rather than a shortcut that skipped a
  # file read. Injection is an upfront cost against later savings, and the A/B
  # measures the cost with the saving set to zero.
  #
  # So the 6.8pp is a ceiling on the harm, not an estimate of it. Judging this
  # needs real sessions: same task, same files, injection on and off, counting
  # tool calls to first useful edit. Until that exists, leave it on.
  --compression-mode all_messages
  --prefix-replay true

  # MEASURED AND KEPT, 2026-08-11. Reads 0.058 create/read against the
  # 12:02:29 control's 0.076 — but only once each conversation's first turn is
  # dropped. Those turns have no prefix to read and write the lot; counted in,
  # the run reads 0.095 against 0.085 and looks beaten. Compare on
  # `create / read, steady` from ~/headroom-savings.py, never the whole-run
  # line. The second marker is a hedge: a breakpoint caches everything before
  # it, so when the newest message changes the older marker still names a
  # prefix the provider holds.
  #
  # RE-EXAMINED 2026-08-17 and kept. `bench/cachesim.py` prices one marker 2.6%
  # better and is not to be believed here: it priced the split TTL below at -38%
  # and that cost +511% on live traffic. The post-mortem of that failure is an
  # argument FOR the second marker — what broke was the hedge itself, which only
  # pays while the older entry is alive. Live A/B says two, the simulator says
  # one, and the simulator has a demonstrated 5x error on the adjacent question.
  # Settle it with `bench/_ttlverdict.py`-style depth-binned ledger A/B if it
  # comes up again, not with the simulator.
  --cache-tail-breakpoints 2

  # TRIED AND REVERTED, 2026-08-11 12:30Z. The tail marker covers the system
  # prompt only on turns where it hits, and this client edits history, so it
  # misses often. The system markers were the floor under those misses: mean
  # creation per request went 11,118 -> 39,208 without them while the median
  # barely moved. Leave off unless the drift rate goes to near zero.
  --strip-system-cache-breakpoints false

  # Marker budget with the system markers kept: 2 on system + 2 on the message
  # tail is exactly Anthropic's cap of 4. Nothing in the code enforces that
  # sum, so do not add a third message slot without dropping something else.

  --enable-cross-turn-dedup

  # Also fold repeated spans in user-role text (subagent reports, hook feedback)
  # on the routed path, keeping the newest 8 messages verbatim. -9% of user text
  # on the 1M-token Spark session (docs/notes/ideas/jev-context-refresh.md).
  # A message aging out of the 8 is rewritten once, so the provider's cached
  # prefix changes; Spark's is free. 0 turns it off.
  --cross-turn-dedup-user-text-tail 8

  # TRIED AND REVERTED, 2026-08-17. Splitting the TTL — 1h on the tools and
  # system prefix, the 5-minute tier on the message tail, the long TTL taken
  # back every tenth turn as an anchor — priced at -38% in `bench/cachesim.py`
  # and cost five times more in production. Depth-binned actual creation per
  # turn, from `bench/_ttlverdict.py` over 1,009 ledger-joined turns:
  #
  #     depth 0-20    1,994 ->  9,562     depth 50-100    1,601 -> 5,809
  #     depth 20-50     772 -> 13,092     depth 100-200   1,521 -> 9,837
  #
  # +511% standardised for depth, flat across 489 minutes, so not restart
  # warm-up. Creation VOLUME is what rose, which no weighting of the window can
  # explain away. The mechanism is the second tail breakpoint below: it is a
  # hedge that only pays while the older entry is still alive, and at five
  # minutes it is not, so a miss on the newest entry falls back to the system
  # boundary and rewrites the conversation instead of landing one marker back.
  #
  # Do not re-enable without an A/B on live traffic. The simulator cannot judge
  # this one: it models expiry from inter-turn gaps and read renewal, and both
  # were right in isolation while the interaction above was invisible to it.
  --split-cache-ttl false
  --force-1h-cache-ttl true

  # PENDING, off until the mapping holds. Subagent traffic arrives on the
  # 5-minute default and runs to completion in seconds (0 of 2,011 gaps past
  # 5 minutes in sub-5-minute conversations over ~90h of ledger), so the 1h
  # upgrade above buys those turns 2.0x entries that die unused: 9.0M
  # creation tokens, 12.7% of all creation, ~6.7M input-equivs at stake.
  # When true, bodies whose markers are all explicitly 5m skip the pin;
  # main-loop (1h) and mixed bodies still pin, so the tail hedge from the
  # +511% split-TTL lesson is untouched.
  #
  # Enable only after `upstream-python/bench/_ttlsubagent.py` (mapping mode)
  # confirms all-5m ⟺ short conversations over days of `client_ttl` lines,
  # then settle with the same script in A/B mode across the flip epoch.
  # --respect-client-5m-ttl true

  # ON 2026-11-02, under measurement. Claude Code stopped sending explicit 5m markers in
  # September, so the flag above never fires. Subagents now arrive unmarked,
  # with cc_is_subagent=true in the system[0] billing header. Over
  # 2026-10-26..11-02 they wrote 6.3M 1h tokens a week and ran -10.5% against
  # stock; main conversations ran +15.1%. When true, unmarked subagent bodies
  # skip the pin. Main-loop bodies, including the unmarked last request
  # before compaction, still pin.
  #
  # VALIDATED 2026-12-09 on the subscription meter (2026-11-22..12-09, 945
  # segments, 17.8M real opus.w5 tokens): opus.w5 = 2.70 %/1M [2.48..3.16] vs
  # opus.w1h = 3.40 %/1M [3.25..3.59] (~0.70% of a 5h window saved per 1M
  # write tokens; non-overlapping CIs). Also skips 1h pinning on unmarked
  # single-turn helpers (<=1 message, <=1 tool: 428/428 single-turn, 10.1M
  # tokens over 11-30..12-09). Main compaction turns still pin because 54/56
  # read warm 1h prefixes (13M tokens) that a 5m marker would bust.
  --subagent-5m-ttl true

  # ON 2026-08-17. Holds the working-directory line in the system preamble to
  # the value each conversation opened with, and restates the live one at the
  # message tail where changing it costs nothing. The line sits inside every
  # cached prefix with no marker of its own, so a `cd` or a worktree change
  # re-creates the conversation from the system block down: one such edit cost
  # 65,051 tokens against a depth-peer average of 4,637 (`bench/_syscost.py`
  # over 1,035 ledger-joined turns).
  #
  # Fires only on a directory change — 1 turn in 1,035 of that capture — so a
  # week of traffic is needed before the effect is visible in the bill. Look for
  # `working_directory_held` in the log to confirm it is running at all.
  #
  # It is the only setting here that adds text the client did not send. The added
  # text is one stable sentence, and it depends on --prefix-replay to persist,
  # which the code enforces.
  --hold-working-directory true

  # ON 2026-09-08. Holds the opening role sentence of the system preamble to
  # the form each conversation opened with. Claude Code swaps between "helps
  # users with software engineering tasks" and "helps users according to your
  # Output Style" mid-session, on no operator action: four sessions flipped
  # within 70 seconds of each other on 2026-09-07 and back nine minutes later.
  # The sentence heads the same 14,000-character block as the directory line,
  # so each flip re-caches the conversation from the system block down:
  # 788,210 tokens in 8 flips that day, the largest source of waste left once
  # the two defects of that date were fixed.
  #
  # Look for `role_sentence_held` in the log to confirm it fired. It rewrites
  # one sentence the client sent to another the same client sent earlier in
  # the same conversation; the `# Output Style` section that carries the style
  # itself is untouched.
  --hold-role-sentence true

  # `serena` was added here on 2026-08-17 and taken straight back out. All 29 of
  # its tools were sent in 13% of turns across a 4,361-body capture and none was
  # ever called, which looked like 1,073 tok/turn of dead weight.
  #
  # Wrong layer. MCP servers are already distributed per repo — the census shows
  # it plainly: serena and ai-lens in 13% of turns, codebase-memory in 54%,
  # aws-dataprocessing in 29%. A server reaching a request means someone enabled
  # it for that repo on purpose. Dropping it here overrides that decision in
  # every repo at once, silently, and the proxy is not where per-repo tooling
  # gets decided. Prune a server from its `.mcp.json` if it is not wanted there.
  # 32,768 -> 8,192 on 2026-08-17. The budget is per REQUEST while the appends it
  # governs are cumulative in the conversation: CCR proactive expansion adds up to
  # the whole budget to the newest user message, prefix replay keeps it there, and
  # the next turn adds another. Every turn individually respects the ceiling and
  # the conversation accumulates without one.
  #
  # Usually invisible — expansion reaches 15% of turns and averages 513 tok/turn,
  # 0.2% of the bill. The tail is not invisible: one conversation on 2026-08-17
  # carried two expansion blocks of 22,825 and 23,041 tokens and ran 6.8% LARGER
  # than what the client sent, 16,996 tokens a turn. On the same turn, offload had
  # just shrunk a tool_result by 2,835 tokens and expansion pasted 22,825 tokens
  # of previously-offloaded content back into the same message.
  #
  # 8,192 bounds the accumulation four times tighter. Recall is charged whole and
  # never clipped (it sits in messages[0], so clipping it would bust byte zero) —
  # it is about 1,519 bytes, so it still fits comfortably.
  --max-injection-bytes 8192

  # OFF 2026-08-17, on evidence that arrived by accident. It fired in the session
  # that was measuring it: a 4,849-byte tool result was offloaded to a digest plus
  # a retrieval pointer, and expansion then appended the WHOLE original back into
  # the next prompt, labelled "42 items compressed in turn 712, high relevance to
  # current query".
  #
  # So the prompt ends up carrying both the digest and the content it stands in
  # for. That is not a smaller saving, it is a larger prompt than never offloading
  # at all, and it is why one conversation ran 6.8% bigger than what the client
  # sent — two expansion blocks of 22,825 and 23,041 tokens.
  #
  # What it was for is real: content the model may need again without asking. That
  # is what `headroom_retrieve` does, on demand, paid only when it is used, and the
  # digest carries the pointer. Guessing costs the full price every turn forever.
  #
  # `--ccr-max-proactive-expansions 2` and the budget above bound it but cannot fix
  # it: the pathology is re-adding what was just removed, at any size.
  --ccr-proactive-expansion false

  --prune-drop-mcp claude-in-chrome,claude_ai_Canva,claude_ai_Gmail,claude_ai_Hugging_Face,mobbin,plugin_perplexity_perplexity,qwen,tmux,playwright-chromium,slack

  # These Claude Code built-ins were present in 64% of captured tool-block
  # splits and were never called. Drop exact names to keep the tool fingerprint
  # stable without affecting MCP tools or similarly named future tools.
  #
  # Extended 2026-08-17 from a per-tool census of 4,361 forwarded bodies (tool
  # definition bytes, weighted by how often each is sent, against tool_use calls
  # for the same name). The tools block is 17,253 tok/turn, 12.6% of the prompt,
  # and 34% of it had never been called once. It is also the cheapest thing here
  # to change: the array is byte-identical every turn and sits before `messages`,
  # so dropping an entry shrinks every future prompt without rewriting any
  # cached prefix — unlike history, where a rewrite costs 16 read-turns per
  # write-token.
  #
  # EnterWorktree + ExitWorktree, 1,859 tok/turn, in 98% of turns, never called.
  # Instructions say to use a worktree only when explicitly asked, and `git
  # worktree add` does the same job through Bash, so this loses a shortcut
  # rather than a capability.
  #
  # KEPT despite never being called: EndConversation (823 tok/turn) is a safety
  # valve and is meant to go unused. `headroom_retrieve` (139) is what makes
  # offload lossless and must never be dropped.
  #
  # NO MCP TOOL BELONGS ON THIS LINE. Six codebase-memory tools (437 tok/turn)
  # and 32 ai-lens tools (1,617) went a whole capture without a single call, and
  # both sets were reverted unshipped: MCP membership is decided per repo, and
  # 14 hours of silence says nothing about a tool used once a month in a repo the
  # capture barely covers. Only Claude Code's own built-ins, which every request
  # carries whatever the repo, are fair game here.
  # EndConversation added 2026-08-17: 1,316 tok of schema, never called in 1,869
  # captured bodies, and it is reserved for sustained abuse — dropping it costs
  # nothing real. EnterWorktree/ExitWorktree measured at 1,130 and 707.
  # Only Claude Code built-ins here; MCP membership belongs in per-repo config,
  # which is also the only layer where changing it is free.
  # WaitForMcpServers added 2026-09-23: the MCP-connect wait affordance, and
  # the flapper pin-roster (B3) was built for — 19 recaches / 342k tokens in
  # 3h on 2026-09-06. Zero invocations in 78 logged host-tool calls and never
  # seen called on the Anthropic path; the pin already holds the roster, so
  # this only removes dead definition weight. Slow-MCP session starts lose
  # the explicit wait; revert if models race half-ready servers.
  --prune-drop-tools ListMcpResourcesTool,ReadMcpResourceTool,ReadMcpResourceDirTool,EnterWorktree,ExitWorktree,EndConversation,WaitForMcpServers

  # Anthropic's own server-side context GC, on 2026-08-17. Clears tool results
  # older than the last 20 tool calls before the prompt reaches the model, so the
  # cleared tokens are never billed as input at all. Nothing is rewritten in the
  # body, so unlike our own offload there is no prefix-drift risk.
  #
  # Measured by replaying 8 consecutive deep turns against the API: cache_creation
  # came back IDENTICAL to control on every turn (872, 664, 234, 10539, 2920, 354,
  # 1071) while ~11,500 tokens per turn left the prompt — -8.8% weighted turn
  # cost. A 394-message pair cleared 33,690 for -18.7%. It scales with depth,
  # which is where the bill lives.
  #
  # keep=20 rather than 6: removes 17.4% of input tokens against 20.4%, so the
  # last twenty tool results — everything the model plausibly still needs — cost
  # only 3pp of the saving. Beyond that window old tool output becomes a
  # placeholder and cannot be recovered in-conversation; the model has to re-run
  # the tool. That is the real price of this line.
  #
  # clear-at-least stops a small clear from buying a full cache write: under 5k
  # clearable the API skips the strategy and the cached prefix survives.
  # Complements --ctx-offload-stale-window, which digests blocks 4-8 messages
  # back (inside the keep window) and could never convert the deep backlog.
  #
  # NOT set: --context-edit-keep-thinking. It removes 12.2% more, but Anthropic
  # reversed the default to KEEP prior turns' thinking on Opus 4.5 and 4.6+ and
  # started billing it, which is the best evidence there is that the models we run
  # actually use it. See docs/context-editing-api-facts.md in the headroom repo.
  # OFF since 2026-08-17 20:30Z. Measured on live traffic after ~3 hours, not on
  # the small sample that justified switching it on. Deep turns (>=100k prompt),
  # like for like:
  #
  #   cleared = 0   133 turns   10,051 creation   136,181 read   26,831 weighted
  #   cleared > 0   706 turns   13,418 creation   165,533 read   34,354 weighted
  #
  # +28% per turn, and reads went UP, so it never delivered the saving it was
  # enabled for. Depth-binned against the morning it is worse still: +106% at
  # 100-150k, +171% at 150-200k, +431% at 200k+ — cost rising with prefix length,
  # which is the signature of recreating the whole prefix.
  #
  # Cause: keep=20 is a SLIDING window. New tool uses push old ones out, so the
  # clearing boundary advances, and each advance makes the server's edited prefix
  # differ from its cached one at an earlier position. One conversation, four
  # consecutive turns:
  #
  #   19:12:08  cleared=43247  creation=206,319  read= 43,551   <- boundary moved
  #   19:13:17  cleared=43221  creation=  6,504  read=249,870
  #   19:13:32  cleared=43295  creation=  1,876  read=256,374
  #   19:13:40  cleared=56035  creation=203,763  read= 43,551   <- moved again
  #
  # Between moves it is nearly free. At a move, read collapses to the surviving
  # head and the rest is rebuilt. Per move: ~204k creation (296k weighted) to
  # save ~12.8k more cleared tokens a turn (~1,150 weighted) = 252 turns to break
  # even, against a p90 conversation of 64. No keep value fixes it, because any
  # sliding window slides.
  #
  # It is NOT our prefix replay: those busts logged unexplained_after_replay with
  # drift_dims empty, so the bytes we sent matched. The edit happens after we
  # hand the body over. Re-enabling needs a depth-binned A/B over hours, and
  # watch cleared_input_tokens on the 'sse stream closed' line — a stable count
  # is cheap, a changing one is a full rebuild.
  #
  # --context-edit
  # --context-edit-keep-tool-uses 20
  # --context-edit-trigger-tokens 30000
  # --context-edit-clear-at-least 5000

  # Renamed from the bare `claude-codex-5.6` on 2026-08-11 so every alias names
  # its model. The old name stops routing at the next proxy start — pick
  # `claude-codex-5.6-luna` from /model instead.
  --extra-model-route claude-codex-5.6-luna=https://api.openai.com/:translate:gpt-5.6-luna
  --extra-model-route claude-codex-5.6-terra=https://api.openai.com/:translate:gpt-5.6-terra
  --extra-model-route claude-codex-5.6-sol=https://api.openai.com/:translate:gpt-5.6-sol
  # GPT-6 line, same shape as the 5.6 routes above: one alias per model, all
  # sharing the --codex-auth-file below.
  --extra-model-route claude-codex-6-astra=https://api.openai.com/:translate:gpt-6-astra
  --extra-model-route claude-codex-6-sol=https://api.openai.com/:translate:gpt-6-sol
  --extra-model-route claude-codex-6-luna=https://api.openai.com/:translate:gpt-6-luna
  # Current Codex lineup (2026-12-21, developers.openai.com/codex/models):
  # 6.3 Astra is the latest and the recommended pick (Astra runs a 3x usage
  # promotion), 6.2 Sol the everyday one, 6.1 Terra the fast one, and Luna
  # (`claude-codex-6-luna` above) the efficient one for menial high-volume
  # tasks. All probed through this proxy with the Codex login before being
  # added. The 5.6 Sol/Terra routes above are retired from Codex's picker
  # but still answered by the API.
  --extra-model-route claude-codex-6.3-astra=https://api.openai.com/:translate:gpt-6.3-astra
  --extra-model-route claude-codex-6.2-sol=https://api.openai.com/:translate:gpt-6.2-sol
  --extra-model-route claude-codex-6.1-terra=https://api.openai.com/:translate:gpt-6.1-terra
  # Points at a Codex CLI auth.json; drop the line if you don't use Codex.
  # install.sh rewrites the path to whichever ~/.codex*/auth.json it finds.
  # NOTE: `codex` CLI with CODEX_HOME unset reads $HOME/.codex/auth.json
  # (work account); keep this pointed there so the proxy and the CLI share
  # credentials and token refreshes.
  --codex-auth-file "$HOME/.codex/auth.json"

  # Muse Spark 1.3 free via OpenCode Zen, with no key anywhere — not Meta's,
  # not Zen's. Zen serves the contributor-free tier anonymously when the
  # request carries the real OpenCode session identity (verified 2026-09-19:
  # the exact OpenCode Responses shape plus x-opencode headers returns 200
  # without Authorization; the same request with either local key is 429).
  # `:auth=none` declares the route carries no credential, so it gets neither
  # the Codex ChatGPT token above nor the caller's key.
  #
  # The `:openai:TARGET` form matters: it selects the /v1/responses endpoint.
  # The bare `:openai` form would hit chat-completions, which Zen 500s for
  # Muse (Responses-only model). Tradeoffs of the free tier: dynamic
  # unpublished quota (429s with multi-hour retry windows — keep a paid
  # fallback) and Meta may train on prompts/completions.
  # The old key-auth form was added after a MissingSessionID probe, but it
  # spends the authenticated free-pool quota and currently returns a long
  # 429 window. Keep the free route anonymous; the OpenCode headers are the
  # identity gate, not the bearer token.
  # The session id comes from OpenCode's local DB. To pin one, set
  # HEADROOM_ZEN_SESSION (and HEADROOM_ZEN_PROJECT) in the proxy's
  # environment; both are read on each request, so no restart is needed.
  --extra-model-route claude-muse-spark-1.3=https://opencode.ai/zen/v1:openai:muse-spark-1.3-contributor-free:auth=none
  --extra-model-route claude-union-alpha=https://opencode.ai/zen:anthropic:union-alpha:auth=OPENCODE_API_KEY

  # OpenCode Go subscription routes. The OpenCode CLI stores the key in
  # ~/.local/share/opencode/auth.json (the same key OpenCode Go uses); the
  # proxy reads it from OPENCODE_API_KEY. The Go inference host still requires
  # x-opencode-session: the proxy injects the real session from OpenCode's
  # local DB for every opencode.ai upstream. The base is
  # /inference/go/openai/v1, not the anon free tier's /inference/openai/v1.
  #
  # DeepSeek V4.1 Flash 1214 (released 2026-12-14): 1M context, 384k output.
  # Model metadata recommends Chat Completions (`:chat:`), like the free
  # route it replaces; the proxy lowers tool names on opencode.ai anyway.
  --extra-model-route claude-deepseek-v4.1-flash=https://opencode.ai/inference/go/openai/v1:chat:deepseek-v4.1-flash:auth=OPENCODE_API_KEY

  # Retired by OpenCode (410, seen 2026-12-25); kept so a request names its
  # own error. No agents use it.
  # SubQ Savant 1.4 Free (beta): 4M context/output, Responses API only
  # (`recommended_api: responses`), hence the target form for /v1/responses.
  # Free on the Go subscription (list cost $0), and also served by the free
  # tier with tighter rate limits, so it keeps working when Go is spent;
  # still authenticated and
  # session-header gated like DeepSeek.
  --extra-model-route claude-subq-savant-1.4-free=https://opencode.ai/inference/go/openai/v1:openai:subq-savant-1.4-free:auth=OPENCODE_API_KEY

  # GLM-5.3 Flash, free on OpenCode's free tier, for the `glm` and `glm-explore` agents and
  # the no-tools rule above, since Zen retired muse-spark-1.3-contributor-free
  # (410 "deprecated", 2026-10-18). Chat Completions only, like DeepSeek.
  # 200k context, 32k output. OpenCode 1.18.34 posts to /inference/openai/v1;
  # the old /zen/v1 path answered every free model 429 "Rate limit exceeded"
  # from every exit on 2026-10-18 while the new path served them all.
  --extra-model-route claude-glm-5.3-flash=https://opencode.ai/inference/openai/v1:chat:glm-5.3-flash-free:auth=none

  # Fireworks AI (nexus account: a free trial week, then a subscription).
  # OpenAI-compatible chat completions, so the
  # `:chat:` shape with the base ending in /v1: the proxy appends
  # /chat/completions. Fireworks does not serve the Responses API, so `:openai:`
  # would 404. The key comes from FIREWORKS_API_KEY, exported by
  # ~/.config/headroom/fireworks.env (sourced at the top of this file);
  # `:auth=` names the variable, never the token. Upstream ids as listed by
  # `GET https://api.fireworks.ai/inference/v1/models`.
  --extra-model-route "claude-fw-glm-5p3=https://api.fireworks.ai/inference/v1:chat:accounts/fireworks/models/glm-5p3:auth=FIREWORKS_API_KEY"
  --extra-model-route "claude-fw-deepseek-v4p1-flash=https://api.fireworks.ai/inference/v1:chat:accounts/fireworks/models/deepseek-v4p1-flash-1214:auth=FIREWORKS_API_KEY"

  # Weaker, faster sibling for the spinner sidecar was 1.2 (~250 tokens
  # vs 1.3's ~500-1000, measured 2026-09-06) until Zen retired
  # muse-spark-1.2-contributor-free: every sidecar call 404s since
  # 2026-09-14 (635/635 failures, `not_found_error model:
  # claude-muse-spark-1.2`), each burning one wasted call before the Haiku
  # fallback. The 1.2 route below stays only so an explicit request for it
  # fails at Zen with its own error rather than mismatching a route table
  # entry; nothing selects it anymore.

  # Spinner summaries (the per-agent description in the statusline agent list)
  # come from space-bunny-free on OpenCode's free inference endpoint: free,
  # ~1-2 s, and its provider keeps no data and does not train on it. The
  # route is named for the upstream model (no target model, so the chat shape).
  # longcat-2.5-preview-free was refused by Zen's free-tier gate when tried in
  # September. It is served as of 2026-10-15, but reasons before answering
  # and took 3-5.5 s per summary against space-bunny's 0.9-1.9 s.
  # The fixed line below answers when Zen fails, so the fallback spends no
  # Claude quota (it was Haiku before 2026-09-30).
  --extra-model-route space-bunny-free=https://opencode.ai/inference/openai/v1:openai:auth=none
  --sidecar-model space-bunny-free
  --sidecar-local-answer Working

  # Hand Zen's encrypted reasoning back on the next turn. Zen binds each blob
  # to the caller it issued it to, so one from another exit is refused with a
  # 400; the proxy then drops the blobs, remembers them and resends once (see
  # `routed/reasoning_blobs.rs`). Off since 2026-09-14, when a rotation made
  # that 400 repeat on every turn. On from 2026-09-30 as a trial: watch
  # `zen_reasoning_blobs_dropped` (each one is a wasted request) and revert if
  # Spark turns get slower with no better answers.
  --zen-reasoning-replay true

  # Replay only the newest 10 blobs. Each is about 600 tokens of Spark's window
  # (measured 2026-10-01); the 1M-token session carried 215, about 13% of it.
  # An older blob drops out of the request as it ages, keeping its summary.
  --zen-reasoning-keep-recent 10

  # Jev context refresh, observe mode (see docs/notes/ideas/jev-context-refresh.md).
  # Past this many estimated tokens a Spark turn starts a background run that
  # asks Jev which earlier exchanges, and tool rounds of the current task, the
  # task no longer needs, and logs `ctx_refresh_exchange` per unit and
  # `ctx_refresh_observed` per run. It changes no request. Once per session per
  # 30 minutes, at most 100 units, because the free Jev endpoint rate-limits.
  # Added 2026-10-01; read the log before building the apply half. 0 turns it
  # off.
  --ctx-refresh-observe-tokens 400000

  # ─── Defaults, written out ──────────────────────────────────────────
  #
  # Everything below carries the binary's own default value, spelled out so
  # the config states what is in effect rather than leaving it implied.
  # Added 2026-08-17 after --image-optimize turned out to have been
  # advertising itself as enabled, and doing nothing, for months.
  #
  # Changing any value here changes behaviour — these are live flags, not
  # documentation. Anything touching tools[] or the system block re-keys
  # every live conversation at once.

  # Cache and prefix
  # master switch for the prefix cache machinery
  --cache true
  # seconds; --force-1h-cache-ttl pins the wire markers to match
  --cache-ttl 3600
  --cache-max-entries 1000
  --cache-control-auto-frozen enabled
  # inert here: measured 2026-08-17, tool ORDER never varies (16 ordered
  # fingerprints, 16 sorted). Membership is what splits the block
  --cache-stable-tool-order true
  # and this is the fix for membership: a tool the client drops for one
  # turn (SendUserFile, WaitForMcpServers) goes back in at its old spot.
  # Measured 2026-09-06: 19 recaches, 342k wasted tokens in one 3h run.
  --cache-pin-tool-roster true
  # Reversible redaction on routed translate paths (e.g. the Contributor Free
  # tier, which trains on prompts): secrets and emails go out as opaque
  # __HR_*__ tokens; your home dir goes out as __HR_HOME__ with the rest of
  # the path in the clear, so the model keeps the project structure it needs
  # while your username and machine layout stay home. Everything is restored
  # at the client edge — including inside tool_use inputs, so local tools keep
  # working on real paths. Map lives in process memory only. Local artifacts
  # (logs, sessions DB) still see real text; this guards the wire, not the disk.
  --redact-sensitive true
  # Path masking is a separate switch: off, so paths go out in the clear.
  --redact-paths false

  # Compression pipeline
  #
  # --compress-system-messages and --compress-user-messages are DEAD. Checked
  # 2026-08-17: the proxy parses them, defaults both to true, and never reads
  # either outside the `agent-savings` CLI subcommand. content_router carries
  # fields of the same name that only a SavingsProfile writes and nothing reads;
  # live_zone::DispatchConfig declares them and neither reads nor writes them.
  # `skip_user_messages`, which they claim to override, is never read either.
  # --compression-mode is consulted only on the Gemini and local-model paths, so
  # no user or system prose is compressed on Anthropic traffic at all. Left at
  # their defaults deliberately — changing them cannot do anything.
  --compress-system-messages true
  --compress-user-messages true
  --compression-max-workers 4
  --smart-crusher-compaction true
  # No-op: SmartCrusher has no token floor; kept so the file keeps parsing.
  --min-tokens-to-crush 200
  # Wired 2026-09-28 (was a no-op); 15 is the crusher's own default.
  --max-items-after-crush 15
  # 0 = no ratio target; the transforms decide
  --target-ratio 0
  --lossless false
  # ON 2026-09-18 (was false). The flag was previously a no-op on the Rust
  # live-zone path — code_aware_compressor fired 2,097 times live regardless
  # (261k tokens saved, no invalid-syntax signal under the re-parse gate).
  # The dispatcher now honors this switch; true pins our measured behavior,
  # false is the off-arm for the code-aware A/B. Upstream default stays false.
  --code-aware true
  --savings-profile balanced
  --mode token
  # 3 since 2026-11-30, upstream a3afd43e (was 2). Inert while
  # --output-shaper is off.
  --verbosity-level 3

  # Kompress (lossy ML prose compression)
  # OFF. The ONNX model IS on disk
  # (~/.cache/huggingface/.../kompress-int8-wo.onnx) so this is available,
  # not theoretical. Untried: lossy compression sits close to instructions,
  # and the live zone is the least valuable place to compress
  # Wired 2026-09-28: --disable-kompress overrides --enable-kompress, so the
  # kompress A/B has to flip both. The per-provider switches only turn it off.
  # --disable-kompress-fallback and --force-kompress-all are still no-ops.
  --enable-kompress false
  --disable-kompress true
  --disable-kompress-fallback true
  --disable-kompress-anthropic false
  --disable-kompress-openai false
  --force-kompress-all false

  # Images
  # resizes oversized images to 1.15MP before forwarding. Reported itself
  # enabled for months while doing nothing (no call site, no nested walk,
  # and a phantom 1.15MP billing cap) — fixed 2026-08-17. Worth 2,652 tok on
  # the 11% of bodies carrying images, 0.15% of the average prompt
  --image-optimize true

  # Context editing — the whole feature is reverted, see the block above.
  # This tuned nothing on its own; it only ever applied once --context-edit was
  # on, and it is left commented so the file does not read as if it were live.
  # --context-edit-min-messages 40

  # Offload
  # 7 days; the gate's own staleness window is 24h
  --ctx-offload-ttl-seconds 604800

  # OFF (default). Seeds a newborn session's offload gate from the same
  # conversation's prior session, so a model switch (or resume) converts
  # known frozen blocks on first sight instead of stalling Deferred until
  # a boundary. Same-credential + same-opener donors only; live sessions
  # are never merged into. The win is context bytes on the new lineage,
  # not cache hits (a model switch starts a cold lineage regardless).
  # Canary: HEADROOM_PROXY_CTX_OFFLOAD_CROSS_SESSION_SEED=true, then watch
  # `offload_gate_session_seeded` vs `ctx_offload_accounting{deferred}`
  # on the first turn after a model switch.
  # --ctx-offload-cross-session-seed true

  # Protection knobs — all off, all untried
  --protect-recent 0
  --protect-analysis-context false
  # 'hold fresh reads out of prefix cache' — do not pay a cache write for
  # content that may never be read again. Real cache economics, never
  # measured
  --read-lifecycle false
  # see --read-lifecycle
  --read-maturation false

  # CCR
  --ccr-context-tracking true
  --ccr-handle-responses true
  --ccr-inject-marker true
  --ccr-inject-tool true
  # Raised 3 -> 6 on 2026-09-01. Over the log since 2026-08-30: 250 turns
  # ran continuation rounds, 16 of them used all three, and 8 hit the cap
  # with calls still outstanding — the turn then answers without the lookup
  # it asked for. Upstream default is 8; 6 keeps a ceiling on a runaway
  # loop while clearing the observed traffic. Costs nothing on the 233
  # turns that finish in one or two rounds.
  --ccr-max-retrieval-rounds 6
  # The first hidden retrieval round keeps the cache marker on the client's last
  # block. Relocated onto the hidden tool result, it wrote 8-22k tokens per CCR
  # turn that the next client turn never reads: 9 of 9 aftershock recaches
  # (2026-09-29 13:22-13:59, 39.8k tokens) read the terminal round's read and
  # none of its write. See docs/notes/ideas/ccr-continuation-cache-boundary.md.
  --ccr-keep-client-boundary-rounds 1
  # The same for the memory-tool continuation, which the line above does not
  # cover: 15 of 16 aftershock recaches from 2026-09-30 to 10-02 (112.6k
  # tokens) followed a hidden memory round, not a CCR one.
  --memory-keep-client-boundary-rounds 1

  # Transport and retry
  --retry true
  --retry-max-attempts 3
  --retry-base-delay-ms 1000
  --retry-max-delay-ms 30000
  # Max concurrent Zen sends. 2026-09-14: 40 parallel Zen 429s/hour and a
  # 7-wide subagent burst that truncated every turn the same millisecond.
  # Past the cap turns wait (bounded by --retry-max-delay-ms) instead of
  # firing into a shedding upstream. 0 disables.
  --retry-zen-max-inflight 10
  --upstream-timeout 600s
  --upstream-connect-timeout 10s
  # Idle keepalive pool TTL. Short for rotation safety: a VPN exit change
  # RSTs in-flight TCP and strands pooled sockets as corpses, and every turn
  # served from a corpse fails. 25s bounds the corpse window (vs 90s
  # default) at the price of more TLS handshakes; in-flight turns are
  # covered by the stream hold + finisher, and the watcher drains before
  # rotating, so this only prices the stragglers.
  --pool-idle-timeout 25s
  # Single-attempt bound for a routed spinner sidecar (see --sidecar-model
  # above). No retry by design: on timeout the sidecar falls back to Haiku.
  # 15s is 3x the measured ~5s Zen answer for a minimal-effort summary.
  --sidecar-route-timeout 15s
  # Same-head stampede gate (off by default; on here to measure). A fan-out
  # of subagents sent in one instant shares one system prompt and tool
  # roster; Anthropic makes that head readable only once the first response
  # begins, so each follower would pay write price for it. Followers wait
  # for the leader's first byte, at most the cap, then go regardless. The
  # 2026-09-14/15 logs showed zero such followers among 31 cold writes
  # (46% fingerprint coverage), so watch `stampede_follower_released`:
  # none after a week means delete these two lines.
  --cache-stampede-gate true
  --cache-stampede-wait-cap 10s
  # Matches --upstream-timeout: a turn the proxy would let run is let finish.
  # The port closes on SIGTERM and restart-headroom.sh starts the next proxy
  # at once, so this only bounds how long the old process lingers. At 30s it
  # cut 2 of 3 restarts on 2026-09-28 short with streams still open.
  # Side-by-side is safe: SQLite stores wait on locks, the savings ledger and
  # handoff journal take flock, and proxy_savings.json is handed over (see
  # SavingsTracker::begin_handoff).
  --graceful-shutdown-timeout 600s
  --max-body-bytes 100MB
  --anthropic-pre-upstream-concurrency 1000
  --rewrite-host true
  --strip-internal-headers enabled

  # Ops and policy
  --log-level info
  --rollout-channel stable
  --unsafe-allow-unstable-features false
  --auth-mode-policy-enforcement enabled
  --beta-header-sticky enabled
  --cost-tracking true
  --budget-period daily
  --offline false
  --stateless false
  --enable-batch-api false
  --enable-conversations-passthrough true
  --enable-responses-streaming true

  # Left implicit on purpose, not overlooked:
  #
  #   --accuracy-guard ""        passing an empty string is not reliably the
  #   --disable-features ""      same as omitting the flag, and these four take
  #   --features ""              a list where "" is the absence of one. Writing
  #   --protect-tool-results ""  them out risks changing behaviour to document it.
  #
  #   --bedrock-region us-east-1                 not on our path; we talk to
  #   --bedrock-validate-eventstream-crc true    api.anthropic.com. Spelling
  #   --enable-bedrock-native (unset: off)       these out would imply they
  #   --enable-vertex-native false               matter here. Both native
  #   --vertex-allow-non-google-upstream false   routes sign with this host's
  #   --vertex-region us-central1                cloud credentials; leave off.
  #   --vertex-adc-scope https://www.googleapis.com/auth/cloud-platform
)

# Grok on the Cursor subscription, one alias per effort level. Off
# unless HEADROOM_CURSOR_ROUTES=1 is set when the proxy starts. The `grok` agents
# do not need these: they run the Grok Build CLI.
# No key anywhere — the `cursor:` form runs the cursor-agent CLI, which
# authenticates itself off the subscription, so these never touch the
# --codex-auth-file above.
#
# The alias has to start with `claude` or Claude Code's model discovery will
# not list it. `cursor-agent models | grep grok` shows the rest: -medium, the
# 4.5 line, and a `-fast` variant of each.
#
# `claude-grok-4.6` takes its tier from /effort: {effort} is replaced per
# request with the level the client asked for. Pick this one interactively.
if [ "${HEADROOM_CURSOR_ROUTES:-0}" = 1 ]; then
  HEADROOM_FLAGS+=(
    --extra-model-route "claude-grok-4.6=cursor:cursor-grok-4.6-{effort}"
    --extra-model-route claude-grok-4.6-xhigh=cursor:cursor-grok-4.6-xhigh
    --extra-model-route claude-grok-4.6-high=cursor:cursor-grok-4.6-high
    --extra-model-route claude-grok-4.6-low=cursor:cursor-grok-4.6-low
  )
fi
