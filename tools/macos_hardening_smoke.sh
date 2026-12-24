#!/usr/bin/env bash
# Checks that other programs cannot run their code inside a packaged Arcnix.app.
# Pass --launch to also start its window once, with a throwaway configuration.
set -euo pipefail

app=${1:?Usage: macos_hardening_smoke.sh <Arcnix.app> [--launch]}
executable="$app/Contents/MacOS/arcnix"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

signature=$(codesign --display --verbose=2 "$app" 2>&1)
grep -Eq 'flags=0x[0-9a-f]+\([a-z,]*runtime' <<<"$signature" || {
    echo "Arcnix.app is not signed with the hardened runtime" >&2; exit 1; }

# Each of these would let another program back in, or is only for debugging.
codesign --display --entitlements - --xml "$app" >"$work/entitlements.plist" 2>/dev/null
for entitlement in \
    com.apple.security.get-task-allow \
    com.apple.security.cs.allow-dyld-environment-variables \
    com.apple.security.cs.disable-library-validation \
    com.apple.security.cs.allow-unsigned-executable-memory \
    com.apple.security.cs.disable-executable-page-protection \
    com.apple.security.cs.debugger; do
    if grep -q "$entitlement" "$work/entitlements.plist"; then
        echo "Arcnix.app has the entitlement $entitlement" >&2; exit 1
    fi
done

cat >"$work/inject.c" <<'SOURCE'
#include <stdio.h>
#include <stdlib.h>
__attribute__((constructor)) static void run(void) {
    const char *marker = getenv("ARCNIX_INJECTED");
    FILE *file = marker ? fopen(marker, "w") : NULL;
    if (file) fclose(file);
}
SOURCE
cc -dynamiclib -arch "$(lipo -archs "$executable")" -o "$work/inject.dylib" "$work/inject.c"
inject() {
    rm -f "$work/injected"
    ARCNIX_INJECTED="$work/injected" DYLD_INSERT_LIBRARIES="$work/inject.dylib" \
        "$1" --version >/dev/null 2>&1 || true
    [[ -e "$work/injected" ]]
}
# The same program without the hardened runtime lets the library in, so the check can fail.
cp "$executable" "$work/arcnix"
codesign --remove-signature "$work/arcnix"
codesign --force --sign - "$work/arcnix" 2>/dev/null
inject "$work/arcnix" || { echo "The injection check does not work here" >&2; exit 1; }
# macOS holds programs to their signature only while System Integrity Protection is on, which it is
# on every Mac unless someone turned it off. Some build machines have it off.
enforced="other programs are kept out"
if inject "$executable"; then
    protection=$(csrutil status 2>&1 || true)
    if [[ "$protection" != *"status: disabled"* ]]; then
        echo "Another program's library ran inside Arcnix.app" >&2; echo "$protection" >&2; exit 1
    fi
    enforced="only the signature was checked: this Mac has System Integrity Protection off"
fi

if [[ ${2:-} == --launch ]]; then
    mkdir -p "$work/config/updates"
    marker="$work/config/updates/startup-hardening.ok"
    "$executable" --config "$work/config/config.json" --update-health "$marker" \
        >"$work/launch.log" 2>&1 &
    pid=$!
    for _ in $(seq 60); do
        [[ -e "$marker" ]] && break
        kill -0 "$pid" 2>/dev/null || break
        sleep 0.5
    done
    sleep 3
    running=0; kill -0 "$pid" 2>/dev/null && running=1
    kill "$pid" 2>/dev/null || true; wait "$pid" 2>/dev/null || true
    [[ -e "$marker" && $running == 1 ]] || {
        echo "Arcnix.app did not start" >&2; cat "$work/launch.log" >&2; exit 1; }
fi
echo "Hardened runtime: ok ($enforced)"
