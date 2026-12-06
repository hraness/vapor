#!/usr/bin/env python3
"""Sign a new official package revision or verify the Git-backed registry without private keys."""
import argparse
import hashlib
import json
import re
import subprocess
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
REGISTRY = ROOT / "registry"
PLUGINS = {
    "@vapor/bonsai-namer": ("bonsai-namer.ts", ["name_task", "session.row.leading_visual"], ["session-art"], ["session-art"], ["llm.local", "image.icon"]),
    "@vapor/forum": ("forum-plugin.ts", ["workspace.pages"], [], [], []),
}

def json_bytes(value):
    return json.dumps(value, ensure_ascii=False, separators=(",", ":")).encode("utf-8")

def message(bundle):
    p = bundle["permissions"]
    ordered = {k: p[k] for k in ("storage", "facets_read", "facets_write", "ml", "network", "ui_slots")}
    return json_bytes(["vapor-vpkg-v1", bundle["id"], bundle["version"], ordered, bundle["source"]])

def openssl(*args):
    return subprocess.run(["openssl", *map(str,args)], check=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE).stdout

def validate_index(registry, key):
    index = json.loads((registry / "index.json").read_text())
    if index["schema"] != 1: raise ValueError("unsupported index")
    seen = set()
    with tempfile.TemporaryDirectory() as tmp:
        workspace = Path(tmp)
        pub = workspace / "publisher.der"
        pub.write_bytes(bytes.fromhex("302a300506032b6570032100" + key))
        for entry in index["packages"]:
            identity = (entry["id"],entry["version"])
            if identity in seen or identity[0] not in PLUGINS or not re.fullmatch(r"(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)", identity[1]):
                raise ValueError("invalid or duplicate package identity")
            seen.add(identity)
            digest = entry["sha256"]
            if not re.fullmatch(r"[0-9a-f]{64}",digest): raise ValueError("invalid digest")
            raw = (registry / "blobs" / (digest + ".vpkg")).read_bytes()
            if not (0 < len(raw) == entry["bytes"] <= 512 * 1024) or hashlib.sha256(raw).hexdigest() != digest or entry["publisher"] != key:
                raise ValueError("package digest, size or publisher mismatch")
            bundle = json.loads(raw)
            if (bundle["id"],bundle["version"]) != identity: raise ValueError("bundle identity mismatch")
            (workspace / "signed").write_bytes(message(bundle))
            (workspace / "signature").write_bytes(bytes.fromhex(bundle["signature"]))
            openssl("pkeyutl", "-verify", "-pubin", "-keyform", "DER", "-inkey", pub,
                    "-rawin", "-in", workspace/"signed", "-sigfile", workspace/"signature")
        if {p[0] for p in seen} != set(PLUGINS): raise ValueError("missing first-party plugin")

def sign_registry(registry, key, version, signing_key, source_dir, selected):
    if not re.fullmatch(r"(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)",version):
        raise ValueError("expected stable version")
    pub = openssl("pkey", "-in", signing_key, "-pubout", "-outform", "DER")
    if pub != bytes.fromhex("302a300506032b6570032100" + key): raise ValueError("signer differs from pinned publisher")
    index_path = registry / "index.json"
    index = json.loads(index_path.read_text()) if index_path.exists() else {"schema":1,"packages":[]}
    with tempfile.TemporaryDirectory() as tmp:
        for identifier, (filename, slots, reads, writes, ml) in PLUGINS.items():
            if selected and identifier != selected: continue
            bundle = {"id":identifier, "version":version,
                      "permissions":{"storage":False,"facets_read":reads,"facets_write":writes,"ml":ml,"network":[],"ui_slots":slots},
                      "source":(source_dir / filename).read_text()}
            msg = Path(tmp)/"signed"
            msg.write_bytes(message(bundle))
            bundle["signature"] = openssl("pkeyutl","-sign","-inkey",signing_key,"-rawin","-in",msg).hex()
            raw=json_bytes(bundle); digest=hashlib.sha256(raw).hexdigest()
            entry={"id":identifier,"version":version,"publisher":key,"sha256":digest,"bytes":len(raw)}
            prior=next((item for item in index["packages"] if (item["id"],item["version"])==(identifier,version)),None)
            if prior and prior != entry: raise ValueError("published revision is immutable")
            path=registry/"blobs"/(digest+".vpkg")
            if path.exists() and path.read_bytes()!=raw: raise ValueError("digest collision")
            if not path.exists(): path.write_bytes(raw)
            if not prior: index["packages"].append(entry)
        index["packages"].sort(key=lambda e:(e["id"], tuple(map(int,e["version"].split(".")))))
        index_path.write_text(json.dumps(index,indent=2)+"\n")

if __name__ == "__main__":
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--sign", metavar="PRIVATE_KEY", type=Path)
    parser.add_argument("--version")
    parser.add_argument("--package", choices=sorted(PLUGINS))
    parser.add_argument("--source-dir", type=Path, default=ROOT/"crates/vapor-app-core/plugins")
    parser.add_argument("--previous", type=Path, help="Previously reviewed index for immutability checks")
    args=parser.parse_args()
    key=(REGISTRY/"publisher.pub").read_text().strip()
    if args.sign:
        if not args.version: parser.error("--sign requires --version")
        sign_registry(REGISTRY,key,args.version,args.sign,args.source_dir,args.package)
    validate_index(REGISTRY,key)
    if args.previous and args.previous.is_file():
        current = json.loads((REGISTRY / "index.json").read_text())["packages"]
        for entry in json.loads(args.previous.read_text())["packages"]:
            if entry not in current:
                raise ValueError(f"published package changed or disappeared: {entry['id']} {entry['version']}")
    print("Verified package identities, immutable digests and pinned Ed25519 signatures")
