#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
#
# deny.toml's graph covers every target atomic is released for, so a crate
# built for one of them alone has its licence checked:
#
# 1. each target release.yml builds and scripts/release-package.sh packages is
#    in deny.toml's [graph] targets;
# 2. with winsplit, a crate built for Windows only, given a licence deny.toml
#    does not allow, `cargo deny check licenses` fails and names it;
# 3. and with the Windows target left out of the graph, the same check passes,
#    so it is the Windows target that makes the check see it.
#
#   scripts/deny-targets-test.sh
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "${ROOT}"
WORK="$(mktemp -d)"
trap 'rm -rf "${WORK}"' EXIT
failures=0
fail() {
    echo "FAIL $*" >&2
    failures=$((failures + 1))
}

# 1. Every release target is in the graph.
released="$(grep -oE '(x86_64|aarch64)-[a-z0-9_]+-[a-z0-9_]+(-[a-z0-9_]+)?' .github/workflows/release.yml | sort -u)"
if [[ -z "${released}" ]]; then
    fail "no release target found in .github/workflows/release.yml"
fi
targets="$(grep -E '^targets = ' deny.toml || true)"
for target in ${released}; do
    if [[ "${targets}" != *"\"${target}\""* ]]; then
        fail "${target} is released but not in deny.toml's [graph] targets: ${targets}"
    fi
done

# A crate built for Windows only, given a licence deny.toml does not allow.
crate=winsplit
if ! grep -q "^name = \"${crate}\"$" Cargo.lock; then
    fail "${crate} is no longer in Cargo.lock; name another crate built for Windows only"
fi
cp deny.toml "${WORK}/deny.toml"
cat >>"${WORK}/deny.toml" <<EOF

[[licenses.clarify]]
crate = "${crate}"
expression = "GPL-3.0-only"
license-files = []
EOF

# 2. The licence check sees it, and fails naming it.
if out="$(cargo deny --locked --config "${WORK}/deny.toml" check licenses 2>&1)"; then
    fail "cargo deny passed a Windows-only crate with a disallowed licence"
elif [[ "${out}" != *"${crate}"* || "${out}" != *"GPL-3.0-only"* ]]; then
    fail "cargo deny failed, but not for ${crate}'s licence: ${out: -2000}"
fi

# 3. The control: without the Windows target the graph leaves it out.
sed -i -E '/^targets = /s/, *"x86_64-pc-windows-msvc"//' "${WORK}/deny.toml"
if grep -q 'x86_64-pc-windows-msvc' <(grep -E '^targets = ' "${WORK}/deny.toml"); then
    fail "could not leave the Windows target out of the control's graph"
elif ! out="$(cargo deny --locked --config "${WORK}/deny.toml" check licenses 2>&1)"; then
    fail "without the Windows target the check still failed, so it is not the target that finds ${crate}: ${out: -2000}"
fi

if [[ "${failures}" -ne 0 ]]; then
    exit 1
fi
echo "deny targets: every release target is in the graph, and a Windows-only crate's licence is checked"
