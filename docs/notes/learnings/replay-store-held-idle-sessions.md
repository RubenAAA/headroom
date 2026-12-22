# Learning: the replay store kept every idle session resident

- **Source:** brief from the statarb lead, 2026-12-19; live proxy
  `resource_heartbeat` lines in `~/headroom-proxy.log`; soaks with
  `scripts/memory-soak/` on a second instance.
- **Live:** after 1 day 6 h the proxy on :8787 held 1.3 GB resident plus
  3.7 GB swapped, high-water mark 3.5 GB. Its heartbeat shows RSS
  climbing from 395 MB to 3,265 MB in about three hours of heavy use on
  2026-12-18; most of that was later swapped out, not freed.
- **Cause:** `SessionReplayStore` (`cache_stabilization/prefix_replay/store.rs`)
  keeps each session's history twice, client and forwarded copies, as
  `serde_json::Value` trees, plus up to 128 alternate streams. A tracker idle
  past the one-hour session TTL is never read again, but nothing removed it:
  only a new turn on the same key, or LRU pressure at 1,000 sessions. Parked
  turns that never complete (upstream 4xx, client hang-up) sat in a
  4,096-slot LRU the same way.
- **Not the cause:** the `headroom_retrieve` (CCR) store is SQLite-backed.
  The response cache, request log and usage observer hold small, bounded
  records.
- **Attribution** (300 sessions of real prefixes, 2026-12-19): idle RSS
  829 MB with replay on, 384 MB with it off. Between 50 and 300 sessions,
  replay-on grew about 1 MB per session and replay-off about 0.1 MB.
  The store's own estimate (`/debug/memory`) undercounts real RSS by about
  1.5x, the share taken by allocator rounding.
- **Fix:** `--memory-release-interval` (60 s) runs `release_idle`. It hollows
  trackers idle past `--replay-session-ttl` (1 h), drops parked turns older
  than that, drops live trackers over `--replay-memory-cap-mb` (1024) only
  when their disk copy is current, and sweeps stale prefix files. After a
  pass that frees anything it asks mimalloc to purge. That happens on the
  sweep thread, then on each worker as it next parks, because a block freed
  on another thread goes back to the heap that allocated it. On 300
  sessions the sweep took RSS from 823 to 620 MB with the sweep-thread
  purge alone, and to 586 MB with the worker purges.
- **Soak** (`scripts/memory-soak/`, 2026-12-19): each wave is 300 new
  sessions (174 commit a tracker), then 90 s idle; the fix runs with a 60 s
  TTL and a 15 s interval. Idle RSS at the end of each wave:

| after | base (`main` 800dcadde) | fix |
|---|---|---|
| wave 1 | 843 MB | 617 MB |
| wave 2 | 1,182 MB | 680 MB |
| wave 3 | 1,551 MB | 700 MB |

  Base gains about 350 MB a wave and keeps it. The fix ends each wave with
  the store at 0 bytes. What stays (~600 MB) is the working set plus
  allocator retention. It crept 601 to 744 MB over six waves (1,000 sessions), about
  0.15 MB per new session, which matches the other per-session LRUs filling
  toward their 1,000-entry caps.
