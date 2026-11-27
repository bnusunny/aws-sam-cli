"""Reviewer's own differential corpus for r10/w3b (independent of tests/w3b-ruamel).

    python3 -I gen.py        # writes ./inputs/*.yaml (bytes, so CRLF / BOM / tabs survive)

Each input is a SAM-shaped template carrying one construct in a place the three init
modifiers read or write: the root, Globals, Globals.Function / Api, Resources, a function's
properties, or an untouched Outputs section. Expected results come from rec.py (upstream).
"""

import os

HERE = os.path.dirname(os.path.abspath(__file__))
OUT = os.path.join(HERE, "inputs")
os.makedirs(OUT, exist_ok=True)
for f in os.listdir(OUT):
    os.remove(os.path.join(OUT, f))

N = {}


def put(name, text):
    data = text.encode("utf-8") if isinstance(text, str) else text
    assert name not in N, name
    N[name] = data
    with open(os.path.join(OUT, name + ".yaml"), "wb") as f:
        f.write(data)


FN = "  Fn:\n    Type: AWS::Serverless::Function\n    Properties:\n      Handler: app.handler\n      Runtime: python3.12\n"
GLOB = "Globals:\n  Function:\n    Timeout: 3\n"


def tmpl(prop="", glob=GLOB, head="", tail="", res_extra=""):
    """A template with `prop` (lines at 6 spaces) under Fn.Properties."""
    return f"{head}AWSTemplateFormatVersion: '2010-09-09'\nTransform: AWS::Serverless-2016-10-31\n{glob}Resources:\n{FN}{prop}{res_extra}{tail}"


def both(name, prop="", **kw):
    """The same construct with and without a Globals section."""
    put(name + "_g", tmpl(prop, **kw))
    put(name + "_n", tmpl(prop, glob="", **kw))


# ---------------------------------------------------------------- scalars: every quoting style
SCALARS = {
    "plain": "hello world",
    "plain_colon": "a:b",
    "plain_hash": "a #b",
    "plain_url": "http://x.y/z?q=1#f",
    "sq": "'it''s'",
    "sq_empty": "''",
    "sq_multi": "'line one\n        line two'",
    "dq": '"tab\\there"',
    "dq_uni": '"\\u00e9\\U0001F600\\x41"',
    "dq_esc_all": '"\\0\\a\\b\\e\\f\\n\\r\\v\\N\\_\\L\\P\\/\\ \\""',
    "dq_cont": '"first \\\n        second"',
    "dq_multi": '"a\n        b\n\n        c"',
    "dq_empty": '""',
    "yes": "yes",
    "No": "No",
    "on": "on",
    "y": "y",
    "tilde": "~",
    "null": "null",
    "Null": "Null",
    "true": "True",
    "int_dec": "42",
    "int_neg": "-17",
    "int_plus": "+5",
    "int_lead0": "0755",
    "int_0o": "0o17",
    "int_hex": "0xFF",
    "int_hexlow": "0xdeadbeef",
    "int_bin": "0b1010",
    "int_us": "1_000_000",
    "int_sexa": "190:20:30",
    "int_big": "123456789012345678901234567890",
    "flt": "3.14",
    "flt_exp": "6.02e+23",
    "flt_Exp": "1E10",
    "flt_dot": ".5",
    "flt_trail": "5.",
    "flt_inf": ".inf",
    "flt_ninf": "-.Inf",
    "flt_nan": ".NaN",
    "flt_us": "1_0.5",
    "flt_sexa": "20:30.15",
    "flt_lead0": "00.10",
    "flt_neg0": "-0.0",
    "ts_date": "2001-12-14",
    "ts_t": "2001-12-14t21:59:43.10-05:00",
    "ts_sp": "2001-12-14 21:59:43.10 -5",
    "ts_z": "2001-12-15T02:59:43.1Z",
    "ts_nofrac": "2002-12-14 01:02:03",
    "ts_bad": "2001-13-45",
    "ver": "1.2.3",
    "dash": "- not a seq",
    "q_dash": "'- x'",
    "date_like_str": "'2001-12-14'",
    "long_plain": " ".join(["word%d" % i for i in range(40)]),
    "long_dq": '"' + "x" * 120 + ' y z"',
    "long_nospace": "a" * 200,
    "uni_plain": "héllo wörld 日本語 😀",
    "uni_rtl": "שלום",
    "nbsp": "a\u00a0b",
    "zwsp": "a\u200bb",
    "ctrl_dq": '"bell\\x07"',
    "nel": '"x\\x85y"',
    "bom_mid": '"a\\ufeffb"',
}
for k, v in SCALARS.items():
    both("sc_" + k, f"      Description: {v}\n")
    put("sc_glob_" + k, tmpl(glob=f"Globals:\n  Function:\n    Timeout: 3\n    Description: {v}\n"))

# keys in every style
for k, key in {
    "sq": "'Quoted Key'",
    "dq": '"Dq Key"',
    "int": "1",
    "float": "1.5",
    "bool": "true",
    "null": "null",
    "tilde": "~",
    "date": "2020-01-01",
    "hex": "0x10",
    "long": "k" * 140,
    "uni": "клуч",
    "colon_q": "'a: b'",
    "explicit": "? complex",
    "explicit_seq": "? [a, b]",
    "explicit_map": "? {a: 1}",
    "flow_seq": "[a, b]",
    "flow_map": "{x: 1}",
    "anch": "&k akey",
    "tagged": "!!str 5",
    "empty_q": "''",
}.items():
    if key.startswith("?"):
        put("key_" + k, tmpl(f"      {key}\n      : value\n"))
    else:
        put("key_" + k, tmpl(f"      {key}: value\n"))
put("key_explicit_noval", tmpl("      ? lonely\n"))
put("key_null_empty", tmpl("      : novalue_key\n"))
put("key_explicit_block", tmpl("      ? - a\n        - b\n      : v\n"))

# ---------------------------------------------------------------- comments in odd places
put("cm_head", "# head 1\n\n# head 2\n" + tmpl())
put("cm_tail", tmpl(tail="# trailing\n"))
put("cm_tail_blank", tmpl(tail="\n\n# trailing after blanks\n\n"))
put("cm_only_at_end_nl", tmpl(tail="# no newline at end"))
put("cm_after_key", tmpl(glob="Globals: # g comment\n  Function: # f comment\n    Timeout: 3 # t comment\n"))
put("cm_between_globals", tmpl(glob="Globals:\n  # inner\n  Function:\n    # before timeout\n    Timeout: 3\n    # after timeout\n\n"))
put("cm_globals_end", tmpl(glob="Globals:\n  Function:\n    Timeout: 3\n# end of globals\n\n"))
put("cm_globals_end_indented", tmpl(glob="Globals:\n  Function:\n    Timeout: 3\n    # indented end of globals\n"))
put("cm_api_present", tmpl(glob="Globals:\n  Function:\n    Timeout: 3 # x\n  Api: # api\n    Cors: '*' # c\n"))
put("cm_seq_items", tmpl("      Layers:\n        # first\n        - a # a\n        # mid\n        - b\n        # after\n"))
put("cm_flow", tmpl("      Tags: {a: 1, # c1\n        b: 2}\n"))
put("cm_flow_seq", tmpl("      L: [a, # c1\n        b]\n"))
put("cm_after_dash", tmpl("      L:\n        - # empty item comment\n          k: v\n"))
put("cm_after_colon_nested", tmpl("      E: # c\n        # c2\n        K: v\n"))
put("cm_col0_in_nested", tmpl("      E:\n        K: v\n# col0 between\n        J: w\n"))
put("cm_no_space", tmpl("      D: x #nospace\n"))
put("cm_hash_in_value", tmpl("      D: x#y\n"))
put("cm_before_resources", tmpl(glob=GLOB + "# before resources\n"))
put("cm_before_globals_n", "AWSTemplateFormatVersion: '2010-09-09'\n# before res\nResources:\n" + FN)
put("cm_between_docs_start", "# c\n---\n" + tmpl())
put("cm_unicode", tmpl(glob="Globals: # ünïcödé 😀\n  Function:\n    Timeout: 3\n"))
put("cm_tab_before", tmpl(glob="Globals:\n  Function:\n    Timeout: 3\t# tab before comment\n"))
put("cm_long", tmpl(glob="Globals:\n  Function:\n    Timeout: 3  # " + "c" * 200 + "\n"))
put("cm_function_null", tmpl(glob="Globals:\n  Function: # nothing\n  Api:\n    Cors: x\n"))
put("cm_function_last", tmpl(glob="Globals:\n  Api:\n    Cors: x\n  Function:\n    Timeout: 3\n    # last comment in function\n"))
put("cm_resources_last", tmpl(tail="  # last comment in resources\n"))

# ---------------------------------------------------------------- block scalars with indicators
for ind in ["|", "|-", "|+", ">", ">-", ">+", "|2", "|2-", "|+2", ">1", "|-2", ">2+"]:
    nm = ind.replace("|", "lit").replace(">", "fold").replace("-", "strip").replace("+", "keep")
    body = "        line1\n          more\n\n        line3\n"
    if ind.endswith("1") or "1" in ind:
        body = "       x\n        y\n"
    both("bs_" + nm, f"      Code: {ind}\n{body}")
    put("bs_glob_" + nm, tmpl(glob=f"Globals:\n  Function:\n    Timeout: 3\n    Description: {ind}\n{body}"))
    put("bs_cmt_" + nm, tmpl(f"      Code: {ind} # comment after indicator\n        text\n"))
    put("bs_last_" + nm, tmpl(tail=f"Outputs:\n  O:\n    Value: {ind}\n      tail text\n\n\n"))
put("bs_trailing_spaces", tmpl("      Code: |\n        a   \n        b\t\n"))
put("bs_leading_blank", tmpl("      Code: |\n\n        after blank\n"))
put("bs_empty", tmpl("      Code: |\n      Next: x\n"))
put("bs_empty_keep", tmpl("      Code: |+\n\n      Next: x\n"))
put("bs_more_indented", tmpl("      Code: >\n        a\n          b\n        c\n"))
put("bs_in_seq", tmpl("      L:\n        - |\n          x\n        - >-\n          y\n"))
put("bs_uni", tmpl("      Code: |\n        日本語 😀\n        é\n"))
put("bs_long_line", tmpl("      Code: |\n        " + "z" * 300 + "\n"))
put("bs_tab_content", tmpl("      Code: |\n        a\tb\n        \tc\n"))
put("bs_globals_function_block", tmpl(glob="Globals:\n  Function:\n    Timeout: 3\n    Code: |\n      x\n\n"))
put("bs_folded_long", tmpl("      Code: >\n        " + " ".join(["w"] * 80) + "\n"))
put("bs_hash_inside", tmpl("      Code: |\n        # not a comment\n        x\n"))

# ---------------------------------------------------------------- anchors / aliases / merges
both("an_scalar", "      Description: &d hello\n      Handler2: *d\n")
both("an_map_alias", "      Env: &e\n        Variables:\n          A: 1\n      Env2: *e\n")
both("an_seq_alias", "      L: &l [a, b]\n      L2: *l\n")
both("an_unused", "      Description: &unused hello\n")
both("an_merge", "      Env: &e\n        A: 1\n      Env2:\n        <<: *e\n        B: 2\n")
both("an_merge_list", "      E1: &a {x: 1}\n      E2: &b {y: 2}\n      E3:\n        <<: [*a, *b]\n        z: 3\n")
both("an_merge_override", "      E1: &a {x: 1, y: 1}\n      E3:\n        y: 9\n        <<: *a\n")
both("an_merge_flow", "      E1: &a {x: 1}\n      E3: {<<: *a, z: 3}\n")
both("an_tagged", "      E: &a !!map {x: 1}\n      F: *a\n")
both("an_name_odd", "      E: &a-b.c_1 v\n      F: *a-b.c_1\n")
both("an_redefine", "      E: &a 1\n      F: &a 2\n      G: *a\n")
both("an_undefined", "      G: *nope\n")
both("an_alias_key", "      E: &k key\n      M:\n        *k : v\n")
both("an_empty_node", "      E: &a\n      F: *a\n")
both("an_self_recursive", "      E: &a [*a]\n")
both("an_seq_items", "      L:\n        - &i1 one\n        - *i1\n")
# aliases that touch what the modifiers edit
put("an_globals_anchor", "AWSTemplateFormatVersion: '2010-09-09'\nGlobals: &g\n  Function:\n    Timeout: 3\nResources:\n" + FN + "Outputs:\n  G: *g\n")
put("an_globals_alias", "Base: &g\n  Function:\n    Timeout: 3\nGlobals: *g\nResources:\n" + FN)
put("an_function_alias", "Base: &f\n  Timeout: 3\nGlobals:\n  Function: *f\nResources:\n" + FN)
put("an_function_anchor_used_elsewhere", "Globals:\n  Function: &f\n    Timeout: 3\nResources:\n" + FN + "Outputs:\n  O: *f\n")
put("an_function_merge", "Base: &f\n  Timeout: 3\nGlobals:\n  Function:\n    <<: *f\n    MemorySize: 128\nResources:\n" + FN)
put("an_function_merge_only", "Base: &f\n  Timeout: 3\nGlobals:\n  Function:\n    <<: *f\nResources:\n" + FN)
put("an_globals_merge", "Base: &g\n  Function:\n    Timeout: 3\nGlobals:\n  <<: *g\nResources:\n" + FN)
put("an_root_merge_globals", "Base: &b\n  Globals:\n    Function:\n      Timeout: 3\n<<: *b\nResources:\n" + FN)
put("an_root_merge_resources", "Base: &b\n  Resources:\n" + "\n".join("  " + l for l in FN.splitlines()) + "\n<<: *b\n")
put("an_resources_alias", "X: &r\n" + FN + "Resources: *r\n")
put("an_resources_anchor_out", "Resources: &r\n" + FN + "Outputs:\n  R: *r\n")
put("an_api_alias", "Base: &a\n  Cors: x\nGlobals:\n  Function:\n    Timeout: 3\n  Api: *a\nResources:\n" + FN)
put("an_root_anchor", "&root\nResources:\n" + FN)
put("an_root_anchor_globals", "&root\nGlobals:\n  Function:\n    Timeout: 3\nResources:\n" + FN)
put("an_function_props_alias", "Resources:\n  Fn: &fn\n    Type: AWS::Serverless::Function\n    Properties:\n      Handler: a\n  Fn2: *fn\n")
put("an_billion", "a: &a [x, x, x, x, x, x, x, x, x, x]\nb: &b [*a, *a, *a, *a, *a, *a, *a, *a, *a, *a]\nc: &c [*b, *b, *b, *b, *b, *b, *b, *b, *b, *b]\nd: &d [*c, *c, *c, *c, *c, *c, *c, *c, *c, *c]\nResources:\n" + FN)

# ---------------------------------------------------------------- flow / block mixes
put("fl_globals_flow", tmpl(glob="Globals: {Function: {Timeout: 3}}\n"))
put("fl_globals_flow_multiline", tmpl(glob="Globals: {\n  Function: {Timeout: 3},\n  Api: {Cors: x}\n}\n"))
put("fl_function_flow", tmpl(glob="Globals:\n  Function: {Timeout: 3, MemorySize: 128}\n"))
put("fl_function_flow_empty", tmpl(glob="Globals:\n  Function: {}\n"))
put("fl_api_flow", tmpl(glob="Globals:\n  Function:\n    Timeout: 3\n  Api: {Cors: x}\n"))
put("fl_resources_flow", "AWSTemplateFormatVersion: '2010-09-09'\nResources: {Fn: {Type: AWS::Serverless::Function, Properties: {Handler: a}}}\n")
put("fl_root_flow", "{AWSTemplateFormatVersion: '2010-09-09', Resources: {Fn: {Type: AWS::Serverless::Function}}}\n")
put("fl_root_flow_globals", "{Globals: {Function: {Timeout: 3}}, Resources: {Fn: {Type: AWS::Serverless::Function}}}\n")
put("fl_json", '{"AWSTemplateFormatVersion": "2010-09-09", "Resources": {"Fn": {"Type": "AWS::Serverless::Function", "Properties": {"Handler": "a"}}}}\n')
put("fl_json_globals", '{\n  "Globals": {"Function": {"Timeout": 3}},\n  "Resources": {"Fn": {"Type": "AWS::Serverless::Function"}}\n}\n')
put("fl_json_pretty", '{\n    "Resources": {\n        "Fn": {\n            "Type": "AWS::Serverless::Function",\n            "Properties": {\n                "Handler": "a"\n            }\n        }\n    }\n}\n')
put("fl_seq_of_maps", tmpl("      L: [{a: 1}, {b: 2}]\n"))
put("fl_nested_block_in_flow", tmpl("      L: [a, [b, [c, {d: [e]}]]]\n"))
put("fl_trailing_comma", tmpl("      L: [a, b, ]\n      M: {a: 1, }\n"))
put("fl_single_pair", tmpl("      L: [a: 1, b]\n"))
put("fl_quoted_in_flow", tmpl("      L: ['a, b', \"c]d\", e}f]\n"))
put("fl_empty_values", tmpl("      M: {a, b: , c: ~}\n"))
put("fl_long", tmpl("      L: [" + ", ".join("item%03d" % i for i in range(60)) + "]\n"))
put("fl_long_map", tmpl("      M: {" + ", ".join("k%02d: v%02d" % (i, i) for i in range(40)) + "}\n"))
put("fl_intrinsics", tmpl("      R: !Join ['', [!Ref A, !GetAtt B.Arn, !Sub '${X}']]\n      S: !If [C, !Ref D, !Ref 'AWS::NoValue']\n"))
put("fl_block_seq_indentless", tmpl("      L:\n      - a\n      - b\n"))
put("fl_block_seq_indented", tmpl("      L:\n          - a\n          - b\n"))
put("fl_seq_in_seq", tmpl("      L:\n        - - a\n          - b\n        - - c\n"))
put("fl_map_in_seq_compact", tmpl("      L:\n        - a: 1\n          b: 2\n        - c: 3\n"))
put("fl_odd_indent", "Resources:\n   Fn:\n      Type: AWS::Serverless::Function\n      Properties:\n         Handler: a\n")
put("fl_indent_4", "Globals:\n    Function:\n        Timeout: 3\nResources:\n    Fn:\n        Type: AWS::Serverless::Function\n")
put("fl_indent_1", "Globals:\n Function:\n  Timeout: 3\nResources:\n Fn:\n  Type: AWS::Serverless::Function\n")
put("fl_mixed_indent_seq", "Globals:\n  Function:\n    Layers:\n    - a\n    - b\nResources:\n" + FN)

# ---------------------------------------------------------------- tags
for k, t in {
    "str": "!!str 123",
    "int": "!!int '42'",
    "float": "!!float 1",
    "bool": "!!bool yes",
    "null": "!!null ''",
    "binary": "!!binary aGVsbG8=",
    "ts": "!!timestamp 2001-12-14",
    "set": "!!set {a, b}",
    "omap": "!!omap [a: 1, b: 2]",
    "pairs": "!!pairs [a: 1, a: 2]",
    "seq": "!!seq [a]",
    "map": "!!map {a: 1}",
    "verbatim": "!<tag:yaml.org,2002:str> v",
    "verbatim_local": "!<!foo> v",
    "local": "!Foo bar",
    "local_map": "!Foo {a: 1}",
    "local_seq": "!Foo [a]",
    "local_empty": "!Foo",
    "pct": "!foo%21bar x",
    "excl": "! x",
    "ref": "!Ref Thing",
    "getatt": "!GetAtt A.B",
    "sub_block": "!Sub |\n        ${A}\n        x",
    "py": "!!python/name:os.system x",
    "unknown_ss": "!!foo bar",
    "named_undeclared": "!e!x v",
}.items():
    both("tg_" + k, f"      Value: {t}\n")
put("tg_named_declared", "%TAG !e! tag:example.com,2000:\n---\n" + tmpl("      V: !e!thing x\n"))
put("tg_secondary_redef", "%TAG !! tag:example.com,2000:\n---\n" + tmpl("      V: !!thing x\n"))
put("tg_primary_redef", "%TAG ! tag:example.com,2000:\n---\n" + tmpl("      V: !thing x\n"))
put("tg_globals_tagged", tmpl(glob="Globals: !!map\n  Function:\n    Timeout: 3\n"))
put("tg_function_tagged", tmpl(glob="Globals:\n  Function: !Custom\n    Timeout: 3\n"))
put("tg_resources_tagged", "Resources: !!map\n" + FN)
put("tg_root_tagged", "--- !!map\nResources:\n" + FN)
put("tg_root_custom", "--- !Template\nResources:\n" + FN)

# ---------------------------------------------------------------- directives / multi-doc
put("dc_yaml11", "%YAML 1.1\n---\n" + tmpl())
put("dc_yaml12", "%YAML 1.2\n---\n" + tmpl("      O: 0o17\n      Y: yes\n"))
put("dc_yaml13", "%YAML 1.3\n---\n" + tmpl())
put("dc_yaml20", "%YAML 2.0\n---\n" + tmpl())
put("dc_unknown", "%FOO bar\n---\n" + tmpl())
put("dc_start", "---\n" + tmpl())
put("dc_start_end", "---\n" + tmpl() + "...\n")
put("dc_end_only", tmpl() + "...\n")
put("dc_end_then_comment", tmpl() + "...\n# after end\n")
put("dc_two_docs", tmpl() + "---\nOther: doc\n")
put("dc_two_docs_end", tmpl() + "...\n---\nOther: doc\n")
put("dc_empty_second", tmpl() + "---\n")
put("dc_start_comment", "--- # start comment\n" + tmpl())
put("dc_empty", "")
put("dc_only_comment", "# just a comment\n")
put("dc_only_start", "---\n")
put("dc_null_doc", "~\n")
put("dc_scalar_root", "just a string\n")
put("dc_seq_root", "- a\n- b\n")
put("dc_int_root", "42\n")
put("dc_globals_null", "Globals:\nResources:\n" + FN)
put("dc_globals_empty_map", "Globals: {}\nResources:\n" + FN)
put("dc_globals_empty_str", "Globals: ''\nResources:\n" + FN)
put("dc_globals_zero", "Globals: 0\nResources:\n" + FN)
put("dc_globals_scalar", "Globals: yes\nResources:\n" + FN)
put("dc_globals_seq", "Globals: [a]\nResources:\n" + FN)
put("dc_function_scalar", "Globals:\n  Function: x\nResources:\n" + FN)
put("dc_function_seq", "Globals:\n  Function: [a]\nResources:\n" + FN)
put("dc_api_scalar", "Globals:\n  Function: {Timeout: 3}\n  Api: x\nResources:\n" + FN)
put("dc_no_resources", "AWSTemplateFormatVersion: '2010-09-09'\nGlobals:\n  Function:\n    Timeout: 3\n")
put("dc_resources_null", "Resources:\n")
put("dc_resources_seq", "Resources: [a]\n")
put("dc_resources_str", "Resources: abc\n")
put("dc_resources_has_insights", "Resources:\n" + FN + "  ApplicationResourceGroup:\n    Type: Old\n")
put("dc_globals_last", "Resources:\n" + FN + GLOB)
put("dc_globals_dupe", "Globals:\n  Function:\n    Timeout: 3\nResources:\n" + FN + "Globals:\n  Api:\n    Cors: x\n")
put("dc_function_has_tracing", tmpl(glob="Globals:\n  Function:\n    Tracing: PassThrough\n    LoggingConfig: old\n"))

# ---------------------------------------------------------------- duplicate keys
put("dup_prop", tmpl("      Handler: dup.handler\n"))
put("dup_globals_function", "Globals:\n  Function:\n    Timeout: 3\n  Function:\n    MemorySize: 1\nResources:\n" + FN)
put("dup_root_resources", "Resources:\n" + FN + "Resources:\n" + FN)
put("dup_flow", tmpl("      M: {a: 1, a: 2}\n"))
put("dup_merge_and_key", tmpl("      E1: &a {x: 1}\n      E3:\n        <<: *a\n        <<: *a\n"))

# ---------------------------------------------------------------- whitespace: CRLF / CR / BOM / tabs
base = tmpl("      D: x # c\n      Code: |\n        a\n        b\n", head="# head\n")
put("ws_crlf", base.replace("\n", "\r\n"))
put("ws_crlf_ng", tmpl(glob="").replace("\n", "\r\n"))
put("ws_cr", base.replace("\n", "\r"))
put("ws_mixed_eol", base.replace("\n", "\r\n", 3))
put("ws_bom", b"\xef\xbb\xbf" + base.encode())
put("ws_bom_crlf", b"\xef\xbb\xbf" + base.replace("\n", "\r\n").encode())
put("ws_bom_ng", b"\xef\xbb\xbf" + tmpl(glob="").encode())
put("ws_tab_after_colon", tmpl("      D:\tx\n"))
put("ws_tab_indent", tmpl("      D:\n\t- x\n"))
put("ws_tab_in_flow", tmpl("      D: [a,\tb]\n"))
put("ws_tab_after_value", tmpl("      D: x\t\n"))
put("ws_trailing_spaces", tmpl("      D: x   \n      E: y \n"))
put("ws_no_final_nl", tmpl().rstrip("\n"))
put("ws_many_blank_lines", tmpl().replace("Resources:\n", "\n\n\nResources:\n\n\n"))
put("ws_blank_with_spaces", tmpl().replace("Resources:\n", "   \nResources:\n"))
put("ws_utf16", "\ufeff".encode("utf-16-le") + tmpl().encode("utf-16-le"))
put("ws_latin1", tmpl("      D: caf\xe9\n").encode("latin-1"))
put("ws_nul", tmpl("      D: a\x00b\n"))
put("ws_ctrl_plain", tmpl("      D: a\x07b\n"))
put("ws_ls_ps", tmpl("      D: a\u2028b\u2029c\n"))
put("ws_nel_raw", tmpl("      D: a\x85b\n"))

# ---------------------------------------------------------------- long lines / width
put("wd_plain_80", tmpl("      D: " + ("abcdefghi " * 9).strip() + "\n"))
put("wd_plain_81", tmpl("      D: " + ("abcdefghi " * 9) + "xy\n"))
put("wd_plain_300", tmpl("      D: " + ("lorem ipsum " * 25).strip() + "\n"))
put("wd_sq_long", tmpl("      D: '" + ("it's long " * 15).replace("'", "''").strip() + "'\n"))
put("wd_dq_long_esc", tmpl('      D: "' + ("tab\\t " * 30) + '"\n'))
put("wd_key_long", tmpl("      " + "K" * 130 + ": v\n"))
put("wd_deep_long", tmpl("      A:\n        B:\n          C:\n            D:\n              E: " + "x " * 50 + "\n"))
put("wd_url_long", tmpl("      D: https://example.com/" + "a/" * 60 + "\n"))
put("wd_multiline_plain", tmpl("      D: first\n        second\n\n        fourth\n"))
put("wd_glob_long", tmpl(glob="Globals:\n  Function:\n    Description: " + "word " * 30 + "\n"))

# ---------------------------------------------------------------- deep nesting
put("deep_map_30", tmpl("".join("      " + "  " * i + f"k{i}:\n" for i in range(30)) + "      " + "  " * 30 + "v: 1\n"))
put("deep_seq_30", tmpl("      L:\n" + "".join("        " + "  " * i + "-\n" for i in range(30)) + "        " + "  " * 30 + "- x\n"))
put("deep_flow_50", tmpl("      L: " + "[" * 50 + "x" + "]" * 50 + "\n"))
put("deep_flow_map_40", tmpl("      L: " + "{a: " * 40 + "x" + "}" * 40 + "\n"))

# ---------------------------------------------------------------- round 2: targeted probes
put("p_key_1100", tmpl("      " + "K" * 1100 + ": v\n"))
put("p_key_1100_glob", tmpl(glob="Globals:\n  Function:\n    " + "K" * 1100 + ": v\n"))
put("p_yaml11_mantissa", "%YAML 1.1\n---\n" + tmpl("      E: 1e3\n      F: 1.0e+3\n"))
put("p_yaml11_sexa_bool", "%YAML 1.1\n---\n" + tmpl("      A: 1:30\n      B: yes\n      C: 0b101\n      D: 0x_1F\n"))
put("p_yaml12_octal", "%YAML 1.2\n---\n" + tmpl("      A: 0o17\n      B: 017\n      C: yes\n"))
put("p_plane16", tmpl("      D: \"\U0010F800 x\"\n"))
put("p_plane16_plain", tmpl("      D: a\U0010FFFDb\n"))
put("p_surrogate_esc", tmpl("      D: \"\\ud83d\\ude00\"\n"))
put("p_lone_surrogate", tmpl("      D: \"\\udc00\"\n"))
put("p_flow_comment_function", tmpl(glob="Globals:\n  Function: {Timeout: 3} # c\n  Api: {Cors: x} # d\n"))
put("p_globals_comment_only_function", tmpl(glob="Globals:\n  # only a comment\n  Function:\n    Timeout: 3\n"))
put("p_globals_after_resources_cm", "Resources:\n" + FN + "# end\nGlobals:\n  Function:\n    Timeout: 3\n# tail\n")
put("p_function_keep_block_last", tmpl(glob="Globals:\n  Function:\n    Code: |+\n      x\n\n\n  Api:\n    Cors: y\n"))
put("p_function_fold_last_eof", "Resources:\n" + FN + "Globals:\n  Function:\n    Code: >+\n      x\n\n")
put("p_resources_block_keep_last", "Globals:\n  Function:\n    Timeout: 3\nResources:\n" + FN + "      Code: |+\n        x\n\n\n")
put("p_root_seq_of_maps_merge", "Globals: &g\n  Function: &f {Timeout: 3}\nResources:\n" + FN + "Outputs:\n  O:\n    Value: *f\n")
put("p_set_key_in_globals", tmpl(glob="Globals:\n  Function: !!set\n    ? a\n    ? b\n"))
put("p_omap_globals", tmpl(glob="Globals: !!omap\n  - Function:\n      Timeout: 3\n"))
put("p_omap_function", tmpl(glob="Globals:\n  Function: !!omap\n    - Timeout: 3\n"))
put("p_tagged_function_map", tmpl(glob="Globals:\n  Function: !Thing {Timeout: 3}\n"))
put("p_anchor_on_tracing_existing", tmpl(glob="Globals:\n  Function:\n    Tracing: &t PassThrough\n  Api:\n    TracingEnabled: *t\n"))
put("p_anchor_globals_function_null", tmpl(glob="Globals:\n  Function: &f\n  Api: *f\n"))
put("p_merge_into_function_from_api", "Globals:\n  Api: &a\n    Cors: x\n  Function:\n    <<: *a\nResources:\n" + FN)
put("p_explicit_doc_end_yaml12", "%YAML 1.2\n---\n" + tmpl() + "...\n")
put("p_tag_dir_globals", "%TAG !c! tag:custom,2000:\n---\n" + tmpl(glob="Globals: !c!g\n  Function:\n    Timeout: 3\n"))
put("p_dq_folding_long", tmpl("      D: \"" + "ab " * 60 + "\\n" + "cd " * 40 + "\"\n"))
put("p_sq_with_newlines", tmpl("      D: 'a\n\n        b\n        c'\n"))
put("p_plain_trailing_colon", tmpl("      D: abc:\n"))
put("p_key_with_hash", tmpl("      'a #b': 1\n      a#b: 2\n"))
put("p_null_key_and_value", tmpl("      ~: ~\n"))
put("p_bool_keys_dupe", tmpl("      true: 1\n      True: 2\n"))
put("p_int_float_key_dupe", tmpl("      1: a\n      1.0: b\n"))
put("p_complex_key_dupe", tmpl("      ? [a]\n      : 1\n      ? [a]\n      : 2\n"))
put("p_empty_flow_seq_api", tmpl(glob="Globals:\n  Function:\n    Timeout: 3\n  Api: []\n"))
put("p_api_null_comment", tmpl(glob="Globals:\n  Function:\n    Timeout: 3\n  Api: # nothing\n"))
put("p_globals_indent_seq_after", tmpl(glob="Globals:\n  Function:\n    Layers:\n    - a\n    # c\n    - b\n"))
put("p_comment_before_doc_end", tmpl() + "# before end\n...\n")
put("p_win_path_strings", tmpl("      D: C:\\Users\\x\n      E: \"C:\\\\Users\"\n"))
put("p_emoji_key", tmpl("      😀: v\n"))
put("p_long_seq_item", tmpl("      L:\n        - " + "w " * 70 + "\n"))
put("p_inline_seq_in_globals", tmpl(glob="Globals:\n  Function:\n    Layers: [a, b]  # layers\n    Timeout: 3\n"))


# ---------------------------------------------------------------- round 2: seeded stacking
import random  # noqa: E402

SNIP = [v for v in SCALARS.values() if "\n" not in v]
SLOT_PROP = [
    "      Desc: {s}\n", "      L: [{s}, x]\n", "      M: {{k: {s}}}\n", "      {s}: keyed\n",
    "      E: &e{i} {s}\n      F: *e{i}\n", "      T: !Tag {s}\n", "      C: | # c\n        {s}\n",
    "      # {s}\n", "      Q: '{s}'\n",
]
SLOT_GLOB = [
    "    Desc: {s}\n", "    Env: {{V: {s}}}\n", "    # {s}\n", "    L:\n    - {s}\n", "    X: &g{i} {s}\n",
]
rnd = random.Random(1174)
for i in range(300):
    props = "".join(rnd.choice(SLOT_PROP).format(s=rnd.choice(SNIP), i=i) for _ in range(rnd.randint(1, 3)))
    g = rnd.randrange(4)
    glob = ["", GLOB, "Globals:\n  Function:\n" + "".join(rnd.choice(SLOT_GLOB).format(s=rnd.choice(SNIP), i=i) for _ in range(2)),
            "Globals:\n  Api:\n    Cors: x\n"][g]
    head = rnd.choice(["", "# h\n", "---\n", "%YAML 1.1\n---\n", "%YAML 1.2\n---\n"])
    put(f"st{i:03d}", tmpl(props, glob=glob, head=head))

print(len(N), "inputs")
