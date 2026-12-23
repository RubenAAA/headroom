# Upstream triage: `3a9f05c40` → `28b03933c` (2 commits)

Fetched 2026-12-23 from `upstream/main`. Classes as in
[`upstream-triage-9cc1fe63b-3a9f05c40.md`](upstream-triage-9cc1fe63b-3a9f05c40.md):
PORT, ALREADY-THERE, N/A. Python paths map to `upstream-python/headroom/`.

Totals: **both commits are Python-only upstream; nothing to port to Rust.**

Mirror: `upstream-python/` synced to `28b03933c` in `fb127399c`, keeping its
top-level layout and refreshing every mirrored path from upstream.

Ports verified on `main`:
`cargo test -p headroom-core --lib` 2587 passed, `cargo test -p
headroom-proxy --lib` 3132 passed (one flaky failure in an earlier run, green
on re-run), `cargo build --release -p headroom-proxy` clean.

Model-release check: nothing in this range adds a Claude model.

## Rust from upstream

N/A (no Rust counterpart):

- **`28b03933c` (#5388) litellm 1.114.2 security pin.** A Python dependency
  change (`pyproject.toml`, `uv.lock`, a litellm test); the Rust proxy does
  not use litellm. The mirror carries it.
- **`15ab0a982` (#5310) HTTP CCR retrieval through gateways.** Owner-scoped
  retrieval for a trusted gateway: `x-headroom-user-id` is hashed into an
  owner, handles are HMACs over owner plus content (`ccr_http.py`), the hint
  becomes `GET <base>/v1/ccr/<handle>` with gateway authentication, and
  `GET /v1/ccr/{handle}` serves it under gateway auth. Rust has no
  file-based CCR retrieval and no gateway extension surface for it: our
  retrieval is the in-band `headroom_retrieve` tool
  (`handlers/retrieve.rs`, `proxy/ccr_response.rs`). Take this commit as the
  reference if multi-tenant HTTP retrieval ever joins the Rust design.
