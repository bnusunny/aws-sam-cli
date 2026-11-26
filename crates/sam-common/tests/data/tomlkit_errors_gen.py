"""Records `tomlkit_errors.json`: tomlkit 0.15.1's `str(ParseError)` (or null) for mutated
TOML.

Usage (no network, no AWS; run isolated):
  env -i unshare -rn python3 -I tomlkit_errors_gen.py <out.json> <toml file>...

Samples are the given files (samconfig.toml / pipelineconfig.toml / Cargo-style), most of
them mutated by inserting, deleting or replacing characters that matter to the parser,
plus hand-written cases. Errors that are not `ParseError` (container semantics such as
`Key "x" already exists.`) are recorded as `"<semantic>"` and skipped by the test: they are
not ported (see `samconfig/tomlkit.rs`).
"""
import json
import random
import sys

import tomlkit
from tomlkit.exceptions import ParseError, TOMLKitError

assert tomlkit.__version__ == "0.15.1", tomlkit.__version__

SPECIAL = list("[]{}=.,#\"'\\ \t\n+-_:0123456789eExobTZ") + [
    '"""', "'''", "\\u12", "\\x4", "\\q", "\x00", "\x01", "\x7f", "true", "fals", "inf", "nan",
    "1979-05-27", "07:32:00", "1979-05-27T07:32:00Z", "2021-02-30", "[[", "]]", "a = ", "\\\n",
]

HAND = [
    "version = [\n", "version = 0.1\n[default\n", "a = 1\n[", "[]\n", "[[]]\n", "a b = 1\n",
    "= 1\n", "a = \n", "a = 1 2\n", "a = 'x\n", 'a = "x\n', 'a = "\\q"\n', 'a = """x\n',
    "a = '''x\n", 'a = "\\u12"\n', 'a = "\\uD800"\n', "a = 01\n", "a = 1__0\n", "a = 0x\n",
    "a = +0x1\n", "a = 1.\n", "a = .5\n", "a = 1e\n", "a = 2021-02-30\n", "a = 25:00\n",
    "a = 2021-01-01T25:00\n", "a = 2021-01-01 x\n", "a = tru\n", "a = falsy\n", "a = [1,,2]\n",
    "a = [1 2]\n", "a = {b = 1,, c = 2}\n", "a = {b = 1 c = 2}\n", "a = {,}\n", "a = {b}\n",
    "a = 1 # c\x01\n", "a.b. = 1\n", "a..b = 1\n", '"a\nb" = 1\n', '"""a""" = 1\n',
    "[a]\nb = 1\n[[a.c]]\nd = 2\n[[a.c]]\n", "[[x]]\n[[x]]\n[x.y\n", "[a.\n", "[a]]\n",
    "[[a]\n", "a = 'b'c\n", "a = \"\"\"x\"\"\"\"\"\"\n", "a = [\n  1, # c\n  2\n", "a = -inf\n",
    "a = nan1\n", "a = 1_000.5e+3\n", "a = 0b102\n", "a = 0o9\n", "a = 0xG\n",
]


def mutate(text, rnd):
    for _ in range(rnd.choice([1, 1, 1, 2, 3])):
        if not text:
            break
        i = rnd.randrange(0, len(text) + 1)
        op = rnd.random()
        if op < 0.5:
            text = text[:i] + rnd.choice(SPECIAL) + text[i:]
        elif op < 0.8:
            text = text[:i] + text[i + rnd.randint(1, 3):]
        else:
            text = text[:i] + rnd.choice(SPECIAL) + text[i + 1:]
    return text


def result(text):
    try:
        tomlkit.loads(text)
        return None
    except ParseError as e:
        return str(e)
    except TOMLKitError:
        return "<semantic>"
    except Exception:  # an upstream crash (assertion, recursion): not comparable
        return "<semantic>"


def main():
    out, files = sys.argv[1], sys.argv[2:]
    rnd = random.Random(20261126)
    texts = []
    for f in sorted(files):
        try:
            with open(f, encoding="utf-8") as fh:
                texts.append(fh.read())
        except UnicodeDecodeError:
            pass  # a non-UTF-8 fixture (upstream's decode-error test)
    samples = list(HAND)
    for n in range(2500):
        text = rnd.choice(texts)
        samples.append(text if n % 8 == 0 else mutate(text, rnd))
    rows = [{"toml": s, "tomlkit": result(s)} for s in samples]
    with open(out, "w") as fh:
        json.dump(rows, fh, indent=0, ensure_ascii=True)
        fh.write("\n")
    errs = sum(1 for r in rows if r["tomlkit"] not in (None, "<semantic>"))
    sem = sum(1 for r in rows if r["tomlkit"] == "<semantic>")
    print(f"{len(rows)} samples, {errs} parse errors, {sem} semantic/skipped")


main()
