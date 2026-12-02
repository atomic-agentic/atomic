#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
#
# Tests for the V8, SQLite, git-source and registry-version rules in scripts/lock-check.sh.
# The cases use small lockfiles and the repository's own lockfile.
#
#   scripts/lock-check-test.sh
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
WORK="$(mktemp -d)"
trap 'rm -rf "${WORK}"' EXIT
failures=0

package() {
    printf '\n[[package]]\nname = "%s"\nversion = "%s"\nsource = "%s"\n\n' "$1" "$2" "${3:-registry+https://github.com/rust-lang/crates.io-index}"
}
unused() {
    printf '\n[[patch.unused]]\nname = "%s"\nversion = "%s"\nsource = "git+https://example.invalid/rusty_v8.git"\n\n' "$1" "$2"
}
unbuilt() {
    printf '\n[[unbuilt]]\ncrate = "%s"\nversion = "%s"\nreason = "test"\n\n' "$1" "$2"
}

# expect pass|fail NAME LOCKFILE-CONTENT [V8-TOML-CONTENT]
expect() {
    local want="$1" name="$2"
    printf '%s' "$3" >"${WORK}/Cargo.lock"
    printf '%s' "${4:-}" >"${WORK}/v8.toml"
    local got=pass
    LOCK_CHECK_V8_TOML="${WORK}/v8.toml" "${ROOT}/scripts/lock-check.sh" v8 "${WORK}/Cargo.lock" >"${WORK}/out" 2>&1 || got=fail
    if [ "${got}" = "${want}" ]; then
        echo "ok   ${name}"
    else
        echo "FAIL ${name}: expected ${want}, got ${got}"
        sed 's/^/    /' "${WORK}/out"
        failures=$((failures + 1))
    fi
}

expect pass "no V8 at all" "$(package serde 1.0.0)"
expect pass "one V8 version" "$(package v8 150.4.0)"
expect fail "two V8 lines (150 and 152)" "$(package v8 150.4.0)$(package v8 152.2.0 git+https://example.invalid/rusty_v8.git)"
expect fail "one V8 version from two sources" "$(package v8 152.2.0)$(package v8 152.2.0 git+https://example.invalid/rusty_v8.git)"
expect fail "two versions of one V8 line" "$(package v8 150.4.0)$(package v8 150.5.0)"
expect fail "v8 and deno_v8's alternative v8x" "$(package v8 150.4.0)$(package v8x 149.4.0-rc.4)"
expect pass "a patch Cargo.lock records as unused is not built" "$(package v8 150.4.0)$(unused v8 152.2.0)"
expect pass "a second version listed as unbuilt" "$(package v8 150.4.0)$(package v8x 149.4.0-rc.4)" "$(unbuilt v8x 149.4.0-rc.4)"
expect fail "an unbuilt entry the lockfile no longer holds" "$(package v8 150.4.0)" "$(unbuilt v8x 149.4.0-rc.4)"
expect pass "the repository's own Cargo.lock and deps/v8.toml" "$(cat "${ROOT}/Cargo.lock")" "$(cat "${ROOT}/deps/v8.toml")"

# expect_sqlite EXIT-STATUS NAME LOCKFILE EXPECTED-OUTPUT-LINE...
expect_sqlite() {
    local want="$1" name="$2" lockfile="$3" got=0 matched=1 line
    shift 3
    "${ROOT}/scripts/lock-check.sh" sqlite "${lockfile}" >"${WORK}/out" 2>&1 || got=$?
    for line in "$@"; do
        grep -Fxq -- "${line}" "${WORK}/out" || matched=0
    done
    if [ "${got}" -eq "${want}" ] && [ "${matched}" -eq 1 ]; then
        echo "ok   ${name}"
    else
        echo "FAIL ${name}: expected status ${want} and matching output, got status ${got}"
        sed 's/^/    /' "${WORK}/out"
        failures=$((failures + 1))
    fi
}

sqlite_lock="${WORK}/Cargo.lock"
sqlite_registry="registry+https://github.com/rust-lang/crates.io-index"
sqlite_fork="git+https://example.invalid/sqlite.git"
sqlite="$(package libsqlite3-sys 0.39.1)"
sqlite_pass="SQLite: one libsqlite3-sys version (0.39.1) in"
sqlite_failure="scripts/lock-check.sh: ${sqlite_lock} must hold exactly one SQLite provider (libsqlite3-sys); found:"

expect_sqlite 0 "SQLite in the repository's own Cargo.lock" "${ROOT}/Cargo.lock" "${sqlite_pass} ${ROOT}/Cargo.lock"

printf '%s' "${sqlite}$(package rusqlite 0.39.0)$(unused sqlite3-src 0.7.0)" >"${sqlite_lock}"
expect_sqlite 0 "one SQLite provider with rusqlite and an unused provider patch" "${sqlite_lock}" "${sqlite_pass} ${sqlite_lock}"

printf '%s' "$(package serde 1.0.0)" >"${sqlite_lock}"
expect_sqlite 1 "no SQLite provider" "${sqlite_lock}" "${sqlite_failure}" "    (none)"

printf '%s' "${sqlite}$(package libsqlite3-sys 0.38.0)$(package rusqlite 0.39.0)" >"${sqlite_lock}"
expect_sqlite 1 "two libsqlite3-sys versions, with rusqlite" "${sqlite_lock}" "${sqlite_failure}" \
    "    libsqlite3-sys 0.38.0 ${sqlite_registry}" "    libsqlite3-sys 0.39.1 ${sqlite_registry}"

printf '%s' "${sqlite}$(package libsqlite3-sys 0.39.1 "${sqlite_fork}")" >"${sqlite_lock}"
expect_sqlite 1 "one libsqlite3-sys version from two sources" "${sqlite_lock}" "${sqlite_failure}" \
    "    libsqlite3-sys 0.39.1 ${sqlite_fork}" "    libsqlite3-sys 0.39.1 ${sqlite_registry}"

printf '%s' "${sqlite}$(package sqlite-wasm-rs 0.6.3)" >"${sqlite_lock}"
expect_sqlite 0 "native SQLite alongside the Wasm provider" "${sqlite_lock}" "${sqlite_pass} ${sqlite_lock}"

printf '%s' "$(package sqlite-wasm-rs 0.6.3)" >"${sqlite_lock}"
expect_sqlite 1 "only the Wasm SQLite provider" "${sqlite_lock}" "${sqlite_failure}" "    (none)"

for provider in sqlite3-src sqlite3-sys libsql-ffi; do
    printf '%s' "${sqlite}$(package "${provider}" 0.7.0)" >"${sqlite_lock}"
    expect_sqlite 1 "libsqlite3-sys plus ${provider}" "${sqlite_lock}" "${sqlite_failure}" \
        "    libsqlite3-sys 0.39.1 ${sqlite_registry}" "    ${provider} 0.7.0 ${sqlite_registry}"
done

printf '%s' "$(package sqlite3-src 0.7.0)" >"${sqlite_lock}"
expect_sqlite 1 "another SQLite provider alone" "${sqlite_lock}" "${sqlite_failure}" "    sqlite3-src 0.7.0 ${sqlite_registry}"

printf '[[package]]\nname = "libsqlite3-sys"\n' >"${sqlite_lock}"
expect_sqlite 1 "libsqlite3-sys without a version" "${sqlite_lock}" "${sqlite_failure}"

expect_sqlite 1 "SQLite lockfile path through a regular file" "${sqlite_lock}/child" \
    "scripts/lock-check.sh: cannot read SQLite package entries from ${sqlite_lock}/child"

# expect_git pass|fail NAME CODEX-LOCKFILE-CONTENT LOCKFILE-CONTENT
expect_git() {
    local want="$1" name="$2"
    printf '%s' "$3" >"${WORK}/codex.lock"
    printf '%s' "$4" >"${WORK}/Cargo.lock"
    local got=pass
    "${ROOT}/scripts/lock-check.sh" git "${WORK}/codex.lock" "${WORK}/Cargo.lock" >"${WORK}/out" 2>&1 || got=fail
    if [ "${got}" = "${want}" ]; then
        echo "ok   ${name}"
    else
        echo "FAIL ${name}: expected ${want}, got ${got}"
        sed 's/^/    /' "${WORK}/out"
        failures=$((failures + 1))
    fi
}

fork="git+https://example.invalid/crossterm?rev=aaaa#aaaa"
codex_lock="$(package crossterm 0.29.0 "${fork}")$(package serde 1.0.0)"
expect_git pass "a crate at Codex's git source" "${codex_lock}" "$(package crossterm 0.29.0 "${fork}")$(package serde 1.0.1)"
expect_git pass "a crate Codex takes from git, not built here" "${codex_lock}" "$(package serde 1.0.0)"
expect_git pass "a crate Codex takes from git, only an unused patch here" "${codex_lock}" "$(package serde 1.0.0)$(unused crossterm 0.29.0)"
expect_git fail "a crate Codex takes from git, from crates.io here" "${codex_lock}" "$(package crossterm 0.29.0)"
expect_git fail "a crate Codex takes from git, at another revision here" "${codex_lock}" "$(package crossterm 0.29.0 "git+https://example.invalid/crossterm?rev=bbbb#bbbb")"
expect_git fail "a crate Codex takes from git, from another repository here" "${codex_lock}" "$(package crossterm 0.29.0 "git+https://example.invalid/other?rev=aaaa#aaaa")"
expect_git fail "a crate Codex takes from git, with a second version from crates.io here" "${codex_lock}" "$(package crossterm 0.29.0 "${fork}")$(package crossterm 0.28.1)"

# expect_registry pass|fail NAME CODEX-LOCKFILE-CONTENT LOCKFILE-CONTENT EXCEPTIONS-CONTENT
expect_registry() {
    local want="$1" name="$2"
    printf '%s' "$3" >"${WORK}/codex.lock"
    printf '%s' "$4" >"${WORK}/Cargo.lock"
    printf '%s' "$5" >"${WORK}/exceptions.toml"
    local got=pass
    "${ROOT}/scripts/lock-check.sh" registry "${WORK}/codex.lock" "${WORK}/Cargo.lock" "${WORK}/exceptions.toml" >"${WORK}/out" 2>&1 || got=fail
    if [ "${got}" = "${want}" ]; then
        echo "ok   ${name}"
    else
        echo "FAIL ${name}: expected ${want}, got ${got}"
        sed 's/^/    /' "${WORK}/out"
        failures=$((failures + 1))
    fi
}
exception() {
    printf '\n[[exception]]\ncrate = "%s"\nversion = "%s"\nreason = "test"\n' "$1" "$2"
}

codex_lock="$(package libz-sys 1.1.29)$(package serde 1.0.0)"
expect_registry pass "Codex's own versions" "${codex_lock}" "$(package libz-sys 1.1.29)$(package serde 1.0.0)" ""
expect_registry pass "a crate Codex does not have" "${codex_lock}" "$(package libz-sys 1.1.29)$(package other 2.0.0)" ""
expect_registry fail "a version replacing Codex's, unlisted" "${codex_lock}" "$(package libz-sys 1.1.33)" ""
expect_registry pass "a version replacing Codex's, listed" "${codex_lock}" "$(package libz-sys 1.1.33)" "$(exception libz-sys 1.1.33)"
expect_registry fail "a second version beside Codex's, unlisted" "${codex_lock}" "$(package libz-sys 1.1.29)$(package libz-sys 1.1.33)" ""
expect_registry fail "a listed replacement of another version than the one locked" "${codex_lock}" "$(package libz-sys 1.1.34)" "$(exception libz-sys 1.1.33)"
expect_registry fail "an exception that no longer differs" "${codex_lock}" "$(package libz-sys 1.1.29)" "$(exception libz-sys 1.1.33)"

[ "${failures}" -eq 0 ] && echo "lock-check V8, SQLite, git-source and registry rules: all cases pass"
exit "$([ "${failures}" -eq 0 ] && echo 0 || echo 1)"
