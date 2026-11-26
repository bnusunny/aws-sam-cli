"""Diversity stats over the oracle's corpus JSONL: python3 -I corpus_stats.py corpus.jsonl"""

import base64
import hashlib
import json
import re
import sys

recs = [json.loads(line) for line in open(sys.argv[1])]
inputs = [base64.b64decode(r["input_b64"]).decode() for r in recs]
hashes = {hashlib.sha256(t.encode()).hexdigest() for t in inputs}


def norm(t):
    # collapse names/runtimes/handlers to see structural duplicates
    t = re.sub(r"#.*", "#", t)
    t = re.sub(r":\s+\S.*", ": V", t)
    return t


shapes = {hashlib.sha256(norm(t).encode()).hexdigest() for t in inputs}

feats = {
    "block_literal |": r":\s*\|[-+0-9]*\s*$",
    "block_folded >": r":\s*>[-+0-9]*\s*$",
    "block with indicator/chomp": r":\s*[|>][-+0-9]+\s*$",
    "flow mapping {..}": r":\s*\{.*\}\s*(#.*)?$",
    "flow seq [..]": r":\s*!?\w*\s*\[.*\]\s*(#.*)?$",
    "nested flow": r"\[[^\]]*\[|\{[^}]*\{|\[[^\]]*\{",
    "full-line comment": r"^\s*#",
    "eol comment": r"\S\s+#\s",
    "comment col0 between nested keys": r"^#.*\n\s+\S",
    "double-quoted": r"\"[^\"]*\"",
    "single-quoted": r"'[^']*'",
    "escape in dq": r"\"[^\"]*\\[^\"]*\"",
    "line > 80 cols": r"^.{81,}$",
    "Globals:": r"^Globals:",
    "Globals.Function": r"^Globals:[ ]*\n(?:[ ]+[^\n]*\n|\n)*?[ ]{2}Function:",
    "Globals.Api": r"^Globals:[ ]*\n(?:[ ]+[^\n]*\n|\n)*?[ ]{2}Api:",
    "Tracing already set": r"^\s+Tracing:",
    "LoggingConfig already": r"LoggingConfig:",
    "!Ref": r"!Ref\b",
    "!Sub": r"!Sub\b",
    "!GetAtt": r"!GetAtt\b",
    "!If/!Equals/!Not": r"!(If|Equals|Not|And|Or)\b",
    "!Join/!Select/!Split": r"!(Join|Select|Split|FindInMap|ImportValue|Base64|Cidr|GetAZs)\b",
    "Fn:: long form": r"Fn::",
    "anchors/aliases": r"[&*][A-Za-z]\w*\s*$",
    "doc markers ---/...": r"^(---|\.\.\.)\s*$",
    "seq not indented (- at key col)": r"^(\s*)\w[^:\n]*:\s*\n\1- ",
    "seq indented": r"^(\s*)\w[^:\n]*:\s*\n\1\s+- ",
    "multi-line plain scalar": r"^[ ]+\w[^:\n#]*:[ ]+[^|>\s'\"!\[{&*][^\n:]*\n[ ]+[^\s:#-][^:\n]*\n",
    "blank lines inside mapping": r"\n[ ]*\n[ ]+\S",
    "tabs": r"\t",
    "CRLF": r"\r",
    "non-ASCII": r"[^\x00-\x7f]",
    "yes/no/on/off values": r":\s+(yes|no|on|off|Yes|No|On|Off|y|n)\s*$",
    "null/~": r":\s+(null|~|Null)\s*$",
    "empty value": r":\s*$",
    "Conditions:": r"^Conditions:",
    "Outputs:": r"^Outputs:",
    "Parameters:": r"^Parameters:",
    "Metadata:": r"^Metadata:",
    "Transform list": r"^Transform:\s*\n|^Transform:\s*\[",
}
counts = {}
for name, pat in feats.items():
    rx = re.compile(pat, re.M)
    counts[name] = sum(1 for t in inputs if rx.search(t))

errs = {k: sum(1 for r in recs if not r[k]["ok"]) for k in ("tracing", "application_insights", "structured_logging", "all")}
warns = {k: sum(1 for r in recs if r[k]["warn"]) for k in ("tracing", "application_insights", "structured_logging", "all")}
print(json.dumps({"files": len(recs), "distinct_sha256": len(hashes), "distinct_structure": len(shapes),
                  "python_errors": errs, "python_warnings": warns, "features": counts}, indent=1))
lens = sorted(len(t.splitlines()) for t in inputs)
print("lines min/median/max", lens[0], lens[len(lens) // 2], lens[-1])
