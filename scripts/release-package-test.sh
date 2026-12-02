#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
#
# Tests for the armed-binary check in scripts/release-package.sh: a binary
# with the crash tests' failpoints, or the test-only compiler dispatch,
# compiled in, or one holding the checkout's path, is
# refused before anything is packaged, and one without them
# gets past the check. A stand-in for cargo
# stops the script right after it; no toolchain is needed.
#
#   scripts/release-package-test.sh
set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
WORK="$(mktemp -d)" || exit 1
trap 'rm -rf "${WORK}"' EXIT
failures=0
TRIPLE="x86_64-unknown-linux-gnu"

mkdir -p "${WORK}/bin" "${WORK}/repo/scripts" "${WORK}/repo/target/${TRIPLE}/release"
cp "${ROOT}/scripts/release-package.sh" "${WORK}/repo/scripts/"
printf '#!/bin/sh\necho "the stand-in cargo was reached" >&2\nexit 3\n' >"${WORK}/bin/cargo"
chmod +x "${WORK}/bin/cargo"
BIN="${WORK}/repo/target/${TRIPLE}/release/atomic"

# package <binary content>: sets `code` and `out`.
package() {
    printf '%s' "$1" >"${BIN}"
    chmod +x "${BIN}"
    out="$(PATH="${WORK}/bin:${PATH}" "${WORK}/repo/scripts/release-package.sh" "${TRIPLE}" 2>&1)"
    code=$?
}

package $'\x7fELF...ATOMIC_FAILPOINT_LOG...'
if [ "${code}" -eq 0 ] || ! grep -q "has crash-test failpoints compiled in" <<<"${out}" ||
    grep -q "stand-in cargo was reached" <<<"${out}"; then
    echo "FAIL an armed binary was not refused first: exit ${code}: ${out}" >&2
    failures=$((failures + 1))
fi

package $'\x7fELF...ATOMIC_COMPILER_TEST_DISPATCH...'
if [ "${code}" -eq 0 ] || ! grep -q "has the compiler-in-tests feature compiled in" <<<"${out}" ||
    grep -q "stand-in cargo was reached" <<<"${out}"; then
    echo "FAIL a binary with the test compiler dispatch was not refused first: exit ${code}: ${out}" >&2
    failures=$((failures + 1))
fi

package "ELF...${WORK}/repo/third_party/deno/deno_fetch/22_body.js..."
if [ "${code}" -eq 0 ] || ! grep -q "holds the checkout's path ${WORK}/repo;" <<<"${out}" ||
    grep -q "stand-in cargo was reached" <<<"${out}"; then
    echo "FAIL a binary holding the checkout's path was not refused first: exit ${code}: ${out}" >&2
    failures=$((failures + 1))
fi

package $'\x7fELF...an ordinary release binary.../atomic/crates/x.rs.../cargo/registry/src/y.rs...'
if grep -q "compiled in" <<<"${out}" || ! grep -q "stand-in cargo was reached" <<<"${out}"; then
    echo "FAIL an unarmed binary did not get past the check: exit ${code}: ${out}" >&2
    failures=$((failures + 1))
fi

if [ "${failures}" -ne 0 ]; then
    exit 1
fi
# Exercise the normal ZIP and SBOM paths with four distinguishable fixture
# binaries. Only cargo's package ID and CycloneDX metadata are supplied.
set -e
repo="${WORK}/repo"
TRIPLE=x86_64-pc-windows-msvc
release="${repo}/target/${TRIPLE}/release"
mkdir -p "${release}" "${repo}/crates/atomic" "${repo}/crates/atomic-core/assets" "${repo}/deps"
cp "${ROOT}/scripts/sbom.sh" "${repo}/scripts/"
cp "${ROOT}/crates/atomic-core/assets/manifest.json" "${repo}/crates/atomic-core/assets/"
cp "${ROOT}"/{LICENSE,NOTICE,THIRD-PARTY-NOTICES.md} "${repo}/"
cp "${ROOT}"/crates/atomic-core/assets/*LICENSE* "${repo}/crates/atomic-core/assets/"
mkdir -p "${repo}/crates/atomic/assets"
cp "${ROOT}/crates/atomic/assets/console-manifest.json" "${repo}/crates/atomic/assets/"
cp -R "${ROOT}/crates/atomic/assets/console-licenses" "${repo}/crates/atomic/assets/"
touch "${repo}/deps/forks.toml"
# A lockfile with no V8, so the SBOM lists no V8 archive.
touch "${repo}/Cargo.lock"
for program in atomic codex-command-runner codex-windows-sandbox-setup codex-windows-sandbox-service; do
    echo "fixture: ${program}" >"${release}/${program}.exe"
    chmod +x "${release}/${program}.exe"
done
cat >"${WORK}/bin/cargo" <<'SH'
#!/bin/sh
case "$1" in
    pkgid) echo 'atomic-agentic@0.1.0';;
    cyclonedx) echo '{"metadata":{"component":{"bom-ref":"pkg:atomic","components":[{"name":"atomic","type":"application"}]}},"components":[],"dependencies":[]}' >atomic-agentic.cdx.json;;
    *) exit 1;;
esac
SH
export SOURCE_DATE_EPOCH=1700000000
export PATH="${WORK}/bin:${PATH}"
"${repo}/scripts/release-package.sh" "${TRIPLE}"
dist="${repo}/target/dist"
prefix="atomic-0.1.0-${TRIPLE}"
cp "${dist}/${prefix}.zip" "${WORK}/first.zip"
"${repo}/scripts/release-package.sh" "${TRIPLE}"
cmp "${WORK}/first.zip" "${dist}/${prefix}.zip"
(cd "${dist}" && sha256sum -c ./*.sha256)
python3 -I - "${dist}" "${prefix}" "${ROOT}/crates/atomic-core/assets/mdx-runtime.json" <<'PYZIP'
import hashlib, json, pathlib, sys, zipfile
dist, prefix = pathlib.Path(sys.argv[1]), sys.argv[2]
doc = json.loads((dist / (prefix + ".cdx.json")).read_text())
app, = doc["metadata"]["component"]["components"]
files = {c["name"]: c for c in doc["components"] if c["name"].endswith(".exe")}
assert set(files) == {"codex-command-runner.exe", "codex-windows-sandbox-setup.exe", "codex-windows-sandbox-service.exe"}
files["atomic.exe"] = app
with zipfile.ZipFile(dist / (prefix + ".zip")) as archive:
    for name, component in files.items():
        payload = archive.read(prefix + "/" + name)
        assert payload == ("fixture: " + name[:-4] + "\n").encode(), name
        assert component["hashes"] == [{"alg": "SHA-256", "content": hashlib.sha256(payload).hexdigest()}], name
    for name in ("LICENSE", "NOTICE", "THIRD-PARTY-NOTICES.md"):
        assert archive.read(prefix + "/" + name)
    assert any(n.startswith(prefix + "/licenses/") for n in archive.namelist())
    assert prefix + "/licenses/MDX-LICENSES.txt" in archive.namelist()
    assert prefix + "/licenses/console/react-LICENSE.txt" in archive.namelist()
    assert prefix + "/licenses/console/Inter-LICENSE.txt" in archive.namelist()
npm = {c["name"]: c for c in doc["components"] if c.get("purl", "").startswith("pkg:npm/")}
bundled = {(c["name"], c["version"]) for c in doc["components"] if c.get("purl", "").startswith("pkg:npm/")}
assert {("@mdx-js/mdx", "3.1.1"), ("react", "19.2.0"), ("zod", "4.1.12")} <= bundled
runtime, = (c for c in doc["components"] if c["name"] == "mdx-runtime.json")
assert runtime["hashes"] == [{"alg": "SHA-256", "content": hashlib.sha256(pathlib.Path(sys.argv[3]).read_bytes()).hexdigest()}]
assert npm["react"]["licenses"] == [{"license": {"id": "MIT"}}], npm.get("react")
assert npm["@fontsource-variable/funnel-sans"]["licenses"] == [{"license": {"id": "OFL-1.1"}}]
assert any(c["name"] == "console/server/server.tsx" and c["hashes"] for c in doc["components"])
PYZIP
echo "release-package tests passed" >&2
