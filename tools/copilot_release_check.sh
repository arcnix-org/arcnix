#!/usr/bin/env bash
# Checks the copilot as the Apple silicon release has it: with exactly the features that
# tools/release_targets.py names, and with the published runtime. Everything it talks to is on
# loopback, except GitHub, where it downloads the runtime. It publishes and packages nothing.
#
# PYTHON names a Python 3 with paramiko, for the SSH fixture (python3 unless set).
set -euo pipefail
cd "$(dirname "$0")/.."

[[ $(uname -sm) == "Darwin arm64" ]] || { echo "This needs a Mac with Apple silicon." >&2; exit 1; }
python=${PYTHON:-python3}
"$python" -c "import paramiko"
work=$(mktemp -d)
fixture=
cleanup() {
    [[ -z "$fixture" ]] || { kill "$fixture" 2>/dev/null || true; wait "$fixture" 2>/dev/null || true; }
    rm -rf "$work"
}
trap cleanup EXIT

features=$(python3 tools/release_targets.py --features macos-arm64)
[[ -n "$features" ]]
echo "Released features: $features"
build=(--workspace --locked --features "$features,arcnix-core/test-support")

# Runs one group of the tests that are left out by default, and makes sure that so many ran: a name
# that matches nothing would also succeed.
passes() {
    local count=$1; shift
    cargo test "${build[@]}" "$@" --color never | tee "$work/tests.log"
    grep -qF "test result: ok. $count passed" "$work/tests.log" || {
        echo "Expected $count tests to pass: $*" >&2; exit 1; }
}

cargo clippy "${build[@]}" --all-targets -- -D warnings
cargo test "${build[@]}"

# The app's own download: the release, the size and the digest it pins.
passes 1 -p arcnix-core --lib -- --ignored --exact \
    software::octos::tests::the_published_package_downloads_installs_and_runs

# The same package as a file, for the tests that install it themselves.
source=crates/arcnix-core/src/software/octos.rs
file=$(grep -oE 'octos-[0-9.]+-[0-9]+-macos-arm64\.zip' "$source" | head -1)
digest=$(grep -A3 -F "\"$file\"" "$source" | grep -oE '[0-9a-f]{64}' | head -1)
curl -fsSL --retry 3 -o "$work/$file" \
    "https://github.com/arcnix-org/octos-build/releases/download/${file%-macos-arm64.zip}/$file"
echo "$digest  $work/$file" | shasum -a 256 -c -
export ARCNIX_TEST_OCTOS_PACKAGE="$work/$file"

passes 1 -p arcnix-core --test copilot_provider_matrix -- --ignored --exact \
    every_offered_preset_through_the_key_relay
for test in the_pinned_runtime_starts_scoped_and_contacts_only_its_endpoint the_provider_key_stays_in_arcnix; do
    passes 1 -p arcnix-core --test copilot_runtime_integration -- --ignored --exact "$test"
done
desktop=automation::copilot_thread
passes 1 -p arcnix --bin arcnix -- --ignored --exact \
    "$desktop::smoke::this_mac_is_read_through_the_runtime_with_consent"

ready="$work/ssh.json"
"$python" tools/sftp_fixture.py --ready "$ready" &
fixture=$!
for _ in {1..150}; do
    kill -0 "$fixture"
    [[ -s "$ready" ]] && break
    sleep 0.1
done
export ARCNIX_TEST_FIXTURE="$ready"
ARCNIX_TEST_SSH_ADDR=$(python3 -c 'import json, sys; print(json.load(open(sys.argv[1]))["address"])' "$ready")
export ARCNIX_TEST_SSH_ADDR
for test in smoke::the_preview_reads_through_the_runtime_with_consent \
    tests::the_thread_binds_messages_and_reports_idle_changes; do
    passes 1 -p arcnix --bin arcnix -- --ignored --exact "$desktop::$test"
done
echo "The released copilot passes."
