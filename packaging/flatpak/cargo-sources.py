#!/usr/bin/env python3
"""Write cargo-sources.json for the Flatpak build from Cargo.lock.

Flathub builds without network, so flatpak-builder downloads every crate
first and cargo builds from that vendor folder. Run this after Cargo.lock
changes:

    python3 packaging/flatpak/cargo-sources.py

Only crates.io dependencies are supported (Still has no git dependencies).
"""

import json
import pathlib
import sys
import tomllib

ROOT = pathlib.Path(__file__).resolve().parents[2]
CRATES_IO = "registry+https://github.com/rust-lang/crates.io-index"

lock = tomllib.loads((ROOT / "Cargo.lock").read_text())
sources = []
for pkg in lock["package"]:
    src = pkg.get("source")
    if src is None:
        continue  # Still itself
    if src != CRATES_IO:
        sys.exit(f"{pkg['name']}: unsupported source {src}")
    name, version, sha = pkg["name"], pkg["version"], pkg["checksum"]
    dest = f"cargo/vendor/{name}-{version}"
    sources.append({
        "type": "archive",
        "archive-type": "tar-gzip",
        "url": f"https://static.crates.io/crates/{name}/{name}-{version}.crate",
        "sha256": sha,
        "dest": dest,
    })
    sources.append({
        "type": "inline",
        "contents": json.dumps({"package": sha, "files": {}}),
        "dest": dest,
        "dest-filename": ".cargo-checksum.json",
    })
sources.append({
    "type": "inline",
    "contents": '[source.vendored-sources]\ndirectory = "cargo/vendor"\n\n'
    '[source.crates-io]\nreplace-with = "vendored-sources"\n',
    "dest": "cargo",
    "dest-filename": "config.toml",
})

out = ROOT / "packaging/flatpak/cargo-sources.json"
out.write_text(json.dumps(sources, indent=2) + "\n")
print(f"{out.relative_to(ROOT)}: {len(sources) // 2} crates")
