# contrib

Everything here runs on your machine, not inside the proxy.
[`install.sh`](../install.sh) installs it: it copies these files into
`~/.local/bin`, `~/.claude`, or `$HOME`, or symlinks them with `--link` so
editing the checkout edits the live setup. Installed scripts also read files
here at runtime (the statusline chain, the ticket worker), so a moved checkout
breaks them. Nothing here is compiled, and nothing here is on the request
path.

## Starting and running the proxy

| File | Installed as | What it does |
| --- | --- | --- |
| `claude-launcher` | `~/.local/bin/claude-launcher`, `cclaude` | Starts/reuses the proxy on the configured lane, sets `ANTHROPIC_BASE_URL`, execs `claude`. Handles several profiles and an optional local Qwen. Started in a Headroom checkout or worktree, it points `CARGO_TARGET_DIR` at the main checkout's `target/` and runs the daily target GC. |
| `claude-observer` | `~/.local/bin/` | `claude-work` with the background observer attached, on its own proxy (8788). Also turns on `--fleet-from-claude-headers` and the log-only fleet monitor there. Starts `observer-bridge` when it is down. |
| `observer-bridge` | `~/.local/bin/` | Loopback Chat Completions server on 8790 that answers the observer's checks with a headless `claude -p` on Haiku, straight to Anthropic with prompt caching off. Needs `python3`. |
| `opencode-launcher` | `~/.local/bin/opencode-launcher`, `oopencode`, `oopencode-work` | The `cclaude` equivalent for opencode: starts/reuses the proxy on the configured lane, points OpenCode's native `anthropic`/`openai` providers and a `headroom` provider at it via `OPENCODE_CONFIG_CONTENT`, adds `--standalone` on OpenCode 2.x (without it the injected config is ignored), execs `opencode`. Both profiles route by default; `--no-context` opts out, and `oopencode-work` adds `--auto`. `HEADROOM_OPENCODE_MODELS` declares `headroom/*` model ids (`id[=name[=context[=output]]]`) and `HEADROOM_OPENCODE_PLUGIN` loads an OpenCode transport plugin. |
| `restart-headroom.sh` | `~/.local/bin/` | Restarts the proxy onto a freshly built binary and rolls back if it fails to come up. Detached, so killing the proxy does not kill the restart. |
| `update-headroom.sh` | `~/.local/bin/` | Pulls the checkout, reinstalls in the last install's mode, restarts the proxy. Run after `git pull`, or instead of it. |
| `concurrency-report.sh` | `~/.local/bin/` | Verdict on the 2026-09-15 concurrency fixes from the proxy log: sidecar 404 fallbacks, Zen slot timeouts, proxy-side stalls, and whether `--cache-stampede-gate` held any follower that then read cache. Run after a day of use; it says when to drop the gate flag. |
| `headroom-flags.sh` | `~/.headroom-flags.sh` | The flag array both starters read. An existing file is never overwritten, so tuning survives a re-install. |
| `headroom-zen-pool.env.example` | not installed | Shape of `~/.headroom-zen-pool.env`, the Zen egress pool `claude-launcher` and `restart-headroom.sh` source. Generate the real file with `egress-relay env`; see [Egress relay pool](#egress-relay-pool). |
| `zen-rotate-watch.sh` | `~/.local/bin/` | Watches Zen/Spark rate limits; rotates a device-wide VPN in legacy mode or configured egresses individually in pool mode. Not started by the installer. |
| `egress-relay` | `~/.local/bin/` | Rust helper binary for the optional local SOCKS5 relay pool: eight verified Nord lanes (ten when all preferred exits pass) plus one Proton lane over `wireproxy` when Proton WireGuard configs are set up. Rotates a lane to an unused endpoint when a spare is available. Called `nord-socks-egress` before the Proton lane; `install.sh` leaves that name as a symlink. |
| `wireproxy` | `~/.local/bin/` | Third-party, pinned to 1.1.3 and checksum-verified by `install.sh`: userspace WireGuard served as a loopback SOCKS5 port. The relay starts it for the Proton lane; nothing else uses it. |
| `headroom-rss-sample` | `~/.local/bin/` | Samples the proxy's RSS once a minute into `~/headroom-rss.log`, so a leak over a long session is visible. |
| `spark-budget.sh` | `~/.local/bin/` | Pre-fan-out lane budget check for Spark sessions: prints the live `lane_count`, or with a count argument exits 1 when the plan is over budget. One when the relay is unreachable (every request then leaves from this machine's one address). |
| `reconcile_books.py` | not installed | Checks the proxy's token books against a number it did not compute (the Anthropic usage API, or a console export). Run by hand. |

The review and ticket offload workers can be configured to send session data
to a loopback model API with `OFFLOAD_MODEL_TRANSPORT=local-direct`, bypassing
Headroom's provider route and external-data consent setting. Use a server and
model that run locally and do not forward requests upstream. Setup examples for
llama.cpp/Qwen and Anthropic-compatible local servers are in the
[offload worker guide](offload-workers/README.md#model-data-handling).

## Separate upstream egress lanes

For providers that permit separate egress sessions, each Headroom process can
use its own provider-only HTTP or SOCKS5 proxy and local listener. This does
not create VPN sessions; provision distinct egress proxy endpoints with the
provider/VPN service, then configure one lane per endpoint. Claude and
OpenCode launchers both honor:

- `HEADROOM_PROXY_LISTEN` — local bind address (default `127.0.0.1:8787`).
- `HEADROOM_PROXY_URL` — client-facing base URL (default follows the listener
  port on `127.0.0.1`).
- `HEADROOM_PROXY_LOG` — log file (defaults to `headroom-proxy.log` on port
  8787, otherwise `headroom-proxy-<port>.log`).
- `HEADROOM_HTTP_PROXY` — provider-only upstream proxy URL; `socks5h://` is
  supported, including service credentials in the URL.
- `HEADROOM_ZEN_HTTP_PROXY_POOL` — newline-separated proxy URLs used only for
  Muse Spark/OpenCode Zen requests; Claude and Codex never use this pool.
- `HEADROOM_ZEN_EGRESS_ROTATE_COMMAND` — executable called by the watcher with
  `<opaque-egress-id> <rate-limit|proactive|manual>`. Required for automatic
  per-egress rotations; it must map each ID to an independently managed VPN
  session and return nonzero if rotation fails.
- `HEADROOM_ZEN_EGRESS_ROTATE_TIMEOUT` — per-callback timeout in seconds
  (default `600`).
- `HEADROOM_DISABLE_ZEN_ROTATE_WATCH=1` — prevents either launcher from
  starting the legacy watcher, which can rotate the shared device-wide VPN
  route. The launcher starts the watcher in per-egress mode for a Zen pool
  only when `HEADROOM_ZEN_EGRESS_ROTATE_COMMAND` is executable; a general
  `HEADROOM_HTTP_PROXY` still suppresses watcher startup. If a watcher is
  already running, stop/restart it in the desired mode before starting lanes;
  the launcher does not terminate an existing watcher.

Example for an OpenCode lane (use the equivalent `cclaude --context` for
Claude Code):

```bash
HEADROOM_PROXY_LISTEN=127.0.0.1:8788 \
HEADROOM_PROXY_URL=http://127.0.0.1:8788 \
HEADROOM_HTTP_PROXY="$MUSE_EGRESS_A_SOCKS_URL" \
HEADROOM_DISABLE_ZEN_ROTATE_WATCH=1 \
oopencode --context
```

Use another listener and a different SOCKS5 endpoint for each distinct
egress. Keep an in-progress model session on one listener: session/cache
stabilization state is process-local too. Sessions intended to share one
egress should use the same listener so they also share that process's
rate-limit retry state. Don't start multiple proxy processes against the same
egress just to get more terminals: their retry state is process-local. SOCKS5
proxy credentials are secrets; keep them in a local secret store or a
permission-restricted file, export them through `HEADROOM_HTTP_PROXY` or
`HEADROOM_ZEN_HTTP_PROXY_POOL`, and never put them in the repo, command-line
arguments, or logs. Headroom consumes and removes these environment variables
before starting its runtime, and both launchers remove them before running the
client.
Verify that the endpoints actually produce
different public egresses before assigning production sessions. The legacy
watcher is device-wide, so inspect for and stop an already-running instance
with `pgrep -af zen-rotate-watch` / `pkill -f zen-rotate-watch` before using
separate lanes. The pool adds no global concurrency cap: existing Zen in-flight
caps and 429 retry holds are isolated per egress, with hold probes following a
usable `Retry-After` within the configured cap and otherwise using exponential
backoff with jitter.

For Muse Spark/OpenCode Zen, set `HEADROOM_ZEN_HTTP_PROXY_POOL` to one distinct
HTTP or SOCKS5 egress URL per line before starting the proxy. Only Zen-routed
requests use this pool; the default Claude route and routed Codex/OpenAI calls
keep their existing transport. Each new Zen stream lane is assigned to the
next egress and remains sticky there. A fan-out of 10 distinct lanes uses 10
egresses when 10 are configured; additional lanes cycle and share. Claude Code
sibling lanes are derived from conversation identity and system prompt, so
distinct agent streams are distributed without client changes. If two streams
have identical identity and system prompt, the proxy cannot distinguish them
and they share an egress. Affinity is process-local and resets on proxy restart.
`HEADROOM_HTTP_PROXY` remains the existing general provider-proxy option when
no Zen pool is configured.

The pool is VPN-vendor agnostic: any VPN setup that exposes a distinct HTTP or
SOCKS5 endpoint per session can feed it. In pool mode, the watcher sends only
the rate-limited egress ID to `HEADROOM_ZEN_EGRESS_ROTATE_COMMAND`; on a
scheduled tick it enumerates the proxy's configured pool and invokes the
command once for every egress. The executable owns the VPN-specific action and
must map each opaque ID to the correct independent session. It receives no
proxy URL or credentials. Before each callback the watcher drains only that
egress, using its count in `/debug/inflight`'s `egress_in_flight` (turns
parked on a 429 are left out); other egresses keep streaming. Scheduled
rotations go one egress at a time, and a busy egress defers alone rather than
holding up the rest. The callback's stdout/stderr are discarded; it should
log diagnostics to its own permission-restricted file, verify the new egress,
and return nonzero on failure. Its default timeout is ten minutes.

The existing built-in NordVPN, Mullvad, ExpressVPN, ProtonVPN, Surfshark, PIA,
Tailscale, WireGuard, and OpenVPN commands still control one device-wide route.
They do not create or rotate independent sessions for a pool. The generic hook
can call an adapter for any of them, but each adapter needs a way to control
separate sessions; a single global `nordvpn connect` command is not sufficient.
A Tor SOCKS5 endpoint is protocol-compatible, but this only establishes
transport support—not that OpenCode Zen accepts Tor exits. Tor is not selected
automatically.

Put both variables in `~/.headroom-zen-pool.env` (mode `0600`) rather than
exporting them from a shell: `claude-launcher` and `restart-headroom.sh` source
that file themselves, so a proxy started from a shell without the exports
still gets the pool. `headroom-zen-pool.env.example` shows the shape. With
`egress-relay`, generate the file instead (next section). For another
relay, write it by hand and keep the credentials out of shell history:

```bash
cp contrib/headroom-zen-pool.env.example ~/.headroom-zen-pool.env
chmod 600 ~/.headroom-zen-pool.env
$EDITOR ~/.headroom-zen-pool.env    # your URLs and rotate command
restart-headroom.sh
```

The executable receives one opaque ID and a reason per invocation;
`rate-limit` rotates only the egress that got the 429, while `proactive` and
manual `--rotate-now` rotate all configured pool entries. The watcher skips
scheduled rotations if it cannot enumerate the pool and never falls back to
changing the device-wide route in pool mode. Without an executable, the pool
still routes requests but automatic rotations are disabled and the launcher
prints a warning.

After a candidate Nord exit is verified, Headroom briefly marks only that
egress as rotating. New requests assigned to it fail fast with a retryable
503; they are never queued, and other egresses remain available. Requests
already using it drain before the relay switches endpoint and closes its old
tunnels. Candidate probing itself does not interrupt the current lane. A timed
pool rotation remains scheduled even when individual lanes are rotating
reactively for 429s.

### Egress relay pool

The Rust `egress-relay` binary turns VPN egresses into loopback SOCKS5 lanes
for Headroom's per-egress rotation hook. Each provider is optional; the relay
runs the lanes of whichever are set up and refuses to start with none.
Each lane port also takes HTTP `CONNECT`. The proxy's Zen gate probe needs
this: the OpenCode CLI runs on Bun, whose fetch refuses SOCKS proxies.

- **Nord** (eight or ten lanes): Nord's remote SOCKS5 service, which needs a
  paid NordVPN plan. It takes the plan's service credentials, not your login:
  in Nord Account, open NordVPN, then manual setup, and copy the service
  username and password. The relay reads them from
  `~/.config/headroom/nord-socks-credentials.json` (or the path in
  `HEADROOM_NORD_SOCKS_CREDENTIALS_FILE`) as two lines, not JSON, whatever
  the file name says:

  ```text
  USERNAME=<service username>
  PASSWORD=<service password>
  ```

  Any other shape fails with "expected exactly one USERNAME= and PASSWORD=
  line". Write it with an editor rather than `echo`, so the password stays
  out of shell history. Keep the file `0600` and its parent directory `0700`
  (`chmod 700 ~/.config/headroom`, `chmod 600` on the file). Credentials are
  not placed in the process command line, exported Headroom pool, or relay
  logs. Details below.
- **Proton** (one lane): see [Proton lane](#proton-lane).

Lanes are numbered from `HEADROOM_EGRESS_RELAY_BASE_PORT` (default 18600):
Nord's first, then Proton's. State, the control socket and the private relay
log live in `~/.local/state/headroom/egress-relay` (or
`HEADROOM_EGRESS_RELAY_STATE_DIR`). `HEADROOM_EGRESS_RELAY_TRACE=1` logs SOCKS
handshake stages.

Commands (`egress-relay --help` lists them too). `start`, `env`, `pool` and
`test` start the relay first if it is down:

- `env`: print the shell exports for `~/.headroom-zen-pool.env`.
- `start`: print one ready line and nothing for the shell.
- `pool`: print the loopback SOCKS URLs, one per line.
- `status`: the lanes as JSON: provider, host, exit fingerprint, connects,
  failures.
- `test`: probe every lane; prints exit fingerprints, never addresses.
- `rotate <egress-id> <rate-limit|proactive|manual|heal>`: drain one lane and
  move it to a new endpoint. The watcher calls this.
- `stop`: stop the relay and its `wireproxy`. Streams on it are cut.

Once, from any shell, after existing proxy requests have drained:

```bash
(umask 077; ~/.local/bin/egress-relay env > ~/.headroom-zen-pool.env)
restart-headroom.sh    # replaces a device-wide watcher with a per-egress one
cclaude --context
```

Nothing starts the relay at boot. After a reboot the file still names its
loopback ports, but nothing listens on them and every Zen request fails with a
503. `claude-launcher --context` checks for this: when the relay is down and
this launch starts the proxy, it reruns `env` into the file; when a proxy is
already up, it runs `egress-relay start` and leaves the file alone, since
the running proxy keeps the pool it started with. `restart-headroom.sh` reruns
`env` into the file on every restart. It starts the relay if it is down and
never restarts a running one, so the file always matches the lanes the relay
has. After `egress-relay stop`, a restart is all it takes.

The `env` command starts the local relay daemon and prints exports for one
loopback SOCKS URL per verified lane plus the per-egress rotator path. `claude-launcher` and
`restart-headroom.sh` both source `~/.headroom-zen-pool.env`
(`HEADROOM_ZEN_POOL_ENV` overrides the path). The file takes precedence over
whatever the shell exports, and they skip it unless it belongs to you with
mode `0600`. With the pool loaded, `restart-headroom.sh` swaps a device-wide
watcher for a per-egress one. Without the pool and with the relay up, it
prints a warning: Zen then shares the device-wide route, and each Zen 429
rotates the VPN under every Codex and Spark stream.
The relay uses exact server IDs from
Nord's [live SOCKS server catalog](https://api.nordvpn.com/v1/servers?filters%5Bservers_technologies%5D%5Bidentifier%5D=socks&limit=0)
(not region-level aliases), pins each lane to
the server address resolved at assignment time, and probes the public exit IP
before publishing the pool. It tests the preferred ten lane candidates first;
if fewer than eight distinct exits verify, it checks spare server IDs only
until the eight-lane minimum is recovered. It starts with all ten only when all
ten preferred exits verify; if one or more fail, it uses exactly eight of the
verified exits. It fails closed below eight. Remaining spare server IDs are
kept as rotation candidates and probed on demand; each is refused if its exit
matches any active lane or the lane being replaced.
With no verified spare endpoint,
a lane rotation fails rather than sharing another lane's exit. An older
running relay with fewer than eight lanes is
not replaced automatically, to avoid killing in-flight sessions: drain its
users, run `egress-relay stop`, then start it again. Run
`egress-relay status` to see endpoint assignments and each lane's provider,
`egress-relay test` to check egresses (it prints hashes, not IP
addresses), or `egress-relay stop` to stop the relay.

Headroom reads the pool only when its proxy process starts. The Claude and
OpenCode launchers compare the configured opaque egress IDs with the live
proxy inventory and stop with restart guidance if they differ. If a proxy is
already running without `/debug/zen-egresses`, restart it after its in-flight
requests drain before expecting the pool to take effect. Stop an old
device-wide `zen-rotate-watch.sh` before enabling this pool; the launcher will
not kill or replace a watcher another session started. Nord currently permits
up to ten simultaneous device sessions per account and up to five on one
server. Ten SOCKS lanes therefore consume the full account session allowance;
an existing NordVPN app/NordLynx connection or other device sessions can make
fewer lanes available. Check the relay's `lane_count` with
`egress-relay status` and keep concurrent Spark fan-out at or below
that number. The installed Claude instructions tell Spark parents and workers
to count unfinished Spark tasks, forbid nested Spark fan-out, and continue
sequentially when all lanes are occupied. The helper never silently shares an
exit or starts with fewer than eight Nord lanes when Nord is set up.

#### Proton lane

Proton's free plan has no SOCKS5 service and allows one VPN connection per
account, so it adds one lane, not a pool. The relay runs `wireproxy`, which
holds the WireGuard session in userspace and serves it as a loopback SOCKS5
port: no TUN device, no root, and no route change, so only Zen traffic sent to
that lane goes through Proton. (tun2socks goes the other way, SOCKS into a
TUN device, and does not help here.)

Set it up once:

1. `install.sh` installs `wireproxy` and creates
   `~/.config/headroom/proton-wg/` (mode `0700`; `HEADROOM_PROTON_WG_DIR`
   overrides it).
2. At account.protonvpn.com → Downloads → WireGuard configuration, pick
   Linux and a free server, with NetShield on no filtering and port
   forwarding and Moderate NAT off. Download three to five, each for a
   different free server; every server exits from its own address.
3. Save them in that directory as `<server>.conf` (for example
   `NL-FREE-119.conf`; the stem becomes the lane's `host` in status), mode
   `0600`. When others can read the directory or a config, the relay starts
   without the Proton lane and logs why: each config holds a WireGuard
   private key.
4. Pick the lane up with `egress-relay stop && restart-headroom.sh` once Spark
   work is idle. `update-headroom.sh` reminds you when configs exist but the
   running relay has no Proton lane.

At start the relay tries the configs in name order and keeps the first whose
exit no Nord lane uses. If none comes up, it logs a warning and runs without
the lane. Rotation drains the lane first, then stops the tunnel before starting
the next config, so two sessions never overlap; if no other config yields a
new exit, it puts the old one back. A `heal` may restart the same config, since
what failed there is the tunnel, not the exit. `HEADROOM_WIREPROXY_BIN` points
at a `wireproxy` other than `~/.local/bin/wireproxy` or the one on `PATH`.

`install.sh` pins `wireproxy` 1.1.3 from
[windtf/wireproxy](https://github.com/windtf/wireproxy), the version this lane
was tested with, and checks each download against a SHA-256 taken from that
release. `update-headroom.sh` reinstalls it only when the version differs. To
move to a new release, change `_wp_ver` and the four checksums in
`install.sh`, rerun it, and check the lane with
`scripts/e2e-egress-relay-proton.sh`. The script runs its own relay on port
18700 and refuses to run while a live relay holds the Proton lane, since the
account allows one connection.

Free-server exits are shared by many users, so expect this lane to meet Zen's
rate limit sooner than a Nord lane. Most sites see it over IPv6 first.

#### Moving from `nord-socks-egress`

A relay started under the old name keeps running across an update: its state
directory is `~/.local/state/headroom/nord-socks-pool`, and `egress-relay`
still reaches it there when no new relay answers. `install.sh` replaces the
old binary with a symlink to `egress-relay`, so a pool file that names it as
its rotate command keeps working until `restart-headroom.sh` rewrites the
file. To switch without cutting streams, start the new relay on other ports,
move the proxy onto it, then stop the old one:

```bash
(umask 077; mkdir -p ~/.local/state/headroom/egress-relay)
HEADROOM_EGRESS_RELAY_BASE_PORT=18620 setsid egress-relay daemon \
  >>~/.local/state/headroom/egress-relay/relay.log 2>&1 </dev/null &
egress-relay status     # answers from the new relay once it is up
restart-headroom.sh     # drains, then restarts the proxy onto the new pool
HEADROOM_EGRESS_RELAY_STATE_DIR=~/.local/state/headroom/nord-socks-pool \
  egress-relay stop     # addresses the old relay only
```

Do not put proxy URLs or credentials in the repository, command-line
arguments, or logs. Keep the pool in a local secret store or permission-
restricted file and export it into the launcher environment. Headroom consumes
and removes the pool variable before starting its runtime, and both launchers
remove it before running the client. Verify that each endpoint actually
produces a different public egress before using it. If the legacy device-wide
watcher is already running when switching to a Zen pool, stop it and start the
watcher again through `cclaude`; otherwise it can continue rotating the shared
default route.

## Account profiles (`claude/profiles.example.toml`)

One Claude Code config dir per login, one shared setup. Copy the example to
`~/.config/headroom/profiles.toml` (or set `HEADROOM_PROFILES`) and edit it;
the installer does not, because the dirs it names differ per machine.

```bash
headroom profile setup --dry-run   # what would be created or linked
headroom profile setup             # dirs, shared links, a launcher per profile
headroom profile status            # usage per account, pool pick, folder bindings
headroom profile map work ~/code/client
```

- **Shared setup.** Every profile but the `hub` links the `shared` entries
  (settings, CLAUDE.md, agents, skills, commands, hooks, chat history) to the
  hub's dir. Logins never are. `setup` never replaces a real file or folder;
  it lists them so you can merge them into the hub first. `--relink` repoints
  symlinks that lead elsewhere.
- **Launchers.** `claude-launcher` asks `headroom profile resolve` which dir
  and default flags to use, so any launcher named in the file works. Without
  the file it keeps its built-in `cclaude` / `claude-personal` /
  `claude-work` table.
- **Folders and the pool.** The `auto_launcher` (`cclaude`) uses the nearest
  `[map]` binding; elsewhere it starts on the pool member with the most quota
  left and stays there until one of its windows reaches `threshold`. Only at
  launch: a running session never changes account, so it keeps its cache.
- **Usage** is read from `/api/oauth/usage` with each profile's stored token,
  never refreshed, at most every five minutes
  (`~/.local/state/headroom/profiles-usage.json`). The proxy's `/quota` names
  Claude accounts by the profile holding their token. `status` also shows
  Antigravity's Claude and Gemini pools, read with agy's stored login; when
  every pool member is past `threshold` and Antigravity's Claude pool is not,
  the launcher says to send subagent work to `agy-claude`.
- **Switch** (`headroom profile switch A B`) exchanges two profiles' logins
  under running sessions, holding Claude Code's own credential locks. Off
  unless `[switch] global = true`: each session re-writes its whole cached
  prompt on its next turn.

Folder mapping, the pool rules, the link layout and the lock protocol follow
[claude-swap](https://github.com/realiti4/claude-swap) (MIT); see `NOTICE`.

## Status line

`settings.json` points at `statusline-compose.sh`. Claude Code runs one command
for its status line, so the composer runs the previous user command first and
prints Headroom's status line after it. The installer saves that command in
`~/.claude/statusline-user-command`; edit that file to customize the existing
status line after installing. Re-running the installer recognizes the composer
and does not chain it again. Settings retain their other fields, including
padding and refresh interval. Existing files changed by the installer are
copied to a sibling `.bak` before the change.

The Headroom status line itself is a chain of helpers. The usage dump is also
installed to `~/.claude` so it works as a standalone statusline; the wrapper
always resolves to this checkout and runs its helpers from `contrib/`. Every
segment prints nothing when the proxy is down, so Headroom's line then reads
exactly like the usage dump on its own.

| File | Role |
| --- | --- |
| `statusline-compose.sh` | Entry point configured in `settings.json`. Runs `~/.claude/statusline-user-command`, then appends Headroom's line. |
| `statusline-with-cache.sh` | Chains the usage dump with the re-cache watchdog and the segments below. Folds `|`-separated segments onto new lines to fit the terminal width (tty, else COLUMNS, else 80), so nothing is cut. Always symlinked so it can find its helpers in the checkout. |
| `~/.claude/statusline-user-command` | Generated file containing the user's pre-existing statusline command. Edit it to customize that output; an empty file means Headroom only. |
| `statusline-usage-dump.sh` | Produces the base line — model, context, plan usage — and caches what it was handed in `/tmp/claude-usage-latest.json`. The model shows short, without the `claude-` prefix. Works alone if you point `settings.json` straight at it. |
| `statusline-cache-health.sh` | Re-cache watchdog: warns when the prompt cache is being thrown away. |
| `statusline-cache-perf.sh` | Recent cache hit rate and subscription quota forecasts. |
| `statusline-quota-forecast.py` | Renders the 5h projection and, during the final 24h, one 7d forecast from the live gauges and `unified_utilization_sample` log history. It needs three comparable local-time intervals; with five observed 5h windows, it also includes the converted current-rate estimate. |
| `statusline-codex-limits.sh` | Codex quota left. |
| `statusline-observer.sh` | Newest background-observer note, read from the proxy's `/debug/observer-notes`. Silent when the observer is off or has nothing to say. |
| `statusline-model-context.sh` | Context use of the routed model in play, read from the proxy's `/model-context` (label and window from its model registry). |

The quota arrows are estimates, not promises. The 5h arrow assumes its
observed average rate continues. The single 7d estimate is the median of the
observed 7d increases over the same local-time interval on prior days of the
same weekday class, with the converted current 5h-rate estimate included as
one additional candidate when it has enough paired samples. The conversion
uses the median relationship measured across paired 5h and 7d meter samples.
The history is learned from proxy
observations and cannot see usage outside Headroom. If fewer than three
comparable intervals exist, it omits the 7d forecast. It also shows no 7d
projection earlier than 24 hours before reset, when the short-horizon schedule
comparison would not apply.

The helper ingests the proxy log incrementally and caches only meter samples
and the log offset in
`${XDG_STATE_HOME:-~/.local/state}/headroom/quota-forecast-history-<log hash>.json` with
owner-only file permissions. Later statusline refreshes read only new log
bytes, rather than rescanning the full proxy log.

## Claude Code hooks (`claude/hooks/`)

All hooks install to `~/.claude/hooks` and are registered idempotently in the
settings file — a re-run never duplicates an entry. The exceptions are
`review-gate.sh` and `ticket-gate.sh`, off since 2026-12-22: `install.sh` still
installs the scripts but removes their registrations on every run. Each script carries a
header comment explaining the failure it exists for; read that before changing
one. Every hook exits 0 on its own errors, so a broken hook cannot wedge a
session.

| Hook | Event | Blocks? |
| --- | --- | --- |
| `review-gate.sh` | UserPromptSubmit, PreToolUse (Bash, writes), Stop | Off. When registered: only a review articulation it diverts to a worker |
| `ticket-gate.sh` | UserPromptSubmit, PreToolUse (Bash) | Off. When registered: only a YouTrack filing it diverts to a worker |
| `scrub-secrets.sh` | PreToolUse (Bash) | Yes — commands that would print credentials into the transcript |
| `scrub-placeholders.sh` | PreToolUse (writes, Bash, Skill) | Yes — redaction tokens that would land literally in code or docs, or wedge a session when pasted into commands; `HEADROOM_SCRUB_BASH=0` skips the Bash leg |
| `shared-worktree-guard.sh` | PreToolUse (Bash) | Yes — the destructive git commands banned by `.agents/SHARED-WORKTREE-PROTOCOL.md`, but only while another agent is live in the same toplevel |
| `quota-guard.sh` | PreToolUse (Agent\|Task, Bash), PostToolUse(+Failure) (Bash) | Yes — a `codex-*` subagent (no `model` override) while the proxy's `GET /quota` says Codex is exhausted, a `deepseek*` subagent while it says OpenCode Go is, and a command starting `agy` while the Antigravity pool its `--model` (else agy's default model) draws from is (Gemini models and Claude/GPT models are metered separately); records agy's `AGY_ERROR` 429 reset per pool in `~/.local/state/headroom/quota/antigravity.json` (`quota-guard.sh --record-agy FILE` for output sent to a file); `HEADROOM_QUOTA_GUARD=off` skips it |
| `peer-awareness.sh` | SessionStart, UserPromptSubmit | No — reports other sessions sharing the checkout |
| `stale-branch.sh` | SessionStart | No — one-time notice when the branch trails its origin |
| `stale-install.sh` | SessionStart | No — one-time notice when the checkout moved under the installed copies (scripts/hooks differ, or the built binary is newer); fires only inside the checkout |
| `session-map-log.sh` | SessionStart | No — logs session id to transcript path for the review worker |
| `rotation-notice.sh` | UserPromptSubmit | No — relays VPN-rotation notices once each, including rotation failures (no spare exit verifying) with a hold-the-fan-out warning |
| `retry-dropped-turn.sh` | Stop, SubagentStop | No — continues a turn parked on a dropped connection, a completed upstream error, a proxy-dropped tool call that left an empty reply, a retrieval splice the model never answered, or a dropped memory lookup |
| `docker-autostart.sh` | Stop, SubagentStop, UserPromptSubmit | Starts Docker Desktop on macOS/Windows/WSL or the Docker service on Linux when assistant text mentions Docker and the engine is down; continues once with the confirmed result injected |

Two of these need their own worker to be useful (`review-gate.sh` and
`ticket-gate.sh`); see `offload-workers/README.md`.

## Claude Code agents and memory text

`claude/agents/*.md` are the subagent definitions —
`codex-sol`, `codex-luna`, `codex-terra`, `codex-6-astra`, `codex-6.3-astra`,
`codex-6-sol`, `codex-6-luna`, `deepseek`, `deepseek-explore`,
`agy-gemini`, `agy-claude`, `grok`, `grok-explore`. They
install into `~/.claude/agents`, and into `~/.claude-work` and
`~/.claude-personal` as well when those profile directories already exist — an
agent missing from a profile vanishes from the Agent tool there with no error.

`agy-gemini` and `agy-claude` are relays to the Antigravity CLI (`agy`), not
proxy routes: a cheap wrapper runs one `agy` command with the task and
returns its output. The wrapper is Haiku, which costs a little Claude quota
per run. Antigravity meters Gemini models and Claude/GPT models as
two separate quota pools, so the two agents pick one pool each
(`gemini-4-neon-high` and `claude-opus-5-5-high`). They run agy with
`--dangerously-skip-permissions` in the session's working directory, matching a
Claude Code session in auto mode.

`grok` and `grok-explore` are the same kind of relay, to the Grok Build CLI
(`grok`, signed in with `grok login`), pinned to `grok-4.7` at high effort.
Their wrapper is Haiku, which costs a little Claude quota per run.
`grok-explore` runs it under `bwrap` with the filesystem read-only except `/tmp`
and `~/.grok`, because grok's own tool denials still let a Python one-liner or
`git commit` write, and its `--sandbox read-only` did not start (2.0.25). It is
Linux only. The proxy's Cursor routes for Grok 4.6 are separate, have no agents,
and load only with `HEADROOM_CURSOR_ROUTES=1`.

`claude/commands/models.md` is the `/models` slash command: it reads the
proxy's `/models-status` and presents each routed model with its real upstream,
context window, what it needs and whether this machine has it.

`claude/CLAUDE.headroom.md` is the memory-tool section the installer splices
into your `CLAUDE.md` between markers, so a re-install updates it in place
instead of appending a second copy.

## offload-workers/

Provider-neutral GitLab and YouTrack workers for the two diversion hooks, plus
the credential helper that keeps the token out of the ambient environment.
It has its own [README](offload-workers/README.md).
