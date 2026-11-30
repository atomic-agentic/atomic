#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
#
# Check that every registry crate atomic shares with Codex resolves to a
# version Codex's own Cargo.lock has at the pinned revision, unless
# deps/lock-exceptions.toml lists the difference with a reason; that every
# crate Codex's lockfile resolves from git, such as the forks Codex's patch
# block pins, resolves here only to a version and source Codex's lockfile
# has for it; that Cargo.lock holds at most one built V8 version
# (deps/v8.toml); and that it holds one native SQLite provider, libsqlite3-sys.
# The SQLite check also counts sqlite3-src, sqlite3-sys and libsql-ffi as
# native providers. rusqlite declares sqlite-wasm-rs for the unknown Wasm OS,
# which Cargo includes in the lockfile alongside native dependencies.
#
#   scripts/lock-check.sh                 # all four checks
#   scripts/lock-check.sh git CODEX_LOCK LOCKFILE
#                                         # only the git-source check, of
#                                         # LOCKFILE against CODEX_LOCK
#   scripts/lock-check.sh registry CODEX_LOCK LOCKFILE EXCEPTIONS
#                                         # only the registry-version check,
#                                         # of LOCKFILE against CODEX_LOCK
#   scripts/lock-check.sh v8 [LOCKFILE]   # only the V8 check, of LOCKFILE
#   scripts/lock-check.sh sqlite [LOCKFILE]
#                                         # only the SQLite check
#   scripts/lock-check.sh v8-built        # each V8 version deps/v8.toml lists
#                                         # as unbuilt stays out of the build
#                                         # graph (needs cargo: scripts/dev.sh)
#   scripts/lock-check.sh kept-out        # no crate deps/kept-out.toml lists is
#                                         # in the build graph (needs cargo:
#                                         # scripts/dev.sh)
#
# Codex's lockfile is read from CODEX_SRC (a clone of the Codex repository deps/codex.toml names) when set,
# otherwise downloaded at the pinned revision.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
# The tests (scripts/lock-check-test.sh) point this at their own list.
V8_TOML="${LOCK_CHECK_V8_TOML:-${ROOT}/deps/v8.toml}"

# "crate version" for each [[unbuilt]] entry in deps/v8.toml.
v8_unbuilt() {
    awk '
        /^\[/ { unbuilt = ($0 == "[[unbuilt]]"); crate = "" }
        unbuilt && /^crate = / { gsub(/"/, "", $3); crate = $3 }
        unbuilt && /^version = / && crate != "" { gsub(/"/, "", $3); print crate, $3 }
    ' "${V8_TOML}" | sort -u
}

# Fails when LOCKFILE holds two V8 builds that are not listed as unbuilt. A
# build is a V8 binding crate (v8, or deno_v8's alternative v8x) at one
# version from one source, so one version from two sources is two builds;
# entries under [[patch.unused]] are not in the graph.
v8_check() {
    local lockfile="$1" builds unbuilt built status=0
    # "name version source" for each V8 package; "-" for a package with no source.
    builds="$(awk '
        function flush() { if (name == "v8" || name == "v8x") print name, version, (source == "" ? "-" : source) }
        /^\[\[/ { if (in_package) flush(); in_package = ($0 == "[[package]]"); name = version = source = "" }
        in_package && /^name = / { gsub(/"/, "", $3); name = $3 }
        in_package && /^version = / { gsub(/"/, "", $3); version = $3 }
        in_package && /^source = / { gsub(/"/, "", $3); source = $3 }
        END { if (in_package) flush() }
    ' "${lockfile}" | sort -u)"
    unbuilt="$(v8_unbuilt)"
    built="$(printf '%s\n' "${builds}" | sed '/^$/d' | while read -r name version source; do
        printf '%s\n' "${unbuilt}" | grep -qxF "${name} ${version}" || echo "${name} ${version} ${source}"
    done | sort -u)"
    if [ "$(printf '%s\n' "${built}" | sed '/^$/d' | wc -l)" -gt 1 ]; then
        echo "scripts/lock-check.sh: ${lockfile} holds more than one V8 build, and two V8 builds cannot be linked into one binary:" >&2
        printf '%s\n' "${builds}" | sed 's/^/    /' >&2
        echo "  converge on one version, or list a locked-but-unbuilt version in deps/v8.toml (see deps/README.md)" >&2
        status=1
    fi
    while read -r name version; do
        [ -n "${name}" ] || continue
        if ! printf '%s\n' "${builds}" | grep -qF "${name} ${version} "; then
            echo "scripts/lock-check.sh: deps/v8.toml lists ${name} ${version}, which ${lockfile} no longer holds; remove it" >&2
            status=1
        fi
    done <<<"${unbuilt}"
    [ "${status}" -eq 0 ] && echo "V8: $(printf '%s\n' "${built}" | sed '/^$/d' | wc -l) built version(s) in ${lockfile}, $(printf '%s\n' "${unbuilt}" | sed '/^$/d' | wc -l) locked but unbuilt"
    return "${status}"
}

# "name version source" for each [[package]] in a lockfile; "-" for a package
# with no source (a path dependency). Entries under [[patch.unused]] are not
# in the graph.
packages() {
    awk '
        function flush() { if (name != "") print name, version, (source == "" ? "-" : source) }
        /^\[\[/ { if (in_package) flush(); in_package = ($0 == "[[package]]"); name = version = source = "" }
        in_package && /^name = / { gsub(/"/, "", $3); name = $3 }
        in_package && /^version = / { gsub(/"/, "", $3); version = $3 }
        in_package && /^source = / { gsub(/"/, "", $3); source = $3 }
        END { if (in_package) flush() }
    ' "$1" | sort -u
}

# Check the SQLite providers named above in the resolved package entries.
sqlite_check() {
    local lockfile="$1" locked
    if ! locked="$(packages "${lockfile}")"; then
        echo "scripts/lock-check.sh: cannot read SQLite package entries from ${lockfile}" >&2
        return 1
    fi
    awk -v lockfile="${lockfile}" '
        $1 ~ /^(libsqlite3-sys|sqlite3-src|sqlite3-sys|libsql-ffi)$/ {
            builds[++count] = $0
        }
        $1 == "libsqlite3-sys" && NF == 3 { version = $2 }
        END {
            if (count == 1 && version != "") {
                printf "SQLite: one libsqlite3-sys version (%s) in %s\n", version, lockfile
                exit 0
            }
            printf "scripts/lock-check.sh: %s must hold exactly one SQLite provider (libsqlite3-sys); found:\n", lockfile > "/dev/stderr"
            if (count == 0) print "    (none)" > "/dev/stderr"
            for (i = 1; i <= count; i++) print "    " builds[i] > "/dev/stderr"
            exit 1
        }
    ' <<<"${locked}"
}

# Fails when LOCKFILE resolves a crate that CODEX_LOCK resolves from git to
# anything CODEX_LOCK does not have for that crate: another revision or
# repository, crates.io, a path, or another version. A crate CODEX_LOCK
# resolves from git is one Codex takes from a fork or a pinned commit, and
# its lockfile is what Codex tested; one LOCKFILE does not hold at all is
# not built, and is no difference.
git_check() {
    local codex_lock="$1" lockfile="$2" codex status=0 checked=0
    codex="$(packages "${codex_lock}")"
    while read -r name; do
        [ -n "${name}" ] || continue
        while read -r _ version source; do
            [ -n "${version}" ] || continue
            if ! awk -v n="${name}" -v v="${version}" -v s="${source}" '$1 == n && $2 == v && $3 == s { found = 1 } END { exit !found }' <<<"${codex}"; then
                echo "scripts/lock-check.sh: ${lockfile} resolves ${name} ${version} from ${source}, but Codex's lockfile resolves ${name} only from git, as:" >&2
                awk -v n="${name}" '$1 == n { print "    " $2, $3 }' <<<"${codex}" >&2
                status=1
            fi
            checked=$((checked + 1))
        done < <(packages "${lockfile}" | awk -v n="${name}" '$1 == n')
    done < <(awk '$3 ~ /^git\+/ { print $1 }' <<<"${codex}" | sort -u)
    [ "${status}" -eq 0 ] && echo "git sources: ${checked} package(s) of crates Codex resolves from git, each at Codex's version and source"
    return "${status}"
}

# The crates deps/kept-out.toml lists. The tests point this at their own list.
KEPT_OUT_TOML="${LOCK_CHECK_KEPT_OUT_TOML:-${ROOT}/deps/kept-out.toml}"

# Proves no crate deps/kept-out.toml lists is in the graph cargo builds, for
# every workspace feature and target. A crate the lockfile does not hold at
# all is out of the graph too.
kept_out() {
    local status=0 output count=0
    while read -r name; do
        [ -n "${name}" ] || continue
        count=$((count + 1))
        if output="$(cargo tree --manifest-path "${ROOT}/Cargo.toml" --locked --workspace --all-features --target all \
            -e normal,build,dev -i "${name}" 2>&1)"; then
            if ! grep -q "nothing to print" <<<"${output}"; then
                echo "scripts/lock-check.sh: deps/kept-out.toml keeps ${name} out of the build, but the build graph includes it:" >&2
                grep -v '^warning: patch\|^help:' <<<"${output}" | head -n 20 | sed 's/^/    /' >&2
                status=1
            fi
        elif ! grep -q "did not match any packages" <<<"${output}"; then
            echo "scripts/lock-check.sh: cargo tree failed for ${name}:" >&2
            printf '%s\n' "${output}" | sed 's/^/    /' >&2
            status=1
        fi
    done < <(sed -n 's/^crate = "\(.*\)"$/\1/p' "${KEPT_OUT_TOML}")
    if [ "${count}" -eq 0 ]; then
        echo "scripts/lock-check.sh: ${KEPT_OUT_TOML} lists no crate" >&2
        status=1
    fi
    [ "${status}" -eq 0 ] && echo "kept out: none of the ${count} crate(s) deps/kept-out.toml lists is in the build graph"
    return "${status}"
}

# Proves each version deps/v8.toml lists as unbuilt is outside the graph cargo
# builds, for every workspace feature and target.
v8_built() {
    local status=0 output
    while read -r name version; do
        [ -n "${name}" ] || continue
        # A locked package outside the graph prints nothing (or, on older
        # cargo, matches no package); one in the graph prints its tree.
        if output="$(cargo tree --manifest-path "${ROOT}/Cargo.toml" --locked --workspace --all-features --target all \
            -e normal,build,dev -i "${name}@${version}" 2>&1)"; then
            if ! grep -q "nothing to print" <<<"${output}"; then
                echo "scripts/lock-check.sh: deps/v8.toml lists ${name} ${version} as unbuilt, but the build graph includes it:" >&2
                grep -v '^warning: patch\|^help:\|^ \{6\}' <<<"${output}" | sed 's/^/    /' >&2
                status=1
            fi
        elif ! grep -q "did not match any packages" <<<"${output}"; then
            echo "scripts/lock-check.sh: cargo tree failed for ${name} ${version}:" >&2
            printf '%s\n' "${output}" | sed 's/^/    /' >&2
            status=1
        fi
    done <<<"$(v8_unbuilt)"
    [ "${status}" -eq 0 ] && echo "V8: every version deps/v8.toml lists as unbuilt stays out of the build graph"
    return "${status}"
}

# "name version" for every package from the crates.io registry.
registry() {
    awk '
        /^\[\[package\]\]/ { name = ""; version = "" }
        /^name = / { gsub(/"/, "", $3); name = $3 }
        /^version = / { gsub(/"/, "", $3); version = $3 }
        /^source = "registry\+/ { print name, version }
    ' "$1" | sort -u
}

# Fails when LOCKFILE resolves a registry crate Codex's lockfile also has to
# a version CODEX_LOCK lacks, whether beside Codex's version or in place of
# it, unless EXCEPTIONS lists that crate and version; and when EXCEPTIONS
# lists one that no longer differs.
registry_check() {
    local codex_lock="$1" lockfile="$2" exceptions="$3" label="$4" status=0 dir
    dir="$(mktemp -d)"
    registry "${codex_lock}" >"${dir}/codex.txt"
    registry "${lockfile}" >"${dir}/atomic.txt"
    awk '
        /^crate = / { gsub(/"/, "", $3); crate = $3 }
        /^version = / { gsub(/"/, "", $3); print crate, $3 }
    ' "${exceptions}" | sort -u >"${dir}/allowed.txt"
    # Crates both lockfiles have, then atomic's versions of them that Codex lacks.
    cut -d' ' -f1 "${dir}/codex.txt" | sort -u >"${dir}/codex-names.txt"
    awk 'NR == FNR { shared[$1] = 1; next } ($1 in shared)' "${dir}/codex-names.txt" "${dir}/atomic.txt" \
        | comm -23 - "${dir}/codex.txt" >"${dir}/differs.txt"
    while read -r name version; do
        if ! grep -qxF "${name} ${version}" "${dir}/allowed.txt"; then
            echo "scripts/lock-check.sh: ${name} ${version} is not in Codex's lockfile at ${label}; pin it to Codex's version or list it in deps/lock-exceptions.toml" >&2
            status=1
        fi
    done <"${dir}/differs.txt"
    while read -r name version; do
        if ! grep -qxF "${name} ${version}" "${dir}/differs.txt"; then
            echo "scripts/lock-check.sh: deps/lock-exceptions.toml lists ${name} ${version}, which no longer differs; remove it" >&2
            status=1
        fi
    done <"${dir}/allowed.txt"
    [ "${status}" -eq 0 ] && echo "lockfile: $(wc -l <"${dir}/differs.txt") listed differences from Codex ${label}, none unlisted"
    rm -rf "${dir:?}"
    return "${status}"
}

case "${1:-}" in
    v8) v8_check "${2:-${ROOT}/Cargo.lock}"; exit ;;
    sqlite) sqlite_check "${2:-${ROOT}/Cargo.lock}"; exit ;;
    git) git_check "${2:?usage: scripts/lock-check.sh git CODEX_LOCK LOCKFILE}" "${3:?usage: scripts/lock-check.sh git CODEX_LOCK LOCKFILE}"; exit ;;
    registry) registry_check "${2:?usage: scripts/lock-check.sh registry CODEX_LOCK LOCKFILE EXCEPTIONS}" "${3:?usage: scripts/lock-check.sh registry CODEX_LOCK LOCKFILE EXCEPTIONS}" "${4:?usage: scripts/lock-check.sh registry CODEX_LOCK LOCKFILE EXCEPTIONS}" "${2}"; exit ;;
    v8-built) v8_built; exit ;;
    kept-out) kept_out; exit ;;
    '') ;;
    *) echo "usage: scripts/lock-check.sh [git CODEX_LOCK LOCKFILE | registry CODEX_LOCK LOCKFILE EXCEPTIONS | v8 [LOCKFILE] | sqlite [LOCKFILE] | v8-built | kept-out]" >&2; exit 2 ;;
esac
REV="$(sed -n 's/^rev = "\(.*\)"$/\1/p' "${ROOT}/deps/codex.toml" | head -n1)"
REPOSITORY="$(sed -n 's/^repository = "\(.*\)"$/\1/p' "${ROOT}/deps/codex.toml" | head -n1)"
WORK="$(mktemp -d)"
trap 'rm -rf "${WORK}"' EXIT

if [ -n "${CODEX_SRC:-}" ]; then
    git -C "${CODEX_SRC}" show "${REV}:codex-rs/Cargo.lock" >"${WORK}/codex.lock"
else
    curl -fsSL --retry 3 -o "${WORK}/codex.lock" "https://raw.githubusercontent.com/${REPOSITORY#https://github.com/}/${REV}/codex-rs/Cargo.lock"
fi

status=0
registry_check "${WORK}/codex.lock" "${ROOT}/Cargo.lock" "${ROOT}/deps/lock-exceptions.toml" "${REV}" || status=1
git_check "${WORK}/codex.lock" "${ROOT}/Cargo.lock" || status=1
v8_check "${ROOT}/Cargo.lock" || status=1
sqlite_check "${ROOT}/Cargo.lock" || status=1
exit "${status}"
