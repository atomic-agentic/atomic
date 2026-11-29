#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
#
# Tests for scripts/deno-vendor-check.sh, against copies of third_party/deno.
#
#   scripts/deno-vendor-check-test.sh
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
WORK="$(mktemp -d)"
trap 'rm -rf "${WORK}"' EXIT
failures=0

# check pass|fail NAME SCRIPT [TEXT]: a failure must also print TEXT.
check() {
    local want="$1" name="$2" script="$3" text="${4:-}"
    local got=pass
    "${script}" --vendor "${WORK}/vendor" >"${WORK}/out" 2>&1 || got=fail
    if [ "${got}" = fail ] && [ -n "${text}" ] && ! grep -qF -- "${text}" "${WORK}/out"; then
        got="fail without \"${text}\""
    fi
    if [ "${got}" = "${want}" ]; then
        echo "ok   ${name}"
    else
        echo "FAIL ${name}: expected ${want}, got ${got}"
        sed 's/^/    /' "${WORK}/out"
        failures=$((failures + 1))
    fi
}

copy() {
    rm -rf "${WORK}/vendor"
    cp -R "${ROOT}/third_party/deno" "${WORK}/vendor"
}

copy
check pass "the vendored tree is the pinned releases with the carried change" "${ROOT}/scripts/deno-vendor-check.sh"

copy
printf '\n// tampered\n' >>"${WORK}/vendor/deno_core/runtime/setup.rs"
check fail "an edited vendored source fails" "${ROOT}/scripts/deno-vendor-check.sh"

copy
printf 'globalThis.extra = 1;\n' >"${WORK}/vendor/deno_v8/extra.js"
check fail "a file added to a vendored crate fails" "${ROOT}/scripts/deno-vendor-check.sh"

copy
rm "${WORK}/vendor/deno_core/01_core.js"
check fail "a vendored file removed fails" "${ROOT}/scripts/deno-vendor-check.sh"

copy
sed -i.bak 's/`7ad7d5294f640fd99db08c455e2453c9860b1fa728b76fbdacf0eed3e308d48a`/`0000000000000000000000000000000000000000000000000000000000000000`/' "${WORK}/vendor/README.md"
check fail "a .crate file that is not the pinned one fails" "${ROOT}/scripts/deno-vendor-check.sh"

copy
printf '\n// tampered\n' >>"${WORK}/vendor/deno_runtime/ops/trimmed.rs"
check fail "an edit to the trimmed deno_runtime that its patch lacks fails" "${ROOT}/scripts/deno-vendor-check.sh" "deno_runtime differs from the crates.io release"

copy
cp -R "${WORK}/vendor/deno_io" "${WORK}/vendor/deno_extra"
check fail "a crate directory the README does not pin fails" "${ROOT}/scripts/deno-vendor-check.sh" "deno_extra is not pinned in README.md"

copy
printf '' >"${WORK}/vendor/patches/deno_extra.diff"
check fail "a patch for a crate the README does not pin fails" "${ROOT}/scripts/deno-vendor-check.sh" "is for deno_extra, which README.md does not pin"

copy
sed -i.bak '/^nghttp2\/AUTHORS$/d' "${WORK}/vendor/libnghttp2.keep"
check fail "a vendored file the keep list does not name fails" "${ROOT}/scripts/deno-vendor-check.sh" "libnghttp2 differs from the crates.io release"

copy
sed -i.bak 's/^-version = "=0.4.46"$/-version = "=0.4.47"/' "${WORK}/vendor/patches/deno_npm_cache.diff"
check fail "a patch that does not apply to the pinned release fails" "${ROOT}/scripts/deno-vendor-check.sh" "deno_npm_cache.diff does not apply to the pinned release"

# The checkout itself: a file on disk that git does not track (as a vendored
# crate's own .gitignore can arrange) fails, and so does a tracked file
# missing from disk.
printf 'ignored\n' >"${ROOT}/third_party/deno/deno_io/untracked-probe.txt"
if "${ROOT}/scripts/deno-vendor-check.sh" >"${WORK}/out" 2>&1 || ! grep -qF "> third_party/deno/deno_io/untracked-probe.txt" "${WORK}/out"; then
    echo "FAIL an untracked file in the checkout's third_party/deno did not fail"
    sed 's/^/    /' "${WORK}/out"
    failures=$((failures + 1))
else
    echo "ok   an untracked file in the checkout's third_party/deno fails"
fi
rm -f "${ROOT}/third_party/deno/deno_io/untracked-probe.txt"

# The checkout's own tree, where git cannot answer, fails rather than skips.
if GIT_DIR="${WORK}/no-such-git-dir" "${ROOT}/scripts/deno-vendor-check.sh" >"${WORK}/out" 2>&1 || ! grep -qF "cannot ask git which files" "${WORK}/out"; then
    echo "FAIL a checkout git cannot read did not fail"
    sed 's/^/    /' "${WORK}/out"
    failures=$((failures + 1))
else
    echo "ok   a checkout git cannot read fails"
fi

# Control: with the comparison removed, the edited source passes.
copy
printf '\n// tampered\n' >>"${WORK}/vendor/deno_core/runtime/setup.rs"
mkdir -p "${WORK}/scripts"
sed 's/if ! diff -r /if false && ! diff -r /' "${ROOT}/scripts/deno-vendor-check.sh" >"${WORK}/scripts/deno-vendor-check.sh"
chmod +x "${WORK}/scripts/deno-vendor-check.sh"
check pass "control: without the comparison an edited source passes" "${WORK}/scripts/deno-vendor-check.sh"

[ "${failures}" -eq 0 ] && echo "deno-vendor-check: all cases pass"
exit "$([ "${failures}" -eq 0 ] && echo 0 || echo 1)"
