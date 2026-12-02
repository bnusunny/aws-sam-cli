#!/usr/bin/env python3
"""Tests of scripts/third-party-licenses.py: every licence gap fails it (run: python3 <this>)."""

import hashlib
import importlib.util
import io
import os
import sys
import tempfile
import unittest
from contextlib import redirect_stderr
from unittest import mock

HERE = os.path.dirname(os.path.abspath(__file__))
spec = importlib.util.spec_from_file_location("tpl", os.path.join(HERE, "third-party-licenses.py"))
tpl = importlib.util.module_from_spec(spec)
spec.loader.exec_module(tpl)


def write(path, text):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w", encoding="utf-8") as fh:
        fh.write(text)


class Fixture(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.root = self.tmp.name
        self.licences = os.path.join(self.root, "licences")
        os.makedirs(self.licences)

    def tearDown(self):
        self.tmp.cleanup()

    def crate(self, name, files, links=None, license_file=None):
        top = os.path.join(self.root, "registry", f"{name}-1.0.0")
        write(os.path.join(top, "Cargo.toml"), "")
        for rel, text in files.items():
            write(os.path.join(top, rel), text)
        return {"name": name, "version": "1.0.0", "license": "MIT", "links": links,
                "license_file": license_file, "manifest_path": os.path.join(top, "Cargo.toml")}

    def supply(self, name, rel, text):
        write(os.path.join(self.licences, "crates", f"{name}-1.0.0", rel), text)

    def problems(self, pkg):
        return tpl.crate_texts(pkg, licences=self.licences)[1]


class CrateTexts(Fixture):
    def test_crate_without_licence_file_fails(self):
        self.assertEqual(self.problems(self.crate("bare", {"src/lib.rs": ""})),
                         ["bare 1.0.0: no licence file (licence MIT)"])

    def test_supplied_text_closes_the_gap_and_names_its_source(self):
        pkg = self.crate("bare", {})
        self.supply("bare", "LICENSE", "MIT text")
        texts, problems = tpl.crate_texts(pkg, licences=self.licences, sources={})
        self.assertEqual(problems, [])
        self.assertIn("not in the published crate", texts[0][0])
        self.assertEqual(texts[0][1], "MIT text")

    def test_pointer_to_unshipped_licence_fails(self):
        pkg = self.crate("c", {"LICENSE": "Fiat.\nSee third_party/fiat/LICENSE.\n"}, links="c")
        self.assertEqual(self.problems(pkg),
                         ["c 1.0.0: LICENSE refers to third_party/fiat/LICENSE, which the crate does not ship"])

    def test_pointer_resolves_to_shipped_supplied_or_vendored_files(self):
        shipped = self.crate("a", {"LICENSE": "See third_party/x/LICENSE.", "third_party/x/LICENSE": "x"},
                             links="a")
        self.assertEqual(self.problems(shipped), [])
        supplied = self.crate("b", {"LICENSE": "See third_party/y/LICENSE."})
        self.supply("b", "third_party/y/LICENSE", "y")
        self.assertEqual(self.problems(supplied), [])
        # A crate-level copy of vendor/LICENSE names paths under the vendored root.
        vendored = self.crate("v", {"LICENSE": "See third_party/z/LICENSE.",
                                    "vendor/LICENSE": "", "vendor/third_party/z/LICENSE": "z"}, links="v")
        self.assertEqual(self.problems(vendored), [])

    def test_nested_licence_in_a_crate_without_links_is_shipped(self):
        # regex-syntax ships src/unicode_tables/LICENSE-UNICODE; it has no `links`.
        pkg = self.crate("rs", {"LICENSE-MIT": "m", "src/unicode_tables/LICENSE-UNICODE": "u",
                                "src/a/b/c/LICENSE": "too deep", "tests/x/LICENSE": "test only"})
        self.assertEqual(tpl.licence_files(pkg)[1], ["LICENSE-MIT", "src/unicode_tables/LICENSE-UNICODE"])
        texts, problems = tpl.crate_texts(pkg, licences=self.licences)
        self.assertEqual(problems, [])
        self.assertIn(("rs 1.0.0: src/unicode_tables/LICENSE-UNICODE", "u"), texts)

    def test_missing_license_file_fails(self):
        pkg = self.crate("lf", {"LICENSE-MIT": "m"}, license_file="LICENSE.txt")
        self.assertEqual(self.problems(pkg), ["lf 1.0.0: license-file LICENSE.txt is not in the published crate"])


class Sources(Fixture):
    def test_sha_mismatch_unlisted_and_missing_files_fail(self):
        good = os.path.join(self.licences, "crates", "a-1.0.0", "LICENSE")
        write(good, "good")
        write(os.path.join(self.licences, "crates", "b-1.0.0", "LICENSE"), "unlisted")
        rel = os.path.relpath(good, self.root)
        ok = {rel: ("u", hashlib.sha256(b"good").hexdigest())}
        self.assertEqual(tpl.source_problems(ok, root=self.root, licences=self.licences),
                         ["licences/crates/b-1.0.0/LICENSE is not listed in SOURCES"])
        bad = {rel: ("u", "0" * 64), "licences/gone": ("u", "0" * 64)}
        self.assertEqual(sorted(tpl.source_problems(bad, root=self.root, licences=self.licences)), [
            "SOURCES lists licences/gone, which does not exist",
            "licences/crates/a-1.0.0/LICENSE does not match its sha256 in SOURCES",
            "licences/crates/b-1.0.0/LICENSE is not listed in SOURCES",
        ])


RULE = "=" * 80
RIE_OK = "\n".join([
    "MODULE    VERSION LICENSE",
    "Go standard library    go1.26.10 BSD-3-Clause",
    "github.com/a/b    v1.0.0  MIT",
    "",
    RULE, "Go standard library go1.26.10: LICENSE", "source: x", RULE, "text",
    RULE, "github.com/a/b v1.0.0: LICENSE", "source: y", RULE, "text",
])


class Rie(unittest.TestCase):
    def test_complete_file_passes(self):
        self.assertEqual(tpl.rie_problems(RIE_OK), [])

    def test_module_without_text_fails(self):
        text = RIE_OK.replace("github.com/a/b v1.0.0: LICENSE", "github.com/a/c v1.0.0: LICENSE")
        self.assertEqual(tpl.rie_problems(text), ["github.com/a/b v1.0.0: no licence text"])

    def test_gap_marker_fails(self):
        self.assertEqual(tpl.rie_problems(RIE_OK + "\n(licence text not cached offline)"),
                         ["the file still says 'not cached'"])


class Main(Fixture):
    def test_a_gap_exits_non_zero_and_writes_nothing(self):
        out = os.path.join(self.root, "out.txt")
        bare = self.crate("bare", {})
        argv = ["tpl", "--target", "t", "--out", out]
        with mock.patch.object(tpl, "linked_packages", return_value=[bare]), \
                mock.patch.object(tpl, "metadata", return_value={}), \
                mock.patch.object(sys, "argv", argv), redirect_stderr(io.StringIO()) as err:
            with self.assertRaises(SystemExit) as e:
                tpl.main()
        self.assertEqual(e.exception.code, 1)
        self.assertFalse(os.path.exists(out))
        self.assertIn("bare 1.0.0: no licence file", err.getvalue())


class Repository(unittest.TestCase):
    """The committed texts: every file listed and matching, the RIE file complete."""

    def test_committed_sources_match(self):
        self.assertEqual(tpl.source_problems(tpl.read_sources()), [])

    def test_rie_third_party_licenses_is_complete(self):
        path = os.path.join(tpl.ROOT, "third_party", "aws-lambda-rie", "THIRD-PARTY-LICENSES")
        with open(path, encoding="utf-8") as fh:
            self.assertEqual(tpl.rie_problems(fh.read()), [])


if __name__ == "__main__":
    unittest.main()
