"""r10 W3b fix: `sam init` template modifiers on the review r10/w3b findings, end to end.

    python3 -I crates/sam-cli/tests/m2/r10_w3b_fix_cases_gen.py
    SAM_UPSTREAM_DIR=... crates/sam-cli/tests/m2/oracle.sh init/w3bfix-
    python3 -I crates/sam-cli/tests/m2/r10_w3b_fix_cases_gen.py --pin-files

`--pin-files` copies each divergence case's recorded `files` into its `sam_rs_expect`, so
sam-rs must leave the same template as Python sam on those cases too.

- deep-*: nesting at the depth where Python's recursion limit stops `sam init` (the
  round-trip constructor fails on a node 245 deep, the composer on one 485 deep, before
  a later syntax error is read). Counted from the root map = 1: Resources 2, Fn 3,
  Properties 4.
- yaml11-*: `%YAML 1.1` round trip (an exponent float keeps its text; `?` ends a flow
  plain scalar).
- big-*: a large template (F9: the load is linear), byte-compared.

Every case is offline: the template comes from a local non-cookiecutter zip.
"""

import json
import os
import shutil
import sys
import zipfile

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.join(HERE, "cases", "init")

FN = "  Fn:\n    Type: AWS::Serverless::Function\n    Properties:\n      Handler: app.handler\n"
R = "AWSTemplateFormatVersion: '2010-09-09'\nResources:\n" + FN


def flow_seq(n):  # n sequences, the innermost empty: deepest node 4 + n
    return R + "      L: " + "[" * n + "]" * n + "\n"


def flow_seq_x(n):  # a scalar in the innermost: deepest node 5 + n
    return R + "      L: " + "[" * n + "x" + "]" * n + "\n"


def flow_map(n):  # {a: x} innermost: deepest node 5 + n
    return R + "      L: " + "{a: " * n + "x" + "}" * n + "\n"


def block_map(n):  # k: keys nested n - 1 below Properties, then v: deepest node 4 + n
    return R + "".join(" " * (6 + i) + "k:\n" for i in range(n)) + " " * (6 + n) + "v\n"


def block_seq(n):  # n sequences, the innermost holds a null: deepest node 5 + n
    return R + "      L:\n" + "".join(" " * (8 + 2 * i) + "-\n" for i in range(n))


def flow_seq_bad(n):  # deep, then a scanner error on a later line
    return flow_seq(n) + "      M: a: b\n"


BIG = "AWSTemplateFormatVersion: '2010-09-09'\nGlobals:\n  Function:\n    Timeout: 3\nResources:\n" + "".join(
    f"  Fn{i}:  # fn {i}\n    Type: AWS::Serverless::Function\n    Properties:\n      Handler: app.h{i}\n"
    f"      Code: |\n        line\n      Tags: {{a: '{i}', b: !Ref X}}\n      Events:\n        - &e{i} {{Type: Api}}\n"
    for i in range(2000)
)

T = {
    "deep-flow-seq-240": flow_seq(240),
    "deep-flow-seq-241": flow_seq(241),
    "deep-flow-seq-x-239": flow_seq_x(239),
    "deep-flow-seq-x-240": flow_seq_x(240),
    "deep-flow-map-239": flow_map(239),
    "deep-flow-map-240": flow_map(240),
    "deep-block-map-240": block_map(240),
    "deep-block-map-241": block_map(241),
    "deep-block-seq-239": block_seq(239),
    "deep-block-seq-240": block_seq(240),
    "deep-later-error-480": flow_seq_bad(480),
    "deep-later-error-481": flow_seq_bad(481),
    "yaml11-exponent": "%YAML 1.1\n---\n" + R + "      E: 1e3\n      F: 2.5E-3\n      G: 1_0e1\n",
    "yaml11-flow-qmark": "%YAML 1.1\n---\n" + R + "      U: {k: http://x.y/z?q=1}\n",
    "yaml12-flow-qmark": R + "      U: {k: http://x.y/z?q=1}\n",
    "big-2000-functions": BIG,
}
TRACING_ONLY = {"big-2000-functions"}

# Accepted divergences, pinned to sam-rs's own result (`m2 show-rs init/w3bfix-`).
REC = "Error: RecursionError: maximum recursion depth exceeded\n"
TRACEBACK = "upstream crashes with a traceback (exit code and files match; the traceback text is not reproduced)"
PINS = {
    **{n: (TRACEBACK, 1, REC) for n in [
        "deep-flow-seq-241", "deep-flow-seq-x-240", "deep-flow-map-240", "deep-block-map-241",
        "deep-block-seq-240", "deep-later-error-481"]},
    "deep-later-error-480": (TRACEBACK, 1, 'Error: ScannerError: mapping values are not allowed here\n'
                             '  in "./app/template.yaml", line 8, column 11\n'),
    "yaml11-flow-qmark": (TRACEBACK, 1, "Error: ParserError: while parsing a flow mapping: expected ',' or '}', "
                          'but got "?" (line 9, column 26)\n'),
    "yaml11-exponent": ("upstream prints ruamel's MantissaNoDotYAML1_1Warning (a Python warnings line naming the "
                        "host's ruamel constructor.py path) to stderr; sam-rs prints nothing. Exit code, stdout "
                        "and the rewritten template match", 0, ""),
}


def case(name, args, body):
    d = os.path.join(ROOT, name)
    if os.path.isdir(d):
        shutil.rmtree(d)
    inp = os.path.join(d, "input")
    os.makedirs(inp)
    with zipfile.ZipFile(os.path.join(inp, "t.zip"), "w", zipfile.ZIP_DEFLATED) as z:
        zi = zipfile.ZipInfo("top/")
        zi.external_attr = 0o40755 << 16
        z.writestr(zi, b"")
        zi = zipfile.ZipInfo("top/template.yaml")
        zi.external_attr = 0o100644 << 16
        zi.compress_type = zipfile.ZIP_DEFLATED
        z.writestr(zi, body.encode())
    spec = {"args": ["init", "--location", "t.zip", "--no-input", "-n", "app"] + args,
            "files": ["app/template.yaml"], "covers": ["mode:ruamel-constructs"]}
    pin = PINS.get(name.removeprefix("w3bfix-"))
    if pin:
        spec["divergence"] = pin[0]
        spec["sam_rs_expect"] = {"exit_code": pin[1], "stdout": "", "stderr": pin[2]}
    with open(os.path.join(d, "case.json"), "w") as f:
        json.dump(spec, f, indent=2)
        f.write("\n")


ALL3 = ["--tracing", "--application-insights", "--structured-logging"]
if sys.argv[1:] == ["--pin-files"]:
    for name in PINS:
        d = os.path.join(ROOT, f"w3bfix-{name}")
        with open(os.path.join(d, "expected.json")) as f:
            files = json.load(f)["files"]
        with open(os.path.join(d, "case.json")) as f:
            spec = json.load(f)
        spec["sam_rs_expect"]["files"] = files
        with open(os.path.join(d, "case.json"), "w") as f:
            json.dump(spec, f, indent=2)
            f.write("\n")
    sys.exit(0)
for name, body in T.items():
    case(f"w3bfix-{name}", ["--tracing"] if name in TRACING_ONLY else ALL3, body)
print(len(T))
