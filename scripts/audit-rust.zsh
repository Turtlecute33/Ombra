#!/bin/zsh
# Checks the crates of the Rust core (rust/obscura-core) against the RustSec advisory database with
# cargo-deny, only for the Android target (OMBRA-SEC-005). Run it before each release tag and after each
# change of Cargo.lock. It downloads the advisory database and reads the crates.io index (yanked
# crates). It does not change Cargo.lock. Exit status 0: no advisory applies.
# rust/quinn-proto is a patched copy of quinn-proto (rust/UPSTREAM.md). Cargo.lock has no registry source
# for it, so the first check does not see it. A second check takes the same version from crates.io in a
# temporary crate that has only this dependency. That crate gets the newest versions of the crates that
# quinn-proto needs, so an advisory for one of those in the second check is not about the app.
# For each advisory that applies: update the crate (rust/UPSTREAM.md, "Crate updates in Cargo.lock"),
# or put its ID with a reason in [advisories] ignore of rust/obscura-core/deny.toml.
set -euo pipefail

readonly REPO_DIR=${0:A:h:h}
readonly RUSTLIB_DIR=$REPO_DIR/rust/obscura-core
readonly TARGET=aarch64-linux-android

die() { print -u2 -- "error: $*"; exit 1 }

command -v cargo-deny >/dev/null || die "cargo-deny missing. Install it once: cargo +stable install cargo-deny --locked"
# rustup must not install a missing toolchain by itself.
export RUSTUP_AUTO_INSTALL=0
# cargo reads rust-toolchain.toml from the working dir.
cd $RUSTLIB_DIR
# --target: only the crates of the Android build. --locked: Cargo.lock as it is.
cargo deny --locked --target $TARGET check advisories

readonly QUINN_PROTO_VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' $REPO_DIR/rust/quinn-proto/Cargo.toml | head -1)
[[ -n $QUINN_PROTO_VERSION ]] || die "no version in rust/quinn-proto/Cargo.toml"
readonly tmp=$(mktemp -d)
trap 'rm -rf $tmp' EXIT
mkdir $tmp/src
: > $tmp/src/lib.rs
print -- "[package]\nname = \"quinn-proto-audit\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\n[dependencies]\nquinn-proto = { version = \"=$QUINN_PROTO_VERSION\", default-features = false }" > $tmp/Cargo.toml
print -- "==> quinn-proto $QUINN_PROTO_VERSION, the version of the patched copy in rust/quinn-proto"
cd $tmp
cargo generate-lockfile --quiet
cargo deny --locked check advisories
