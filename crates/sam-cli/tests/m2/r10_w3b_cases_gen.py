"""r10 W3b: `sam init --tracing / --application-insights / --structured-logging` on templates
that use the ruamel.yaml round-trip constructs (anchors, merge keys, directives, tags, int /
float / timestamp forms, non-string keys, comments after a block scalar indicator).

    python3 -I crates/sam-cli/tests/m2/r10_w3b_cases_gen.py
    SAM_UPSTREAM_DIR=... crates/sam-cli/tests/m2/oracle.sh init/w3b-

Every case is offline: the template comes from a local non-cookiecutter zip (copied verbatim
to <name>/, then modified). The wide differential corpus is tests/w3b-ruamel; these cases
run the same constructs end to end through the CLI.
"""

import json
import os
import shutil
import zipfile

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.join(HERE, "cases", "init")

FN = (
    "  HelloFn:\n    Type: AWS::Serverless::Function\n    Properties:\n"
    "      Handler: app.handler\n      Runtime: python3.12\n"
)
HEAD = "AWSTemplateFormatVersion: '2010-09-09'\nTransform: AWS::Serverless-2016-10-31\n"

T = {
    "anchors-merge": HEAD
    + "Mappings:\n  Defaults: &defaults\n    Timeout: 3\n    MemorySize: 128\n"
    + "Globals:\n  Function:\n    <<: *defaults\n    Runtime: python3.12 # rt\n"
    + "Resources:\n" + FN
    + "      Environment: &env\n        Variables:\n          A: b\n"
    + "  Other:\n    Type: AWS::Serverless::Function\n    Properties:\n"
    + "      Handler: o.h\n      Environment: *env\n",
    "merge-list-no-globals": HEAD
    + "Base: &a\n  x: 1\nMore: &b\n  y: 2\nResources:\n" + FN
    + "      Tags:\n        <<: [*a, *b]\n        z: 3\n",
    "scalar-anchor": HEAD + "Resources:\n" + FN + "      Description: &d some text\n",
    "directive-yaml12": "%YAML 1.2\n---\n# header\n" + HEAD + "Resources:\n" + FN + "...\n",
    "directive-yaml11": "%YAML 1.1\n---\n" + HEAD + "Globals:\n  Function:\n    Timeout: 3\n"
    + "Resources:\n" + FN + "      Flags: [yes, no, on, off]\n      Mode: 0755\n      Minutes: 1:30\n",
    "tag-directive": "%TAG !e! tag:example.com,2000:app/\n---\n" + HEAD + "Resources:\n" + FN,
    "numbers": HEAD + "Resources:\n" + FN
    + "      MemorySize: 0x200\n      Timeout: 0o17\n      Mask: 0b1010\n      Big: 1_000_000\n"
    + "      Lead: 007\n      Ratio: 1.5e-3\n      Huge: 6.02E+23\n      Inf: .inf\n      NaN: .NaN\n"
    + "      Trail: 5.\n      Under: 1_0.25\n",
    "timestamps": HEAD + "Resources:\n" + FN
    + "      Tags:\n        Created: 2001-12-14t21:59:43.10-05:00\n        Spaced: 2001-12-14 21:59:43.10 -5\n"
    + "        Utc: 2001-12-15T02:59:43.1Z\n        Naive: 2001-12-15 2:59:43.10\n        Day: 2002-12-14\n",
    "keys": HEAD + "Mappings:\n  M:\n    true: a\n    null: b\n    1.5: c\n    0x10: d\n    2001-12-14: e\n"
    + "    ? |\n      literal key\n    : f\n    ? plain\nResources:\n" + FN,
    "tags": HEAD + "Resources:\n" + FN
    + "      CodeUri: !!str 123\n      Blob: !!binary aGVsbG8=\n      Set: !!set {a, b}\n"
    + "      Ordered: !!omap [a: 1, b: 2]\n      Local: !<!Ref> X\n      Escaped: !Sub%20x y\n"
    + "      Float: !!float 1\n      Int: !!int '5'\n",
    "block-comments": HEAD + "Description: > # about\n  multi\n  line\n"
    + "Globals:\n  Function:\n    Timeout: 3\n    Layers: |- # layers\n      a\n      b\n"
    + "Resources:\n" + FN + "      InlineCode: | # code\n        def h(e, c):\n          return 1\n"
    + "      Lines:\n      - | # dropped\n        x\n      - y\n",
    "doc-markers": "--- # start\n" + HEAD + "Globals:\n  Function:\n    Timeout: 3\nResources:\n" + FN + "... # end\n",
}

ALL3 = ["--tracing", "--application-insights", "--structured-logging"]
SINGLE = ["anchors-merge", "numbers", "block-comments"]


def case(name, args, body):
    d = os.path.join(ROOT, name)
    if os.path.isdir(d):
        shutil.rmtree(d)
    inp = os.path.join(d, "input")
    os.makedirs(inp)
    with zipfile.ZipFile(os.path.join(inp, "t.zip"), "w") as z:
        zi = zipfile.ZipInfo("top/")
        zi.external_attr = 0o40755 << 16
        z.writestr(zi, b"")
        zi = zipfile.ZipInfo("top/template.yaml")
        zi.external_attr = 0o100644 << 16
        z.writestr(zi, body.encode())
    spec = {"args": ["init", "--location", "t.zip", "--no-input", "-n", "app"] + args,
            "files": ["app/template.yaml"], "covers": ["mode:ruamel-constructs"]}
    with open(os.path.join(d, "case.json"), "w") as f:
        json.dump(spec, f, indent=2)
        f.write("\n")


for name, body in T.items():
    case(f"w3b-{name}", ALL3, body)
for name in SINGLE:
    for tog in ALL3:
        case(f"w3b-{name}{tog}", [tog], T[name])
print(len(T) + len(SINGLE) * 3)
