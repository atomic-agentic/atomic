#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
"""Reject console sources changed without a rebuild, and built console assets
changed by hand, without running npm.

console/tools/build.mjs writes crates/atomic/assets/console-manifest.json: the
SHA-256 of every file under console/ (but node_modules, .astro, dist and coverage), of
every file it built under crates/atomic/assets/console, and of the licence
files of the npm packages the build ships, under
crates/atomic/assets/console-licenses. Each set must be exactly what is
there, file for file, and every shipped package must have its licence file. CI's Console job also rebuilds the
assets in its pinned Node container and fails on any difference.
"""
import hashlib
import json
import sys
from pathlib import Path

root = Path(__file__).resolve().parents[1]
source_dir = root / 'console'
asset_dir = root / 'crates/atomic/assets/console'
license_dir = root / 'crates/atomic/assets/console-licenses'
NOT_SOURCE = {'node_modules', '.astro', 'dist', 'coverage'}
REBUILD = 'run npm run build in console/ (see console/README.md)'


def files(base, skip=frozenset()):
    found = {}
    for path in sorted(base.iterdir()):
        if path.name in skip:
            continue
        if path.is_symlink():
            sys.exit(f'{path.relative_to(root)} is a symbolic link; the console is built from files')
        if path.is_dir():
            found.update(files(path))
        elif path.is_file():
            found[path] = hashlib.sha256(path.read_bytes()).hexdigest()
        else:
            sys.exit(f'{path.relative_to(root)} is neither a file nor a directory')
    return found


manifest = json.loads((root / 'crates/atomic/assets/console-manifest.json').read_text())
for kind, base, rel, entries in [
    ('source', source_dir, root, manifest['sources']),
    ('asset', asset_dir, asset_dir, manifest['assets']),
    ('licence', license_dir, license_dir, manifest['licenses']),
]:
    have = {path.relative_to(rel).as_posix(): digest for path, digest in files(base, NOT_SOURCE if kind == 'source' else frozenset()).items()}
    if not entries:
        sys.exit(f'the console manifest lists no {kind} files')
    for name in sorted(set(entries) | set(have)):
        if name not in have:
            sys.exit(f'console {kind} {name} is in the manifest but not here; {REBUILD}')
        if name not in entries:
            sys.exit(f'console {kind} {name} is not in the manifest; {REBUILD}')
        if have[name] != entries[name]:
            sys.exit(f'console {kind} {name} differs from the build; {REBUILD}')
shipped = manifest.get('shipped') or {}
if not shipped:
    sys.exit('the console manifest lists no shipped npm packages')
for name, entry in shipped.items():
    file = name.removeprefix('@').replace('/', '-', 1) + '-LICENSE.txt'
    if file not in manifest['licenses'] or not entry.get('version') or not entry.get('license'):
        sys.exit(f'console package {name} has no version, licence or licence file in the manifest; {REBUILD}')
print('console sources and built assets match')
