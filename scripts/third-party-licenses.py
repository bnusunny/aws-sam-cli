#!/usr/bin/env python3
"""Collect the licence texts of the third-party code linked into the `sam` binary.

Usage: third-party-licenses.py --target <triple> [--features <f,...>] --out <file>
                               [--rie <aws-lambda-rie THIRD-PARTY-LICENSES>]

Walks `cargo metadata` (offline, --locked) from sam-cli along normal (non-dev, non-build)
dependency edges for one target and concatenates every licence file each crate ships
(LICENSE*, LICENCE*, COPYING*, COPYRIGHT*, NOTICE*, UNLICENSE*) from the local registry
sources, up to MAX_DEPTH directories below the crate's top: vendored C sources (crates with
`links`) and vendored Rust code or data (regex-syntax's src/unicode_tables/LICENSE-UNICODE,
minijinja's src/vendor/self_cell/LICENSE) carry their own licence files. Texts a published crate does not
ship come from third_party/licenses/crates/<name>-<version>/ (same relative paths), fetched by
third_party/licenses/fetch.py. The output ends with the licences of the code sam-rs ports
(third_party/licenses/ported/, see NOTICE).

Fails (exit 1, nothing written) when:
- a crate has no licence text, shipped or supplied;
- a licence file says "See <path>" for a licence/notice file that is neither shipped nor
  supplied, or the crate's `license-file` does not exist;
- a file under third_party/licenses/ is missing from SOURCES or does not match its sha256;
- with --rie: a Go module (or the Go standard library) in the RIE's THIRD-PARTY-LICENSES table
  has no text section, or the file still marks a text as missing.
Nothing is fetched and no licence text is written from memory.
"""

import argparse
import hashlib
import json
import os
import re
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
LICENCES = os.path.join(ROOT, "third_party", "licenses")
LICENCE_FILE = re.compile(r"^(LICEN[CS]E|COPYING|COPYRIGHT|NOTICE|UNLICENSE)([-._].*)?$", re.I)
# "See third_party/fiat/LICENSE." in a licence file: a pointer to another licence file.
SEE_REF = re.compile(r"\b[Ss]ee\s+((?:[\w.+-]+/)+(?:LICEN[CS]E|COPYING|NOTICE)[\w.+-]*?)\.?(?=[\s)]|$)")
MAX_DEPTH = 3
SKIP_DIRS = {"tests", "test", "testdata", "fuzz", "examples", "docs", "doc", "benches", ".git"}
ROOT_CRATE = "sam-cli"
RULE = "=" * 80


def metadata(target, features):
    cmd = ["cargo", "metadata", "--format-version", "1", "--locked", "--offline",
           "--filter-platform", target]
    if features:
        cmd += ["--features", features]
    return json.loads(subprocess.run(cmd, check=True, capture_output=True, text=True).stdout)


def linked_packages(meta):
    by_id = {p["id"]: p for p in meta["packages"]}
    nodes = {n["id"]: n for n in meta["resolve"]["nodes"]}
    root = next(p["id"] for p in meta["packages"] if p["name"] == ROOT_CRATE and p["source"] is None)
    seen, todo = set(), [root]
    while todo:
        pid = todo.pop()
        if pid in seen:
            continue
        seen.add(pid)
        for dep in nodes[pid]["deps"]:
            if any(k["kind"] is None for k in dep["dep_kinds"]):
                todo.append(dep["pkg"])
    return sorted((by_id[i] for i in seen if by_id[i]["source"] is not None),
                  key=lambda p: (p["name"], p["version"]))


def licence_files(pkg):
    """(crate dir, licence files it ships relative to it, problems)."""
    top = os.path.dirname(pkg["manifest_path"])
    found, problems = [], []
    for dirpath, dirnames, filenames in os.walk(top):
        depth = os.path.relpath(dirpath, top).count(os.sep) + (dirpath != top)
        dirnames[:] = sorted(d for d in dirnames if d.lower() not in SKIP_DIRS)
        if depth >= MAX_DEPTH:
            dirnames[:] = []
        for f in sorted(filenames):
            path = os.path.join(dirpath, f)
            if LICENCE_FILE.match(f) and os.path.isfile(path):
                found.append(os.path.relpath(path, top))
    if pkg.get("license_file"):
        lf = os.path.normpath(pkg["license_file"])
        if os.path.isfile(os.path.join(top, lf)):
            if lf not in found:
                found.append(lf)
        else:
            problems.append(f"license-file {lf} is not in the published crate")
    return top, found, problems


def supplied_files(pkg, licences=LICENCES):
    """(dir, files relative to it) of the texts supplied for a crate that does not ship them."""
    d = os.path.join(licences, "crates", f"{pkg['name']}-{pkg['version']}")
    out = []
    for dirpath, _, filenames in os.walk(d):
        out += [os.path.relpath(os.path.join(dirpath, f), d) for f in filenames]
    return d, sorted(out)


def crate_texts(pkg, licences=LICENCES, sources=None):
    """([(label, text)], [problem]) for one crate."""
    sources = sources or {}
    top, shipped, problems = licence_files(pkg)
    sup_dir, supplied = supplied_files(pkg, licences)
    have = set(shipped) | set(supplied)
    texts = []
    for base, rels, origin in ((top, shipped, None), (sup_dir, supplied, "supplied")):
        for rel in rels:
            with open(os.path.join(base, rel), encoding="utf-8", errors="replace") as fh:
                body = fh.read().rstrip("\n")
            label = f"{pkg['name']} {pkg['version']}: {rel}"
            if origin:
                key = os.path.relpath(os.path.join(base, rel), ROOT)
                url, digest = sources.get(key, ("?", "?"))
                label += f"\n(not in the published crate; source: {url} sha256 {digest})"
            texts.append((label, body))
            for ref in SEE_REF.findall(body):
                # Relative to the crate, to the referring file, or to a vendored source root
                # (a crate-level copy of aws-lc/LICENSE names aws-lc/third_party/... paths).
                ref = os.path.normpath(ref)
                near = os.path.normpath(os.path.join(os.path.dirname(rel), ref))
                if not any(h in (ref, near) or h.endswith(os.sep + ref) for h in have):
                    problems.append(f"{rel} refers to {ref}, which the crate does not ship")
    if not texts:
        problems.append(f"no licence file (licence {pkg.get('license') or 'unknown'})")
    return texts, [f"{pkg['name']} {pkg['version']}: {p}" for p in problems]


def read_sources(licences=LICENCES):
    """{repo-relative path: (url, sha256)} from SOURCES."""
    out = {}
    with open(os.path.join(licences, "SOURCES"), encoding="utf-8") as fh:
        for line in fh:
            if line.startswith("#") or not line.strip():
                continue
            path, url, _ref, digest = line.rstrip("\n").split("\t")
            out[path] = (url, digest)
    return out


def source_problems(sources, root=ROOT, licences=LICENCES):
    problems = []
    for path, (_url, digest) in sorted(sources.items()):
        full = os.path.join(root, path)
        if not os.path.isfile(full):
            problems.append(f"SOURCES lists {path}, which does not exist")
            continue
        with open(full, "rb") as fh:
            if hashlib.sha256(fh.read()).hexdigest() != digest:
                problems.append(f"{path} does not match its sha256 in SOURCES")
    for sub in ("crates", "go", "ported"):
        for dirpath, _, filenames in os.walk(os.path.join(licences, sub)):
            for f in filenames:
                rel = os.path.relpath(os.path.join(dirpath, f), root)
                if rel not in sources:
                    problems.append(f"{rel} is not listed in SOURCES")
    return problems


def rie_problems(text):
    """Problems in the RIE's THIRD-PARTY-LICENSES: table rows without a text section."""
    problems = []
    lines = text.splitlines()
    try:
        start = next(i for i, l in enumerate(lines) if l.startswith("MODULE "))
    except StopIteration:
        return ["no MODULE table"]
    rows = []
    for line in lines[start + 1:]:
        if not line.strip():
            break
        cols = line.split()
        if line.startswith("Go standard library"):
            rows.append(("Go standard library", cols[3]))
        else:
            rows.append((cols[0], cols[1]))
    sections = {lines[i + 1] for i, l in enumerate(lines[:-1]) if l == RULE}
    for name, ver in rows:
        if not any(s.startswith(f"{name} {ver}: ") for s in sections):
            problems.append(f"{name} {ver}: no licence text")
    for marker in ("not cached", "fetch before", "could not be fetched"):
        if marker in text:
            problems.append(f"the file still says '{marker}'")
    return problems


def ported_texts(sources, licences=LICENCES):
    texts = []
    d = os.path.join(licences, "ported")
    for name in sorted(os.listdir(d)) if os.path.isdir(d) else []:
        for f in sorted(os.listdir(os.path.join(d, name))):
            path = os.path.join(d, name, f)
            url, digest = sources.get(os.path.relpath(path, ROOT), ("?", "?"))
            with open(path, encoding="utf-8", errors="replace") as fh:
                texts.append((f"{name}: {f}\n(source: {url} sha256 {digest})", fh.read().rstrip("\n")))
    return texts


def section(label, body):
    return f"{RULE}\n{label}\n{RULE}\n{body}\n"


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--target", required=True)
    ap.add_argument("--features", default="")
    ap.add_argument("--out", required=True)
    ap.add_argument("--rie", help="the RIE's THIRD-PARTY-LICENSES, checked for missing texts")
    args = ap.parse_args()

    sources = read_sources()
    problems = source_problems(sources)
    if args.rie:
        with open(args.rie, encoding="utf-8") as fh:
            problems += [f"{args.rie}: {p}" for p in rie_problems(fh.read())]
    pkgs = linked_packages(metadata(args.target, args.features))
    rows, texts = [], []
    for p in pkgs:
        t, pr = crate_texts(p, sources=sources)
        rows.append(f"{p['name']:<44} {p['version']:<14} {p.get('license') or '(no SPDX expression)'}")
        texts += t
        problems += pr
    if problems:
        for p in problems:
            print(f"third-party-licenses: {p}", file=sys.stderr)
        print(f"third-party-licenses: {len(problems)} licence gap(s); {args.out} not written",
              file=sys.stderr)
        sys.exit(1)

    ported = ported_texts(sources)
    with open(args.out, "w", encoding="utf-8") as out:
        out.write(
            f"Third-party Rust crates linked into the sam-rs `sam` binary for {args.target}\n"
            f"(features: {args.features or 'default'}), from `cargo metadata` and the licence\n"
            "files each crate ships (texts a crate does not ship name their source).\n"
            "Generated by scripts/third-party-licenses.py; do not edit. The Rust standard\n"
            "library and other toolchain parts are in toolchain/; the Lambda Runtime Interface\n"
            "Emulator is in aws-lambda-rie/; the licences of the code sam-rs ports (NOTICE) are\n"
            "at the end.\n\n")
        out.write(f"{'CRATE':<44} {'VERSION':<14} LICENSE\n" + "\n".join(rows) + "\n\n")
        out.write("\n".join(section(label, body) for label, body in texts))
        out.write("\n" + RULE + "\nLicences of the code sam-rs ports (see NOTICE)\n" + RULE + "\n\n")
        out.write("\n".join(section(label, body) for label, body in ported))
    print(f"{len(pkgs)} crates, {len(texts)} licence files, {len(ported)} ported-code licences",
          file=sys.stderr)


if __name__ == "__main__":
    main()
