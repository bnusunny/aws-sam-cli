"""W3b corpus: the ruamel.yaml round-trip constructs sam init used to refuse.

    python3 -I make_inputs.py <out dir>

Writes one template per (construct, placement). Every construct is placed in a SAM template so
the three modifiers (tracing, application insights, structured logging) all run on it:
`fn` puts it in a function's Properties, `root` at the top level, `glob` inside an existing
Globals.Function, plus whole-document cases (directives, markers, multi-docs).
"""

import os
import sys

OUT = sys.argv[1]
os.makedirs(OUT, exist_ok=True)

HEAD = "AWSTemplateFormatVersion: '2010-09-09'\nTransform: AWS::Serverless-2016-10-31\n"
FN = "  HelloFn:\n    Type: AWS::Serverless::Function\n    Properties:\n      Handler: app.handler\n      Runtime: python3.12\n"


def indent(s, n):
    return "".join((" " * n + ln) if ln.strip() else ln for ln in s.splitlines(True))


def fn(snip):
    return HEAD + "Resources:\n" + FN + indent(snip, 6)


def root(snip):
    return HEAD + snip + "Resources:\n" + FN


def glob(snip):
    return HEAD + "Globals:\n  Function:\n    Timeout: 3\n" + indent(snip, 4) + "Resources:\n" + FN


def tail(snip):
    return HEAD + "Resources:\n" + FN + snip


C = {}

# --- scalars: ints ----------------------------------------------------------------------
INTS = ["0x1F", "0x1f", "0XFF", "-0x1A", "0o17", "0o0", "+0o7", "017", "0b101", "-0b11",
        "0b0", "1_000", "1_0_0", "+5", "-0", "00", "007", "0x_1F", "0b_1", "12345678901234567890",
        "0x0", "+0", "-007", "0o_7", "1__0"]
for i, v in enumerate(INTS):
    C[f"int{i:02d}_fn"] = fn(f"MemorySize: {v}\n")
    C[f"int{i:02d}_seq"] = fn(f"Vals:\n  - {v}\n  - x\n")
for i, v in enumerate(["0x1F", "0o17", "0b101", "1_000", "017"]):
    C[f"int_key{i}"] = fn(f"Map:\n  {v}: a\n  other: b\n")
    C[f"int_flow{i}"] = fn(f"Flow: [{v}, {{k: {v}}}]\n")

# --- scalars: floats --------------------------------------------------------------------
FLOATS = ["1e3", "1E3", "1.5e-3", "1.0E+3", "6.02e+23", "-1.5e10", "+1e5", ".inf", "-.inf",
          "+.inf", ".Inf", ".INF", ".nan", ".NaN", ".NAN", "1_0.5", ".5", "-.5", "5.", "1.50",
          "0.0", "-0.0", "1.e5", "1.5E-10", "100.0e-2", "1_000.000_1", "0.1e1", "3.14159265358979323846",
          "1e400", "123456789.123456789", "00.5", "+.5", "1.0e+03"]
for i, v in enumerate(FLOATS):
    C[f"flt{i:02d}_fn"] = fn(f"Ratio: {v}\n")
    C[f"flt{i:02d}_seq"] = fn(f"Vals: [{v}, 1]\n")
for i, v in enumerate(["1e3", ".inf", ".nan", "1.5"]):
    C[f"flt_key{i}"] = fn(f"Map:\n  {v}: a\n  z: b\n")

# --- timestamps -------------------------------------------------------------------------
TS = ["2001-12-14t21:59:43.10-05:00", "2001-12-14 21:59:43.10 -5", "2001-12-15T02:59:43.1Z",
      "2001-12-15 2:59:43.10", "2001-1-1 1:2:3", "2002-12-14T00:00:00", "2001-12-14T21:59:43Z",
      "2001-12-14T21:59:43+01:00", "2001-12-14T21:59:43.123456789Z", "2001-12-14 21:59:43",
      "2001-12-14T21:59:43.000-05", "2020-02-29T12:00:00.5+05:30", "2001-12-14t21:59:43",
      "2001-12-14 21:59:43.10   Z", "2001-12-14T21:59:43.", "1999-1-02T3:04:05"]
for i, v in enumerate(TS):
    C[f"ts{i:02d}_fn"] = fn(f"When: {v}\n")
    C[f"ts{i:02d}_seq"] = fn(f"Whens:\n- {v}\n")
C["ts_key"] = fn("Map:\n  2001-12-14 21:59:43: a\n  2001-12-14: b\n")
C["date_key"] = fn("Map:\n  2001-12-14: a\n  x: b\n")

# --- keys -------------------------------------------------------------------------------
KEYS = ["true: a", "false: a", "True: a", "null: a", "~: a", "1.5: a", ": a", "? x\n: a",
        "? [a, b]\n: c", "? {a: 1}\n: c", "[a, b]: c", "{a: 1}: c", "? - a\n  - b\n: c",
        "? a: 1\n: c", "!!str 1: a", "\"1\": a", "'true': a", "? |\n  lit\n: v", "? >\n  fold\n: v",
        "? x", "? x\n? y", "NULL: a", "-1: a", "0x10: a", "? ~\n: a"]
for i, k in enumerate(KEYS):
    C[f"key{i:02d}_fn"] = fn("Map:\n" + indent(k + "\n", 2) + "  last: z\n")
    C[f"key{i:02d}_root"] = root(k + "\n")
C["key_bool_flow"] = fn("Map: {true: a, null: b, 1.5: c, [x]: d}\n")
C["key_seq_as_key_root"] = HEAD + "? - a\n  - b\n: c\nResources:\n" + FN

# --- anchors and aliases ----------------------------------------------------------------
ANCH = {
    "scalar": "A: &a hello\nB: *a\n",
    "scalar_int": "A: &n 5\nB: *n\n",
    "scalar_unused": "A: &a hello\nB: other\n",
    "scalar_quoted": "A: &q 'quoted'\nB: *q\n",
    "map": "Base: &base\n  x: 1\n  y: 2\nCopy: *base\n",
    "map_unused": "Base: &base\n  x: 1\n",
    "seq": "L: &l\n  - a\n  - b\nM: *l\n",
    "seq_unused": "L: &l [a, b]\n",
    "flow_map": "Base: &b {x: 1, y: 2}\nCopy: *b\n",
    "flow_alias_in_seq": "A: &a 1\nL: [*a, *a, 2]\n",
    "merge": "Base: &base\n  x: 1\n  y: 2\nChild:\n  <<: *base\n  z: 3\n",
    "merge_override": "Base: &base\n  x: 1\n  y: 2\nChild:\n  <<: *base\n  x: 9\n",
    "merge_list": "A: &a\n  x: 1\nB: &b\n  y: 2\nC:\n  <<: [*a, *b]\n  z: 3\n",
    "merge_first": "Base: &base {x: 1}\nChild:\n  z: 3\n  <<: *base\n",
    "anchor_on_key": "&k key: v\nother: *k\n",
    "anchor_names": "A: &a-b.c_1 v\nB: *a-b.c_1\n",
    "anchor_comment": "A: &a hello # c\nB: *a # d\n",
    "anchor_block": "A: &a |\n  text\nB: *a\n",
    "anchor_tagged": "A: &a !Ref X\nB: *a\n",
    "anchor_tag_order": "A: !!str &a 5\nB: *a\n",
    "anchor_null": "A: &a\nB: *a\n",
    "anchor_nested": "A: &a\n  in: &b v\n  in2: *b\nB: *a\n",
    "alias_twice": "A: &a {x: 1}\nB: *a\nC: *a\n",
    "anchor_seq_item": "L:\n  - &i item\n  - *i\n",
    "anchor_map_in_seq": "L:\n  - &m\n    x: 1\n  - *m\n",
    "reanchor": "A: &a 1\nB: &a 2\nC: *a\n",
}
for k, v in ANCH.items():
    C[f"anc_{k}_fn"] = fn(v)
    C[f"anc_{k}_root"] = root(v)
C["anc_root_map"] = "&root\n" + HEAD + "Resources:\n" + FN
C["anc_resources"] = HEAD + "Resources: &res\n" + FN
C["anc_fn_props"] = HEAD + "Resources:\n  HelloFn:\n    Type: AWS::Serverless::Function\n    Properties: &p\n      Handler: app.handler\n      Runtime: python3.12\n  Other:\n    Type: AWS::Serverless::Function\n    Properties: *p\n"
C["anc_globals"] = HEAD + "Globals: &g\n  Function:\n    Timeout: 3\nResources:\n" + FN
C["anc_globals_function"] = HEAD + "Globals:\n  Function: &gf\n    Timeout: 3\nResources:\n" + FN + "Extra: *gf\n"
C["anc_globals_alias"] = HEAD + "Defaults: &d\n  Function:\n    Timeout: 3\nGlobals: *d\nResources:\n" + FN
C["anc_globals_fn_alias"] = HEAD + "Defaults: &d\n  Timeout: 3\nGlobals:\n  Function: *d\nResources:\n" + FN
C["anc_merge_globals"] = HEAD + "Base: &b\n  Timeout: 3\nGlobals:\n  Function:\n    <<: *b\n    MemorySize: 128\nResources:\n" + FN
C["anc_logging_alias"] = HEAD + "Lc: &lc\n  LogFormat: Text\nGlobals:\n  Function:\n    LoggingConfig: *lc\nResources:\n" + FN

# --- tags -------------------------------------------------------------------------------
TAGS = ["!!str 123", "!!str", "!!int '5'", "!!int 5", "!!float 1", "!!float '1.5'", "!!bool true",
        "!!null ''", "!!null", "!!binary aGVsbG8=", "!!timestamp 2001-12-14", "!!str true",
        "!!map {a: 1}", "!!seq [a, b]", "!!omap [a: 1, b: 2]", "!!set {a, b}",
        "!!pairs [a: 1, a: 2]", "!<tag:yaml.org,2002:str> x", "!<!local> x", "!<tag:example.com,2000:app> x",
        "!local%21bang x", "!e%20x y", "!!str%20 x", "! x", "!Ref%41 x", "!foo {a: 1}", "!foo [a]",
        "!!str |\n  block\n", "!foo |\n  block\n", "!!map\n  a: 1\n", "!!seq\n  - a\n",
        "!!str 'q'", "!!str \"dq\"", "!Sub\n  - x\n  - {}\n", "!!int 0x1F", "!!float .inf"]
for i, t in enumerate(TAGS):
    C[f"tag{i:02d}_fn"] = fn(f"Val: {t}\n" if "\n" not in t else f"Val: {t}")
    C[f"tag{i:02d}_seq"] = fn(f"Vals:\n  - {t}\n" if "\n" not in t else "Vals:\n  - " + t.replace("\n  ", "\n    "))
C["tag_on_root"] = "!!map\n" + HEAD + "Resources:\n" + FN
C["tag_on_resources"] = HEAD + "Resources: !!map\n" + FN
C["tag_on_globals"] = HEAD + "Globals: !!map\n  Function:\n    Timeout: 3\nResources:\n" + FN
C["tag_custom_map_globals"] = HEAD + "Globals: !G\n  Function:\n    Timeout: 3\nResources:\n" + FN
C["tag_key"] = fn("Map:\n  !!str 5: a\n  !k x: b\n")

# --- directives / document markers / multi-docs -----------------------------------------
DOC = {
    "yaml12": "%YAML 1.2\n---\n" + HEAD + "Resources:\n" + FN,
    "yaml11": "%YAML 1.1\n---\n" + HEAD + "Resources:\n" + FN,
    "yaml11_bools": "%YAML 1.1\n---\n" + HEAD + "Resources:\n" + FN + "      Flags: [yes, no, on, off, y]\n      Oct: 017\n      Sexa: 1:30\n",
    "yaml_bad": "%YAML 2.0\n---\n" + HEAD + "Resources:\n" + FN,
    "yaml_comment": "%YAML 1.2 # c\n---\n" + HEAD + "Resources:\n" + FN,
    "tag_dir": "%TAG ! tag:example.com,2000:\n---\n" + HEAD + "Resources:\n" + FN + "      X: !foo bar\n",
    "tag_dir_named": "%TAG !e! tag:example.com,2000:app/\n---\n" + HEAD + "Resources:\n" + FN + "      X: !e!foo bar\n",
    "tag_dir_named_unused": "%TAG !e! tag:example.com,2000:app/\n---\n" + HEAD + "Resources:\n" + FN,
    "tag_dir_both": "%YAML 1.2\n%TAG !e! tag:e.com:\n---\n" + HEAD + "Resources:\n" + FN + "      X: !e!a b\n",
    "tag_dir_dd": "%TAG !! tag:example.com,2000:\n---\n" + HEAD + "Resources:\n" + FN + "      X: !!foo bar\n",
    "unknown_dir": "%FOO bar baz\n---\n" + HEAD + "Resources:\n" + FN,
    "doc_start": "---\n" + HEAD + "Resources:\n" + FN,
    "doc_start_comment": "--- # hello\n" + HEAD + "Resources:\n" + FN,
    "doc_start_end": "---\n" + HEAD + "Resources:\n" + FN + "...\n",
    "doc_end_only": HEAD + "Resources:\n" + FN + "...\n",
    "doc_end_comment": HEAD + "Resources:\n" + FN + "... # bye\n",
    "doc_end_trailing": HEAD + "Resources:\n" + FN + "...\n# after\n",
    "doc_start_inline_map": "--- {a: 1, Resources: {F: {Type: AWS::Serverless::Function}}}\n",
    "comment_then_start": "# top\n---\n" + HEAD + "Resources:\n" + FN,
    "multi_doc": HEAD + "Resources:\n" + FN + "---\nSecond: doc\n",
    "multi_doc_empty": HEAD + "Resources:\n" + FN + "---\n",
    "multi_doc_end": HEAD + "Resources:\n" + FN + "...\n---\nB: 1\n",
    "two_markers": "---\n---\n" + HEAD,
    "dir_then_comment": "%YAML 1.2\n# c\n---\n" + HEAD + "Resources:\n" + FN,
    "dir_no_start": "%YAML 1.2\n" + HEAD,
    "yaml12_globals": "%YAML 1.2\n---\n" + HEAD + "Globals:\n  Function:\n    Timeout: 3\nResources:\n" + FN,
    "doc_start_globals_end": "---\n" + HEAD + "Globals:\n  Function:\n    Timeout: 3\nResources:\n" + FN + "...\n",
}
for k, v in DOC.items():
    C[f"doc_{k}"] = v

# --- comment after block scalar indicator -----------------------------------------------
BLK = ["|", "|-", "|+", ">", ">-", ">+", "|2", ">2", "|-2", "|2-"]
for i, ind in enumerate(BLK):
    C[f"blkc{i}_fn"] = fn(f"Code: {ind} # the code\n  line1\n  line2\n")
    C[f"blkc{i}_seq"] = fn(f"Lines:\n  - {ind} # c\n    a\n  - x\n")
    C[f"blkc{i}_glob"] = glob(f"Desc: {ind}   # note\n  text here\n")
C["blkc_tail"] = tail("      Code: |  # last\n        x\n")
C["blkc_desc_root"] = HEAD + "Description: > # about\n  multi\n  line\n\nResources:\n" + FN
C["blkc_keep_blank"] = fn("Code: |+ # keep\n  x\n\n\nNext: 1\n")
C["blkc_tagged"] = fn("Code: !Sub | # sub\n  ${AWS::Region}\n")
C["blkc_anchor"] = fn("Code: &c | # anchored\n  x\nCopy: *c\n")

# --- combinations -----------------------------------------------------------------------
C["combo_all"] = (
    "%YAML 1.2\n---\n# header\n" + HEAD
    + "Mappings: &m\n  M:\n    0x1F: 1e3\n    true: .inf\nGlobals:\n  Function:\n    Timeout: 0o17\n"
    + "    Desc: | # d\n      x\nResources:\n" + FN
    + "      When: 2001-12-14T21:59:43Z\n      Tag: !<tag:yaml.org,2002:str> x\n      Copy: *m\n...\n"
)
C["combo_merge_tags"] = fn("Base: &b !!map\n  x: !!int '1'\nKid:\n  <<: *b\n  ? [k]\n  : v\n")
C["combo_flow"] = fn("F: {0x1: 1e3, .nan: 2001-12-14T21:59:43Z, !!str 5: &x a, y: *x}\n")

for name, text in C.items():
    with open(os.path.join(OUT, name + ".yaml"), "w", newline="") as f:
        f.write(text)
print(len(C))

# --- deterministic mutations of the cases above -------------------------------------------
# Each takes a construct case and splices one or two construct fragments into it at a line
# boundary or inside a value, so constructs meet each other and the modifiers' insertions.
import random  # noqa: E402

FRAG = ["&a ", "*a", "!!str ", "!Ref ", "!<!x> ", "!e!y ", "0x1F", "1_0", "1e3", ".inf",
        "2001-12-14T21:59:43Z", "| # c\n  x\n", "<<: *a\n", "? [k]\n: v\n", "true: t\n",
        "%YAML 1.1\n---\n", "--- # d\n", "...\n", "'q'", "\"\\ud800\"", ": ", "- ", "# c\n"]
rnd = random.Random(20261126)
base = sorted(C)
fuzz = {}
for i in range(400):
    src = C[base[rnd.randrange(len(base))]]
    lines = src.splitlines(True)
    for _ in range(1 + rnd.randrange(2)):
        at = rnd.randrange(len(lines) + 1)
        frag = FRAG[rnd.randrange(len(FRAG))]
        if rnd.randrange(2) and at < len(lines) and ": " in lines[at]:
            k, v = lines[at].split(": ", 1)
            lines[at] = k + ": " + frag + v
        else:
            ind = " " * (len(lines[at]) - len(lines[at].lstrip(" "))) if at < len(lines) else ""
            lines.insert(at, ind + frag + ("" if frag.endswith("\n") else "\n"))
    fuzz[f"zz{i:03d}"] = "".join(lines)
for name, text in fuzz.items():
    with open(os.path.join(OUT, name + ".yaml"), "w", newline="") as f:
        f.write(text)
print(len(fuzz))
