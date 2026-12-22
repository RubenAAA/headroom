# Learnings

One file per durable finding, extracted from the working notes. Each names
its evidence window and the source doc — refuted hypotheses stay (they stop
retests), with status in the file.

Measurement-led files (`recache-*`, `savings-*`, `proxy-*`) scope every
number to its window; do not quote across windows.

The list below is a curated shortlist, not the whole directory: every `.md`
file here is a finding, with its own title, claim and evidence window.

- [`auto-mode-verdict-lost-on-held-memory-turn.md`](auto-mode-verdict-lost-on-held-memory-turn.md):
  a turn mixing a proxy memory call with a client call lost auto mode's
  `safeguard_results` when the stream was rebuilt, so Claude Code fell back
  to its own classifier. Fixed 2026-12-20.
- [`replay-store-held-idle-sessions.md`](replay-store-held-idle-sessions.md):
  idle prefix-replay trackers and never-completed parked turns stayed
  resident until LRU pressure; 1.3 GB + 3.7 GB swap after a day. Now
  released on a timer, with a per-thread mimalloc purge.
- [`zen-free-tier-refuses-proxy.md`](zen-free-tier-refuses-proxy.md):
  Zen answered every routed request for a week with `FreeUsageLimitError`;
  the unbounded 429 hold parked 881 turns and none recovered. Router and
  hold off since 2026-11-06.
- [`subscription-meter-weights.md`](subscription-meter-weights.md): the
  subscription meter, fitted per token class: output 39% of use, cache
  reads 33%, 1h writes 27%, fresh input 1%; forced 1h TTL rechecked.
- [`subscription-quota-forecast.md`](subscription-quota-forecast.md): 5h and
  7d percentages have different bucket sizes; combine typical-time and
  current-rate estimates into one point, and keep reset windows identifiable.
- [`sqlite-copy-needs-backup-api.md`](sqlite-copy-needs-backup-api.md):
  a file copy of a live WAL-mode DB without its `-wal` reads as malformed;
  copy with the backup API.
- [`trailing-text-after-tool-use-is-prefill.md`](trailing-text-after-tool-use-is-prefill.md):
  with server tool blocks in a turn, text after a `tool_use` draws a
  "prefill" 400 on replay; the CCR splice put answers there and stranded
  memory continuations.
- [`small-search-compression-pays.md`](small-search-compression-pays.md):
  compressing tool output pays at every size down to the 512-byte floor and
  shows no re-run jump there; path-only `grep -l` lists are the soft spot.
- [`quality-replay-judged-august-flags.md`](quality-replay-judged-august-flags.md):
  the 8% replay win rate came from August's 2,000-byte offload cutting the
  newest output; re-forwarded through today's proxy it is 33% ±20%, with no
  truncation re-reads.
- [`offload-loses-at-2000-bytes.md`](offload-loses-at-2000-bytes.md): at a
  2,000-byte floor, retrievals and re-reads cost more than offload saves;
  two thirds of retrievals repeat one from an earlier turn.
- [`device-wide-rotation-resets-routed-streams.md`](device-wide-rotation-resets-routed-streams.md):
  Spark/Codex "dropped mid-response" turns were VPN rotations resetting a
  pool-less proxy's streams, not provider load shedding.
- [`zen-retry-after-guidance.md`](zen-retry-after-guidance.md): use bounded
  provider guidance, but preserve the measured guard against Zen's stale,
  oversized Retry-After value.
- [`zen-fresh-opencode-session.md`](zen-fresh-opencode-session.md): a
  never-logged-in OpenCode install mints a session Zen's free tier accepts
  (200; a made-up id 403s), so Spark needs the CLI but no account.
- [`zen-anonymous-free-403-2026-10-14.md`](zen-anonymous-free-403-2026-10-14.md):
  OpenCode's server refused the anonymous route, stock clients included,
  from 2026-10-14 to 10-15. Outside outages the gate refuses some request
  shapes; `zen_gate_probe` in the log tells which case a 403 is.
- [`egress-rotation-handoff.md`](egress-rotation-handoff.md): close the
  per-lane admission race before dropping old SOCKS tunnels; reactive lane
  rotations must not postpone the pool-wide timed pass.
- [`nord-socks-connect-reply.md`](nord-socks-connect-reply.md): normalize the
  upstream SOCKS CONNECT bound address for strict local clients; the live
  trigger still needs post-fix verification.
- [`nord-socks-one-way-idle-timeout.md`](nord-socks-one-way-idle-timeout.md):
  a per-direction read timeout can close an otherwise active SSE tunnel; use
  a shared bidirectional idle deadline instead.
- [`nord-socks-acceptance-flaps.md`](nord-socks-acceptance-flaps.md): the
  SOCKS servers that accept the account change every ~10 minutes and Nord
  says nothing about why; keep the list live and re-rotate lanes by probe.
- [`proton-free-wireproxy-lane.md`](proton-free-wireproxy-lane.md): Proton's
  free plan adds one lane, not a pool (one connection, no SOCKS service);
  `wireproxy` serves it as loopback SOCKS without touching routes.
- [`spark-side-requests-look-like-cache-breaks.md`](spark-side-requests-look-like-cache-breaks.md):
  Claude Code's spinner request shares a session key with real turns, so
  comparing with the last turn alone logged false prefix breaks; compare with
  the last four.
- [`spark-stream-drops-and-503s-2026-09-30.md`](spark-stream-drops-and-503s-2026-09-30.md):
  TapBuy fleet kills sorted by cause: 503s fixed by lane failover, mid-stream
  drops are peer closes (10 of 19 near proxy restarts), malformed CCR hashes
  now fall back to keyword search.
- [`statusline-truncated-is-the-spinner.md`](statusline-truncated-is-the-spinner.md):
  `[truncated: ...]` on an agent's status line was the spinner sidecar's
  stream timing out, not the agent; join a drop to its request before
  naming the component.
- [`zen-free-limit-is-per-exit-daily.md`](zen-free-limit-is-per-exit-daily.md):
  Zen's free-tier 429 follows the exit IP and resets at 00:00 UTC; a fresh exit
  carried about 150 requests; Nord rejects most logins; rotation is budgeted,
  backed off and probed against Zen.
- [retrieval-after-resolver-budget.md](retrieval-after-resolver-budget.md):
  the last memory continuation can ask for CCR after the bounded resolver loop
  has already run CCR; the proxy now splices that retrieval locally, and the
  Claude subagent hook reads its own transcript to continue.
