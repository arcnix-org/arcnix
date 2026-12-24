#!/usr/bin/env bash
set -euo pipefail

scratch=$(mktemp -d)
ready="$scratch/sftp-ready.json"
/usr/bin/python3 tools/sftp_fixture.py --ready "$ready" &
fixture=$!
cleanup() {
    kill "$fixture" 2>/dev/null || true
    wait "$fixture" || true
    rm -f "$ready" "$scratch/sftp.log"
    rmdir "$scratch"
}
trap cleanup EXIT
for _ in {1..150}; do
  kill -0 "$fixture"
  if jq -e '.address' "$ready" >/dev/null 2>&1; then break; fi
  sleep 0.1
done
address=$(jq -er '.address' "$ready")
for scenario in \
  non_utf8_names_allow_partial_browsing_but_require_complete_tree_listings \
  file_capabilities_seek_page_and_cancel_without_replacing_the_destination; do
  ARCNIX_TEST_SSH_ADDR="$address" cargo test --locked -p arcnix-core --test sftp_integration \
    -- --ignored --exact "$scenario" --color never --format pretty | tee "$scratch/sftp.log"
  # libtest also exits successfully when the exact filter matches no tests.
  grep -Fx "test $scenario ... ok" "$scratch/sftp.log"
done
# The copilot's server reader, through its own sessions to the same fixture.
ARCNIX_TEST_SSH_ADDR="$address" ARCNIX_TEST_FIXTURE="$ready" \
  cargo test --locked -p arcnix-core --test copilot_reads_integration \
  -- --ignored --test-threads=1 --color never --format pretty | tee "$scratch/sftp.log"
grep -F "test result: ok. 11 passed" "$scratch/sftp.log"
# Approved file edits, with the fixture's faults while a file is replaced.
ARCNIX_TEST_SSH_ADDR="$address" ARCNIX_TEST_FIXTURE="$ready" \
  cargo test --locked -p arcnix-core --test copilot_edits_integration \
  -- --ignored --test-threads=1 --color never --format pretty | tee "$scratch/sftp.log"
grep -F "test result: ok. 8 passed" "$scratch/sftp.log"
