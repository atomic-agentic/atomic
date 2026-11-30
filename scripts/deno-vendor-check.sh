#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
#
# Check that every crate vendored in third_party/deno is exactly the
# crates.io release third_party/deno/README.md pins, with atomic's changes
# applied: rebuild that tree from the .crate files, whose SHA-256 must match
# the README, and compare it file by file.
#
# The tree is rebuilt as README.md describes: each Deno crate gets the
# LICENSE.md atomic adds; a crate with a <name>.keep file keeps only the
# paths it lists; then pr-36665.diff and every patches/<name>.diff are
# applied. A directory in third_party/deno that the README does not pin, or a
# patch for a crate it does not pin, fails the check.
#
#   scripts/deno-vendor-check.sh [--vendor DIR]   # DIR defaults to third_party/deno
#
# A .crate file is read from cargo's registry cache when it is there and
# downloaded from crates.io otherwise; either way its hash is checked first.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
VENDOR="${ROOT}/third_party/deno"
while [ $# -gt 0 ]; do
    case "$1" in
        --vendor) VENDOR="$2"; shift 2 ;;
        *) echo "usage: scripts/deno-vendor-check.sh [--vendor DIR]" >&2; exit 2 ;;
    esac
done
WORK="$(mktemp -d)"
trap 'rm -rf "${WORK}"' EXIT
mkdir -p "${WORK}/tree"

sha256() {
    if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1" | cut -d' ' -f1; else shasum -a 256 "$1" | cut -d' ' -f1; fi
}

# "name version sha256" for each row of the README's crate table.
pins="$(sed -n 's/^| `\([a-z_0-9]*\)` | \([0-9.]*\) | `\([0-9a-f]\{64\}\)` |.*$/\1 \2 \3/p' "${VENDOR}/README.md")"
names="$(printf '%s\n' "${pins}" | sed '/^$/d' | cut -d' ' -f1 | sort)"
for required in deno_core deno_v8 deno_runtime; do
    if ! printf '%s\n' "${names}" | grep -qxF "${required}"; then
        echo "scripts/deno-vendor-check.sh: ${VENDOR}/README.md does not pin ${required}" >&2
        exit 1
    fi
done
if [ -n "$(printf '%s\n' "${names}" | uniq -d)" ]; then
    echo "scripts/deno-vendor-check.sh: ${VENDOR}/README.md pins a crate twice: $(printf '%s\n' "${names}" | uniq -d | tr '\n' ' ')" >&2
    exit 1
fi

status=0
# In the checkout, the files here must be exactly the files git tracks: a
# vendored crate's own .gitignore (deno_native_certs ignores its
# Cargo.lock) would otherwise keep a file out of every other checkout while
# this one still passes.
if [ "${VENDOR}" = "${ROOT}/third_party/deno" ]; then
    if ! git -C "${ROOT}" rev-parse --is-inside-work-tree >/dev/null 2>&1; then
        echo "scripts/deno-vendor-check.sh: cannot ask git which files ${ROOT} tracks (in a linked worktree, mount the main checkout's .git as docs/development.md describes)" >&2
        exit 1
    fi
    (cd "${ROOT}" && find third_party/deno -type f | LC_ALL=C sort) >"${WORK}/on-disk.txt"
    (cd "${ROOT}" && git ls-files -- third_party/deno | LC_ALL=C sort) >"${WORK}/tracked.txt"
    if ! diff "${WORK}/tracked.txt" "${WORK}/on-disk.txt" >"${WORK}/untracked.diff"; then
        echo "scripts/deno-vendor-check.sh: the files in third_party/deno are not the files git tracks there (< tracked only, > on disk only):" >&2
        grep '^[<>]' "${WORK}/untracked.diff" | head -n 40 | sed 's/^/    /' >&2
        status=1
    fi
fi
# Every directory here is a pinned crate, and every patch is for one.
for dir in "${VENDOR}"/*/; do
    name="$(basename "${dir}")"
    [ "${name}" = patches ] && continue
    if ! printf '%s\n' "${names}" | grep -qxF "${name}"; then
        echo "scripts/deno-vendor-check.sh: ${VENDOR}/${name} is not pinned in README.md" >&2
        status=1
    fi
done
for patch in "${VENDOR}"/patches/*.diff "${VENDOR}"/*.keep; do
    [ -e "${patch}" ] || continue
    name="$(basename "${patch}")"
    name="${name%.diff}"
    name="${name%.keep}"
    if ! printf '%s\n' "${names}" | grep -qxF "${name}"; then
        echo "scripts/deno-vendor-check.sh: ${patch} is for ${name}, which README.md does not pin" >&2
        status=1
    fi
done

while read -r name version want; do
    crate="${WORK}/${name}-${version}.crate"
    cached="$(ls "${CARGO_HOME:-${HOME}/.cargo}"/registry/cache/*/"${name}-${version}.crate" 2>/dev/null | head -n1 || true)"
    if [ -n "${cached}" ]; then
        cp "${cached}" "${crate}"
    else
        curl -fsSL --retry 3 -o "${crate}" "https://static.crates.io/crates/${name}/${name}-${version}.crate"
    fi
    got="$(sha256 "${crate}")"
    if [ "${got}" != "${want}" ]; then
        echo "scripts/deno-vendor-check.sh: ${name}-${version}.crate has SHA-256 ${got}, not the pinned ${want}" >&2
        exit 1
    fi
    tar -xzf "${crate}" -C "${WORK}/tree"
    mv "${WORK}/tree/${name}-${version}" "${WORK}/tree/${name}"
    case "${name}" in
        deno_*) cp "${VENDOR}/LICENSE.md" "${WORK}/tree/${name}/LICENSE.md" ;;
    esac
    if [ -f "${VENDOR}/${name}.keep" ]; then
        mkdir "${WORK}/kept"
        while read -r path; do
            [ -n "${path}" ] || continue
            if [ ! -e "${WORK}/tree/${name}/${path}" ]; then
                echo "scripts/deno-vendor-check.sh: ${name}.keep names ${path}, which ${name}-${version}.crate does not have" >&2
                exit 1
            fi
            mkdir -p "${WORK}/kept/$(dirname "${path}")"
            cp -R "${WORK}/tree/${name}/${path}" "${WORK}/kept/${path}"
        done <"${VENDOR}/${name}.keep"
        rm -rf "${WORK:?}/tree/${name}"
        mv "${WORK}/kept" "${WORK}/tree/${name}"
    fi
done <<<"${pins}"

(cd "${WORK}/tree" && patch -s -p1 --no-backup-if-mismatch) <"${VENDOR}/pr-36665.diff"
for patch in "${VENDOR}"/patches/*.diff; do
    [ -e "${patch}" ] || continue
    if ! (cd "${WORK}/tree" && patch -s -p1 --no-backup-if-mismatch) <"${patch}"; then
        echo "scripts/deno-vendor-check.sh: ${patch} does not apply to the pinned release" >&2
        status=1
    fi
done

while read -r name _ _; do
    if [ ! -d "${VENDOR}/${name}" ]; then
        echo "scripts/deno-vendor-check.sh: README.md pins ${name}, which ${VENDOR} does not hold" >&2
        status=1
    elif ! diff -r "${WORK}/tree/${name}" "${VENDOR}/${name}" >"${WORK}/${name}.diff" 2>&1; then
        echo "scripts/deno-vendor-check.sh: ${VENDOR}/${name} differs from the crates.io release with atomic's changes applied:" >&2
        head -n 40 "${WORK}/${name}.diff" | sed 's/^/    /' >&2
        status=1
    fi
done <<<"${pins}"
[ "${status}" -eq 0 ] && echo "deno vendor: $(printf '%s\n' "${names}" | wc -l) crates are the pinned crates.io releases with atomic's changes applied"
exit "${status}"
