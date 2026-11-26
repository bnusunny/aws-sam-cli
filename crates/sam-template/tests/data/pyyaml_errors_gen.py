"""Records `pyyaml_errors.json`: PyYAML 6.0.3's `str(exc)` (or null) for mutated YAML.

Usage (no network, no AWS; run isolated):
  env -i unshare -rn python3 -I pyyaml_errors_gen.py <translator input dir> <out.json>

Samples are windows of the translator's input templates (seeded, so re-recording is
stable), most of them mutated by inserting, deleting or replacing characters that matter
to the scanner, plus hand-written cases. `yaml.compose` runs the reader, scanner, parser
and composer exactly as `yaml.safe_load` does before construction.
"""
import json
import os
import random
import sys

import yaml

assert yaml.__version__ == "6.0.3", yaml.__version__
assert not getattr(yaml.SafeLoader, "__module__", "").startswith("yaml.cyaml")

SPECIAL = list(":-?[]{},#&*!|>'\"%@` \t\n") + ["\\", "\\x", "\\u12", "---", "...", "%YAML 1.1", "%TAG ! tag:x,2000:", "!<", "!!", "\x85", "\u2028", "\x00", "\x07", "\ufeff", "&a ", "*a", "*b ", "? ", ": ", "- ", "|2", ">-", "|0", "\"\\q", "'"]

HAND = [
    "{bad\n", "[1, 2\n", "a: b: c\n", "a:\n  - 1\n - 2\n", "a: 'x\n", 'a: "x\n', "a: \"\\q\"\n",
    "- a\nb: c\n", "a: &x 1\nb: &x 2\n", "a: *y\n", "--- a\n--- b\n", "%YAML 2.0\n--- a\n",
    "%YAML 1.1\n%YAML 1.1\n--- a\n", "%FOO bar\n--- a\n", "a: !<x\n", "a: !x!y z\n", "a: |0\n  x\n",
    "a: |x\n", "\tkey: v\n", "key:\tv\n", "a: [b: c, d]\n", "? a\n? b\n", "a: {b, c: d}\n",
    "a: 1\n  b: 2\n", "]\n", "a: ]\n", "a: }\n", "@x\n", "`x\n", "a: @x\n", "a: !!python/x y\n",
    "a: !e!x y\n", "%TAG !e! tag:x,2000:\n---\na: !e!x y\n", "x: %41\n", "a: !%zz b\n",
    "a: !%ff b\n", "&\n", "*\n", "a: b\n...\nc: d\n", "'a' 'b'\n", "a: 'b' c\n", "[a]: b\n",
    "a:\n  b\n  c: d\n", "- - - x\n  - y\n- z\n", "a: " + "x" * 120 + " :y\n",
    "k" * 90 + ": [\n", "a: b\n" * 3 + "c d e: f: g\n",
]


def windows(text, rnd):
    lines = text.splitlines(keepends=True)
    if len(lines) <= 12:
        return "".join(lines)
    start = rnd.randrange(0, len(lines) - 6)
    return "".join(lines[start:start + rnd.randint(4, 14)])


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
        yaml.compose(text, Loader=yaml.SafeLoader)
        return None
    except yaml.YAMLError as e:
        return str(e)


def main():
    src, out = sys.argv[1], sys.argv[2]
    rnd = random.Random(20261126)
    files = sorted(f for f in os.listdir(src) if f.endswith(".yaml"))
    samples = list(HAND)
    for n in range(2600):
        with open(os.path.join(src, rnd.choice(files))) as fh:
            text = windows(fh.read(), rnd)
        samples.append(text if n % 8 == 0 else mutate(text, rnd))
    rows = [{"yaml": s, "pyyaml": result(s)} for s in samples]
    with open(out, "w") as fh:
        json.dump(rows, fh, indent=0, ensure_ascii=True)
        fh.write("\n")
    errs = sum(1 for r in rows if r["pyyaml"] is not None)
    print(f"{len(rows)} samples, {errs} errors")


main()
