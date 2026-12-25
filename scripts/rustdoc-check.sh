#!/usr/bin/env bash
# rustdoc without the HTML: resolves links and reports lints, writes no pages.
# check-hygiene.sh points cargo at this through RUSTDOC.
#
# --check is unstable, so RUSTC_BOOTSTRAP lets the pinned stable toolchain
# accept it. It is set for rustdoc alone; the crates still build without it.
set -euo pipefail

out="" crate="" prev=""
for arg in "$@"; do
    case "$arg" in
        -vV | -V | --version) exec rustdoc "$@" ;; # cargo's toolchain probe
    esac
    case "$prev" in
        -o | --out-dir) out="$arg" ;;
        --crate-name) crate="$arg" ;;
    esac
    prev="$arg"
done

RUSTC_BOOTSTRAP=1 rustdoc --check -Zunstable-options "$@"

# Cargo calls a doc unit fresh when its index.html is newer than the sources.
# Without this every run repeats the whole check. A plain `cargo doc` has other
# RUSTDOCFLAGS, so it still renders the real pages.
if [[ -n "$out" && -n "$crate" ]]; then
    mkdir -p "$out/$crate"
    touch "$out/$crate/index.html"
fi
