#!/usr/bin/env python3
"""Collect source notices for the locked normal dependency graph of the Apple SDK."""
from collections import defaultdict
import hashlib
import json
from pathlib import Path
import re
import subprocess
import sys
from urllib.parse import urlparse

ROOT = Path(__file__).resolve().parents[1]
UPSTREAM = ROOT / "licenses/sdk"
TARGETS = ("aarch64-apple-darwin", "x86_64-apple-darwin", "aarch64-apple-ios",
           "aarch64-apple-ios-sim", "x86_64-apple-ios")
LICENSE_NAME = re.compile(r"^(license|licence|copying|notice|copyright)([._-].+)?$", re.I)


def dependencies():
    packages = {}
    for target in TARGETS:
        metadata = json.loads(subprocess.check_output(
            ["cargo", "metadata", "--locked", "--format-version", "1", "--features", "vapor-app-core/native-session", "--filter-platform", target], cwd=ROOT))
        index = {p["id"]: p for p in metadata["packages"]}
        graph = {n["id"]: n for n in metadata["resolve"]["nodes"]}
        pending = [next(key for key, p in index.items() if p["name"] == "vapor-app-core")]
        seen = set()
        while pending:
            key = pending.pop()
            if key in seen:
                continue
            seen.add(key)
            packages[key] = index[key]
            pending.extend(d["pkg"] for d in graph[key]["deps"]
                           if any(k["kind"] is None for k in d["dep_kinds"]))
    return sorted(packages.values(), key=lambda p: (p["name"], p["version"]))


def license_files(package, sources):
    if package["source"] is None:
        return [("LICENSE", ROOT / "LICENSE")]
    root = Path(package["manifest_path"]).parent
    files = {p for p in root.rglob("*") if LICENSE_NAME.fullmatch(p.name) and p.is_file() and not p.is_symlink()}
    if package["license_file"]:
        files.add(root / package["license_file"])
    items = [(str(p.relative_to(root)), p) for p in sorted(files)]
    if any(p.parent == root for p in files):
        return items
    # Some crates only ship the license in the enclosing source repository. Keep its
    # exact release revision in-tree so packaging does not depend on a mutable web URL.
    repo = "/".join(urlparse(package["repository"]).path.strip("/").split("/")[:2]).removesuffix(".git")
    pinned = sources.get(repo)
    revision = json.loads((root / ".cargo_vcs_info.json").read_text())["git"]["sha1"]
    if not pinned or pinned["revision"] != revision:
        raise ValueError(f"Missing license for {package['name']} at {revision}")
    return items + [(f"{repo}@{revision}/{name}", UPSTREAM / repo.replace("/", "--") / name)
                    for name in pinned["licenses"]]


def main():
    sources = json.loads((UPSTREAM / "sources.json").read_text())
    texts = {}
    entries = []
    for package in dependencies():
        component = f"{package['name']} {package['version']}"
        docs = defaultdict(list)
        for name, path in license_files(package, sources):
            content = path.read_text(encoding="utf-8").strip()
            digest = hashlib.sha256(content.encode()).hexdigest()
            docs[digest].append(name)
            texts[digest] = content
        entries.append(f"{component} — {package['license']}\n" +
                       "\n".join(f"  {', '.join(names)} [{key}]" for key, names in docs.items()))
    result = ["VaporAppCore SDK licenses and notices", *entries]
    result.extend(f"[{key}]\n{value}" for key, value in sorted(texts.items()))
    output = Path(sys.argv[1])
    output.write_text("\n\n".join(result) + "\n")


if __name__ == "__main__":
    main()
