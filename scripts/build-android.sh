#!/usr/bin/env bash
# Build pqc_client for all Android ABIs and generate Kotlin bindings.
# Output:
#   target/jniLibs/{arm64-v8a,armeabi-v7a,x86_64}/libpqc_client.so
#   generated/kotlin/...        (UniFFI Kotlin bindings)
set -euo pipefail

: "${ANDROID_NDK_HOME:?Set ANDROID_NDK_HOME to your Android NDK path}"

# Make sure ~/.cargo/bin is on PATH so uniffi-bindgen is found in fresh shells
# (CI runners and local shells that haven't sourced ~/.cargo/env).
if [ -f "${HOME}/.cargo/env" ]; then
    # shellcheck disable=SC1091
    source "${HOME}/.cargo/env"
fi

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

OUT_DIR="target/jniLibs"
mkdir -p "$OUT_DIR"

# `--features cache` ships the opt-in RFC 9111 response cache (gated further
# at runtime by PqcConfig.enable_cache, off by default). It must NOT be
# combined with `cli` — that's the host-only bindgen build below. Override the
# feature set with PQC_CARGO_FEATURES=... for a lean (cache-less) build.
CARGO_FEATURES="${PQC_CARGO_FEATURES:-cache}"

echo "==> Cross-compiling for arm64-v8a, armeabi-v7a, x86_64 (features: $CARGO_FEATURES)"
cargo ndk \
    -t arm64-v8a \
    -t armeabi-v7a \
    -t x86_64 \
    -o "$OUT_DIR" \
    build --release --features "$CARGO_FEATURES"

echo "==> Generating Kotlin bindings (via --library mode)"
# --library reads the UniFFI metadata (all proc-macro — no .udl) from a
# host-built dylib; --features cli enables the uniffi-bindgen binary. The
# cross-compile above is feature-free so clap/goblin/uniffi_bindgen don't
# bloat the mobile .so.
#
# Disable strip for the host build — uniffi-rs#2520: stripping removes the
# .symtab UNIFFI_META_* symbols `uniffi-bindgen --library` reads, so on Linux
# it silently emits zero bindings. Covers the `cargo run` below too.
export CARGO_PROFILE_RELEASE_STRIP=false
cargo build --release --features cli
HOST_DYLIB="target/release/libpqc_client.dylib"
if [ ! -f "$HOST_DYLIB" ]; then
    # Linux CI runners produce a .so instead.
    HOST_DYLIB="target/release/libpqc_client.so"
fi
if [ ! -f "$HOST_DYLIB" ]; then
    echo "::error::Expected host dynamic library at target/release/libpqc_client.{dylib,so}."
    exit 1
fi

rm -rf generated/kotlin
mkdir -p generated/kotlin
cargo run --release --features cli --bin uniffi-bindgen -- generate \
    --language kotlin \
    --out-dir generated/kotlin \
    --library "$HOST_DYLIB"

# Fail-fast if bindgen wrote nothing (it exits 0 on empty output) — a
# zero-binding generated/kotlin yields an AAR with no Kotlin API.
if [ -z "$(find generated/kotlin -name '*.kt' -print -quit)" ]; then
    echo "::error::uniffi-bindgen produced ZERO Kotlin bindings in generated/kotlin/."
    echo "::error::Almost certainly the uniffi-rs#2520 strip bug — the host dylib lost its"
    echo "::error::UNIFFI_META_* symbols. Confirm CARGO_PROFILE_RELEASE_STRIP=false is in"
    echo "::error::effect for the host build above (nm \$HOST_DYLIB | grep UNIFFI_META)."
    exit 1
fi

echo "==> Syncing rustls-platform-verifier Android component"
# Fetches the version-matched Kotlin glue from upstream's Maven archive,
# verifies its pinned SHA-256, writes the classes jar into android/libs/ (AGP
# bundles it into our AAR), and checks the opt-in CRL network security config
# resource is current. See the script header for why.
./scripts/sync-rustls-platform-verifier-android.sh
PV_VERSION=$(cargo metadata --format-version 1 --locked \
  | jq -r '.packages[] | select(.name=="rustls-platform-verifier-android") | .version')

echo
echo "Android build complete:"
echo "  Native libs:      $OUT_DIR/{arm64-v8a,armeabi-v7a,x86_64}/libpqc_client.so"
echo "  Kotlin bindings:  generated/kotlin/"
echo "  Vendored glue:    android/libs/rustls-platform-verifier-$PV_VERSION.jar"
echo
echo "Next: package as AAR (see docs/android.md)."
