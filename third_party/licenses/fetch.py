#!/usr/bin/env python3
"""Fetch the licence and notice texts sam-rs ships that its dependencies do not provide offline.

Usage: third_party/licenses/fetch.py           fetch every entry, write the files and SOURCES
       third_party/licenses/fetch.py --check   re-fetch every entry and compare with SOURCES

Every text comes over HTTPS from the upstream source repository at the version sam-rs links or
ports. Tags are resolved to commits with `git ls-remote`, and the file is read from
raw.githubusercontent.com at that commit, so each URL in SOURCES is immutable. SOURCES
(tab-separated: repo-relative path, URL, the tag or ref it was resolved from, sha256 of the
text) lets anyone re-check them; scripts/third-party-licenses.py verifies the committed files
against it offline and fails on any mismatch.

Go modules come from their source repositories at the module version's tag (for golang.org/x/
and gopkg.in modules, the GitHub repositories those import paths are served from), not from
proxy.golang.org, whose module zips hold the same files (proxy.golang.org is not reachable
from every network).
"""

import hashlib
import os
import re
import subprocess
import sys
import urllib.error
import urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
SOURCES = os.path.join(HERE, "SOURCES")

RIE_TAG = "v1.38"  # aws-sam-cli 8fd8d76 "upgrade RIE to 1.38"; release digests = RIE_SHA256
GO_VERSION = "go1.26.10"  # `go version -m` on both RIE binaries
AWS_LC = "cd481c207e38f06aeb5766f4a1cdfce10a4c0af8"  # aws-lc submodule of aws-lc-rs 5d496f8 (aws-lc-sys 0.47.0)
SIMD = "d74c030d9dc4f3cae02146d1f497ff62726ef09a"  # Nugine/simd, .cargo_vcs_info of base64-simd/vsimd 0.8.0
BOLLARD = "5786c204923e32ae8bc57aad600b54d49fc58d96"  # fussybeaver/bollard, bollard-stubs 1.49.1-rc.28.4.0

# The Go modules statically linked into both RIE binaries (`go version -m`), with the GitHub
# repository each module path is served from.
GO_MODULES = [
    ("github.com/davecgh/go-spew", "v1.1.1", "davecgh/go-spew"),
    ("github.com/go-chi/chi", "v1.5.5", "go-chi/chi"),
    ("github.com/go-chi/chi/v5", "v5.4.0", "go-chi/chi"),
    ("github.com/google/uuid", "v1.6.0", "google/uuid"),
    ("github.com/jessevdk/go-flags", "v1.5.0", "jessevdk/go-flags"),
    ("github.com/orcaman/concurrent-map", "v1.0.0", "orcaman/concurrent-map"),
    ("github.com/pmezard/go-difflib", "v1.0.0", "pmezard/go-difflib"),
    ("github.com/santhosh-tekuri/jsonschema/v5", "v5.3.1", "santhosh-tekuri/jsonschema"),
    ("github.com/sirupsen/logrus", "v1.9.3", "sirupsen/logrus"),
    ("github.com/stretchr/objx", "v0.5.2", "stretchr/objx"),
    ("github.com/stretchr/testify", "v1.9.0", "stretchr/testify"),
    ("golang.org/x/sys", "v0.14.0", "golang/sys"),
    ("gopkg.in/yaml.v3", "v3.0.1", "go-yaml/yaml"),
]
# Licence files looked for at a Go module's root.
GO_LICENCE_NAMES = ("LICENSE", "LICENSE.txt", "LICENSE.md", "LICENCE", "COPYING", "NOTICE")

LC = "third_party/licenses/crates/aws-lc-sys-0.47.0/aws-lc/third_party"
# (repo-relative destination, GitHub repo, tag or commit, path in the repo).
RAW = [
    ("third_party/aws-lambda-rie/LICENSE", "aws/aws-lambda-runtime-interface-emulator", RIE_TAG, "LICENSE"),
    ("third_party/aws-lambda-rie/NOTICE", "aws/aws-lambda-runtime-interface-emulator", RIE_TAG, "NOTICE"),
    (f"third_party/licenses/go/go@{GO_VERSION}/LICENSE", "golang/go", GO_VERSION, "LICENSE"),
    ("third_party/licenses/crates/base64-simd-0.8.0/LICENSE", "Nugine/simd", SIMD, "LICENSE"),
    ("third_party/licenses/crates/vsimd-0.8.0/LICENSE", "Nugine/simd", SIMD, "LICENSE"),
    ("third_party/licenses/crates/bollard-stubs-1.49.1-rc.28.4.0/LICENSE", "fussybeaver/bollard", BOLLARD, "LICENSE"),
    (f"{LC}/s2n-bignum/s2n-bignum-imported/LICENSE", "aws/aws-lc", AWS_LC,
     "third_party/s2n-bignum/s2n-bignum-imported/LICENSE"),
    (f"{LC}/s2n-bignum/s2n-bignum-imported/NOTICE", "aws/aws-lc", AWS_LC,
     "third_party/s2n-bignum/s2n-bignum-imported/NOTICE"),
    (f"{LC}/jitterentropy/jitterentropy-library/LICENSE", "aws/aws-lc", AWS_LC,
     "third_party/jitterentropy/jitterentropy-library/LICENSE"),
    (f"{LC}/jitterentropy/jitterentropy-library/LICENSE.bsd", "aws/aws-lc", AWS_LC,
     "third_party/jitterentropy/jitterentropy-library/LICENSE.bsd"),
    # Test-only code of aws-lc (not linked), named by its LICENSE: shipped so every "See ..."
    # pointer in a shipped licence resolves.
    (f"{LC}/googletest/LICENSE", "aws/aws-lc", AWS_LC, "third_party/googletest/LICENSE"),
    (f"{LC}/wycheproof_testvectors/LICENSE", "aws/aws-lc", AWS_LC,
     "third_party/wycheproof_testvectors/LICENSE"),
    # Code sam-rs ports (NOTICE): py27hash (via samtranslator), CPython 3.7 (shutil.which via
    # aws-lambda-builders, and the 2.7 hashing py27hash reimplements), PyYAML, tomlkit.
    ("third_party/licenses/ported/py27hash-1.0.2/LICENSE", "NeuML/py27hash", "v1.0.2", "LICENSE"),
    ("third_party/licenses/ported/cpython-3.7.17/LICENSE", "python/cpython", "v3.7.17", "LICENSE"),
    ("third_party/licenses/ported/pyyaml-6.0.3/LICENSE", "yaml/pyyaml", "6.0.3", "LICENSE"),
    ("third_party/licenses/ported/tomlkit-0.15.1/LICENSE", "python-poetry/tomlkit", "0.15.1", "LICENSE"),
]


def get(url, missing_ok=False):
    if not url.startswith("https://"):
        raise SystemExit(f"refusing non-HTTPS URL {url}")
    try:
        with urllib.request.urlopen(url, timeout=60) as r:
            if not r.geturl().startswith("https://"):
                raise SystemExit(f"{url} redirected to {r.geturl()}")
            return r.read()
    except urllib.error.HTTPError as e:
        if missing_ok and e.code == 404:
            return None
        raise SystemExit(f"{url}: HTTP {e.code}")


_commits = {}


def commit(repo, ref):
    """The commit a tag (peeled) or branch names, via `git ls-remote`; a 40-hex ref as is."""
    if re.fullmatch(r"[0-9a-f]{40}", ref):
        return ref
    key = (repo, ref)
    if key not in _commits:
        out = subprocess.run(
            ["git", "ls-remote", f"https://github.com/{repo}", f"refs/tags/{ref}", f"refs/tags/{ref}^{{}}"],
            check=True, capture_output=True, text=True).stdout.split("\n")
        refs = dict(reversed(line.split("\t")) for line in out if line)
        sha = refs.get(f"refs/tags/{ref}^{{}}") or refs.get(f"refs/tags/{ref}")
        if not sha:
            raise SystemExit(f"github.com/{repo}: no tag {ref}")
        _commits[key] = sha
    return _commits[key]


def raw(repo, ref, path):
    return f"https://raw.githubusercontent.com/{repo}/{commit(repo, ref)}/{path}"


def entries():
    """Yields (dest, url, ref, text bytes)."""
    for dest, repo, ref, path in RAW:
        url = raw(repo, ref, path)
        yield dest, url, ref, get(url)
    for mod, ver, repo in GO_MODULES:
        found = False
        for name in GO_LICENCE_NAMES:
            url = raw(repo, ver, name)
            body = get(url, missing_ok=True)
            if body is not None:
                found = True
                yield f"third_party/licenses/go/{mod}@{ver}/{name}", url, f"{mod}@{ver}", body
        if not found:
            raise SystemExit(f"{mod}@{ver}: no licence file at the root of github.com/{repo}@{ver}")


def sha(b):
    return hashlib.sha256(b).hexdigest()


def main():
    check = sys.argv[1:] == ["--check"]
    rows = []
    for dest, url, ref, text in entries():
        rows.append(f"{dest}\t{url}\t{ref}\t{sha(text)}")
        if not check:
            path = os.path.join(ROOT, dest)
            os.makedirs(os.path.dirname(path), exist_ok=True)
            with open(path, "wb") as fh:
                fh.write(text)
        print(f"{'checked' if check else 'wrote'} {dest}", file=sys.stderr)
    new = "# path\turl\tref\tsha256 -- written by third_party/licenses/fetch.py; do not edit\n"
    new += "\n".join(rows) + "\n"
    if check:
        with open(SOURCES) as fh:
            old = fh.read()
        if old != new:
            for line in sorted(set(new.splitlines()) - set(old.splitlines())):
                print(f"changed: {line}")
            raise SystemExit("upstream texts differ from SOURCES")
        print("all texts match SOURCES", file=sys.stderr)
    else:
        with open(SOURCES, "w") as fh:
            fh.write(new)


if __name__ == "__main__":
    main()
