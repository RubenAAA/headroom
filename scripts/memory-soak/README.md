# Memory soak

Starts a second `headroom-proxy` on `:8797`, with the live flag set and a
throwaway `HOME`, in front of a fake Anthropic upstream on `:8811`. It drives
waves of multi-turn sessions built from real replay-store prefixes, then logs
RSS while the proxy idles. `GET /debug/memory` is saved after each wave.

```bash
mkdir -p /tmp/hr-soak && chmod 700 /tmp/hr-soak
cp -r ~/.local/state/headroom/replay-prefixes /tmp/hr-soak/snapshots   # verbatim conversations: keep 0700
cargo build --profile ci -p headroom-proxy --bin headroom-proxy        # leaves target/release alone
cp target/ci/headroom-proxy /tmp/hr-soak/headroom-proxy-fix
WAVES=3 scripts/memory-soak/soak.sh fix /tmp/hr-soak/headroom-proxy-fix 90 300 3 \
  --replay-session-ttl 60s --memory-release-interval 15s
cat /tmp/hr-soak/run-fix/rss.txt
```

Build with `--profile ci` so `target/release`, which `restart-headroom.sh`
installs, keeps the binary that is live. Run one soak at a time: both use
the same ports.

Results from 2026-12-19 are in
`docs/notes/learnings/replay-store-held-idle-sessions.md`.
