# Headroom Rust build targets. `just` is not installed on dev boxes; this
# Makefile is the source of truth and is mirrored by .github/workflows/rust.yml.

SHELL := /bin/bash
CARGO ?= cargo
MATURIN ?= maturin
PYTHON ?= python3
FIXTURES ?= upstream-python/tests/parity/fixtures
PREFIX ?= $(HOME)/.local

.PHONY: help test test-unit test-int test-ml test-nextest test-nextest-unit test-nextest-int test-nextest-shard test-parity bench build-proxy install-proxy build-wheel fmt fmt-check lint clippy clean gc gc-check ci-precheck ci-precheck-rust ci-precheck-python ci-precheck-commitlint install-git-hooks install-local-hooks what-to-run check-drift flags-doc check-log-events check-complexity check-file-size deny scan-log test-touched verify-rust-core

help:
	@echo "Headroom Rust targets:"
	@echo "  make test               - cargo test --workspace (lexical default, no ONNX)"
	@echo "  make test-ml            - full suite with --features ml (needs ORT dylib)"
	@echo "  make test-unit          - unit tests only (lib+bins, fast loop)"
	@echo "  make test-int           - integration binaries only"
	@echo "  make test-nextest       - nextest full suite (preferred; sharded in CI)"
	@echo "  make test-nextest-unit  - nextest unit only"
	@echo "  make test-nextest-int   - nextest integration only"
	@echo "  make test-nextest-shard SHARD=1/4 - one hash-partition (what CI runs)"
	@echo "  make test-parity        - parity-run against recorded fixtures"
	@echo "  make bench              - cargo bench --workspace"
	@echo "  make build-proxy        - release build proxy tools; strip headroom-proxy and print size"
	@echo "  make install-proxy      - build-proxy, then install the proxy and the egress relay"
	@echo "  make build-wheel        - release wheel for headroom-py"
	@echo "  make verify-rust-core   - build + install + import-verify headroom._core"
	@echo "  make fmt                - cargo fmt --all"
	@echo "  make fmt-check          - cargo fmt --all -- --check"
	@echo "  make lint               - cargo clippy --workspace --all-targets -- -D warnings"
	@echo "  make clean              - cargo clean"
	@echo "  make gc                 - GC stale target/ artifacts now (cargo-sweep, conservative)"
	@echo "  make gc-check           - preview what 'make gc' would delete (deletes nothing)"
	@echo ""
	@echo "E2e targets:"
	@echo "  make build-e2e-wrap     - build the wrap-e2e Docker image"
	@echo "  make run-e2e-wrap       - build + run the wrap-e2e Docker container"
	@echo ""
	@echo "Pre-push verification (run BEFORE git push to catch CI failures locally):"
	@echo "  make ci-precheck        - run all CI gates (rust + commitlint)"
	@echo "  make ci-precheck-rust   - cargo fmt --check + clippy + test"
	@echo "  make ci-precheck-python - smart_crusher-affected python tests (upstream mirror, not in ci-precheck)"
	@echo "  make ci-precheck-commitlint - lint commits since origin/main"
	@echo "  make install-git-hooks  - install pre-commit, commit-msg, and pre-push hooks"
	@echo "  make install-local-hooks - install local-only pre-push (fmt+clippy+touched+drift, no CI/npx)"
	@echo ""
	@echo "Local blast-radius checks (no CI, no network):"
	@echo "  make what-to-run [BASE=ref] - list suites covering changes (default HEAD = working tree)"
	@echo "  make test-touched [BASE=ref] - run those suites"
	@echo "  make flags-doc    - regenerate docs/flags.md from a debug build"
	@echo "  make check-drift  - flags.md freshness + shellcheck + HEADROOM_PROXY_* coverage"
	@echo "  make check-log-events - new warn!/error! without event field fails"
	@echo "  make check-complexity - new function over cognitive complexity 25 fails"
	@echo "  make check-file-size  - a Rust file growing past 3000 lines fails"
	@echo "  make deny             - cargo deny check: advisories, licenses, bans, sources"
	@echo "  make scan-log     - anomaly scan over ~/headroom-proxy.log"

test:
	$(CARGO) test --workspace
	@bash scripts/cargo-gc.sh --auto || true # build-triggered GC; gated, never fails the build

# Opt back into the ONNX-backed transforms (Kompress, magika, embeddings).
# Needs a real libonnxruntime + ORT_DYLIB_PATH (CI's test-ml job sets both
# up); without them the ml tests hang on ort's Once — see rust.yml.
test-ml:
	$(CARGO) test -p headroom-core -p headroom-proxy -p headroom-parity --features ml
	@bash scripts/cargo-gc.sh --auto || true

# Fast local loops. `test-unit` skips linking the 80+ integration binaries.
# `test-int` runs the integration binaries (plain cargo also re-runs lib
# unit tests here — use `test-nextest-int` for an exact integration-only
# split). `test` above stays the full back-compat suite.
test-unit:
	$(CARGO) test --workspace --lib --bins
	@bash scripts/cargo-gc.sh --auto || true

test-int:
	$(CARGO) test --workspace --tests --no-fail-fast
	@bash scripts/cargo-gc.sh --auto || true

# Nextest variants. Preferred locally and what CI shards run
# (`--partition hash:<shard>/4`, see .github/workflows/rust.yml and
# .config/nextest.toml). Falls back to plain `cargo test` when nextest is
# not installed so fresh checkouts keep working.
test-nextest:
	@if command -v cargo-nextest >/dev/null 2>&1; then \
		$(CARGO) nextest run --workspace --profile ci; \
	else \
		echo "cargo-nextest not installed; falling back to 'cargo test --workspace' (cargo install cargo-nextest --locked for the fast path)"; \
		$(CARGO) test --workspace; \
	fi
	@bash scripts/cargo-gc.sh --auto || true

test-nextest-unit:
	$(CARGO) nextest run --workspace --profile ci -E 'kind(lib) | kind(bin)'
	@bash scripts/cargo-gc.sh --auto || true

test-nextest-int:
	$(CARGO) nextest run --workspace --profile ci -E 'kind(test)'
	@bash scripts/cargo-gc.sh --auto || true

# One CI shard, e.g. `make test-nextest-shard SHARD=2/4`.
SHARD ?= 1/1
test-nextest-shard:
	$(CARGO) nextest run --workspace --profile ci --partition hash:$(SHARD)
	@bash scripts/cargo-gc.sh --auto || true

# headroom-parity has no pyo3 dependency — its comparators call headroom-core
# directly, so this target needs neither a venv nor a built extension module.
# (See crates/headroom-parity/Cargo.toml: "Phase 0 does not invoke Python from
# Rust.") Dropping the `maturin develop` step keeps the harness runnable from a
# bare checkout and takes the Python toolchain off the CI parity job.
test-parity:
	$(CARGO) run -p headroom-parity -- run --fixtures $(FIXTURES)

bench:
	$(CARGO) bench --workspace

build-proxy:
	$(CARGO) build --release -p headroom-proxy -p headroom-egress --bins
	@BIN=target/release/headroom-proxy; \
	if command -v strip >/dev/null 2>&1; then strip "$$BIN" || true; fi; \
	SIZE=$$(wc -c < "$$BIN"); \
	printf 'headroom-proxy: %s bytes (%.1f MiB)\n' "$$SIZE" "$$(echo "$$SIZE / 1048576" | bc -l)"
	@bash scripts/cargo-gc.sh --auto || true # build-triggered GC; gated, never fails the build

# One install path, checked. `cargo install --path` writes ~/.cargo/bin, which
# sits ahead of ~/.local/bin on a normal PATH; on 2026-09-10 a copy left there
# shadowed a fresh build for two days and every proxy start died on a flag the
# old binary had never heard of. So: install to PREFIX, then refuse to call it
# done while another copy answers first.
install-proxy: build-proxy
	@mkdir -p "$(PREFIX)/bin"
	@install -m 0755 target/release/headroom-proxy "$(PREFIX)/bin/headroom-proxy"
	@install -m 0755 target/release/egress-relay "$(PREFIX)/bin/egress-relay"
	@echo "installed $(PREFIX)/bin/headroom-proxy"
	@echo "installed $(PREFIX)/bin/egress-relay"
	@RESOLVED=$$(command -v headroom-proxy || true); \
	if [ -z "$$RESOLVED" ]; then \
		echo "warning: $(PREFIX)/bin is not on PATH" >&2; \
	else \
		N=0; LIST=""; SEEN=""; OLDIFS="$$IFS"; IFS=":"; \
		for d in $$PATH; do \
			[ -z "$$d" ] && d="."; \
			case " $$SEEN " in *" $$d "*) continue;; esac; \
			SEEN="$$SEEN $$d"; \
			if [ -x "$$d/headroom-proxy" ]; then N=$$((N+1)); LIST="$$LIST $$d/headroom-proxy"; fi; \
		done; IFS="$$OLDIFS"; \
		if [ "$$N" -gt 1 ]; then \
			echo "warning:$$LIST — the first wins; remove the others (this target writes only $(PREFIX)/bin)" >&2; \
		fi; \
	fi

build-wheel:
	# No --features needed: every maturin invocation enables `extension-module`
	# (via [tool.maturin] in the Python package metadata), which implies
	# headroom-py's `ml` feature — wheels always ship the ONNX-backed paths
	# even though plain cargo builds default to lexical.
	$(MATURIN) build --release -m crates/headroom-py/Cargo.toml
	@bash scripts/cargo-gc.sh --auto || true # build-triggered GC; gated, never fails the build

# Hotfix-A0: maturin-develop + symlink + import-verify in one shot. Run this
# any time you suspect the proxy is silently falling back to Python-only
# mode (Finding #2 in HEADROOM_PROXY_LOG_FINDINGS_2026_05_03.md). The
# proxy itself runs the same check at lifespan startup; this target
# exposes it as a developer-facing one-liner.
verify-rust-core:
	@if [ -z "$$VIRTUAL_ENV" ]; then \
		echo "error: activate a venv first (e.g. source .venv/bin/activate)"; \
		exit 1; \
	fi
	bash upstream-python/scripts/build_rust_extension.sh

fmt:
	$(CARGO) fmt --all

fmt-check:
	$(CARGO) fmt --all -- --check

clippy lint:
	$(CARGO) clippy --workspace --all-targets -- -D warnings

clean:
	$(CARGO) clean

# ─── Build-triggered GC for target/ ─────────────────────────────────────
#
# `target/` grows without bound (every toolchain bump orphans the previous
# fingerprint set; maturin leaves a versioned wheel per build). The hooks
# at the end of `test` / `build-proxy` / `build-wheel` call
# scripts/cargo-gc.sh --auto, which is a silent no-op unless the last
# check is older than GC_INTERVAL_HOURS (default 24h) — so builds pay ~ms
# and no background timer is involved. CI is skipped (ephemeral runners;
# rust.yml manages its own cache). `make gc` forces a real run including
# the age-based pass that --auto deliberately omits; `make gc-check`
# previews it. Tune via GC_MAXSIZE / GC_MAXAGE_DAYS / GC_KEEP_WHEELS /
# GC_INTERVAL_HOURS in the environment. Requires `cargo install
# cargo-sweep`; when absent, --auto degrades to a hint and exits 0.
gc:
	bash scripts/cargo-gc.sh --force

gc-check:
	bash scripts/cargo-gc.sh --check

# ─── Pre-push CI gate ──────────────────────────────────────────────────────
#
# These targets run the same checks GitHub Actions runs, locally. The intent
# is: if `make ci-precheck` is green, `git push` will not turn red. The
# 2026-04-27 push surfaced five CI breaks (cargo fmt drift, x86_64-apple-
# darwin wheel, headroom._core not built in test-extras + smoke-test,
# commitlint footer-leading-blank). The first three are caught by the gates
# below; the last two are caught by the workflow fixes themselves.
#
# Run before EVERY `git push`. Install the git hook (one-time) with:
#   make install-git-hooks

# `ci-precheck-python` is deliberately absent: the Python package now lives in
# `upstream-python/` as a read-only mirror of upstream, and this fork neither
# builds nor ships it. Run that target by hand when porting an upstream change.
ci-precheck: ci-precheck-rust ci-precheck-commitlint
	@echo ""
	@echo "✅ ci-precheck PASSED — safe to push."

ci-precheck-rust:
	@echo "── ci-precheck-rust ────────────────────────────────────────────"
	$(CARGO) fmt --all -- --check
	$(CARGO) clippy --workspace --all-targets -- -D warnings
	$(MAKE) test-nextest

# Mirrors the smart_crusher-affected test files we expect green on every
# push. Builds the Rust extension first because most of these tests
# instantiate `SmartCrusher`, which hard-imports `headroom._core`.
ci-precheck-python:
	@echo "── ci-precheck-python ─────────────────────────────────────────"
	@if [ -z "$$VIRTUAL_ENV" ]; then \
		echo "error: activate a venv first (e.g. source .venv/bin/activate)"; \
		exit 1; \
	fi
	bash upstream-python/scripts/build_rust_extension.sh
	$(PYTHON) -m pytest -q \
		upstream-python/tests/test_transforms/test_smart_crusher_bugs.py \
		upstream-python/tests/test_transforms/test_smart_crusher_rust_parity.py \
		upstream-python/tests/test_transforms/test_diff_compressor.py \
		upstream-python/tests/test_transforms/test_diff_compressor_rust_parity.py \
		upstream-python/tests/test_relevance.py \
		upstream-python/tests/test_relevance_extra.py \
		upstream-python/tests/test_ccr.py \
		upstream-python/tests/test_acceptance.py \
		upstream-python/tests/test_critical_fixes.py \
		upstream-python/tests/test_quality_retention.py \
		upstream-python/tests/test_toin_integration.py

# Lint commits since `origin/main`. Requires npx (Node 18+) on PATH.
ci-precheck-commitlint:
	@echo "── ci-precheck-commitlint ─────────────────────────────────────"
	@if ! command -v npx >/dev/null 2>&1; then \
		echo "error: npx not on PATH (install Node 18+ to enable commitlint checks)"; \
		exit 1; \
	fi
	@if ! git rev-parse --verify origin/main >/dev/null 2>&1; then \
		echo "error: origin/main not fetched (run 'git fetch origin main')"; \
		exit 1; \
	fi
	npx --yes --package=@commitlint/cli --package=@commitlint/config-conventional -- \
		commitlint --from origin/main --to HEAD --config .commitlintrc.json

install-git-hooks:
	@upstream-python/scripts/install-git-hooks.sh

install-local-hooks:
	@bash scripts/install-local-hooks.sh

# ─── Local blast-radius checks (no CI) ───────────────────────────────────
# `what-to-run` maps working-tree changes to the suites that guard them;
# `test-touched` runs them. BASE defaults to HEAD (working tree); pass
# BASE=origin/main to map the whole branch range.
BASE ?= HEAD
what-to-run:
	@bash scripts/what-to-run.sh --base $(BASE)

test-touched:
	@bash scripts/what-to-run.sh --base $(BASE) --run

check-log-events:
	@bash scripts/check-log-events.sh

check-complexity:
	@bash scripts/check-complexity.sh

check-file-size:
	@bash scripts/check-file-size.sh

deny:
	@command -v cargo-deny >/dev/null || { echo "cargo-deny missing: cargo install --locked cargo-deny"; exit 1; }
	cargo deny check

scan-log:
	@bash scripts/scan-log.sh

check-drift:
	@bash scripts/check-drift.sh

flags-doc:
	@bash scripts/check-drift.sh --fix

# ─── E2e Docker targets ────────────────────────────────────────────────────
#
# The wrap-e2e Dockerfile uses manylinux_2_28_x86_64 as its builder stage,
# which only ships amd64 binaries. Pass --platform linux/amd64 explicitly
# so the build works on Apple Silicon (requires QEMU emulation). On native
# x86_64 hosts the flag is harmless and matches CI behaviour.

# NOTE: this Dockerfile is upstream's and still COPYs `pyproject.toml`,
# `headroom/`, `sdk/` and `plugins/` from the build context root, which the
# move to `upstream-python/` broke. Left as-is on purpose — upstream owns the
# file and the fork does not run the wrap e2e image.
build-e2e-wrap:
	docker build --platform linux/amd64 -f upstream-python/e2e/wrap/Dockerfile -t headroom-wrap-e2e .

run-e2e-wrap: build-e2e-wrap
	docker run --rm headroom-wrap-e2e
