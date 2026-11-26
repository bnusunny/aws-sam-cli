"""Reviewer (r10/w1) adversarial cases for the PyYAML and tomlkit error ports.

Usage (no network, no AWS; run isolated):
  env -i unshare -rn python3 -I review_adversarial_gen.py <pyyaml_out.json> <tomlkit_out.json>

Records PyYAML 6.0.3 `str(exc)` of `yaml.compose(text, Loader=SafeLoader)` and tomlkit
0.15.1 `str(ParseError)` (or null) for hand-picked hostile inputs: deep nesting, tabs, bad
unicode, duplicate keys, unterminated strings, odd line breaks. A Python exception that is
not the library's own error (RecursionError and the like) is recorded as "<crash:Name>".
"""
import json
import sys

import tomlkit
import yaml
from tomlkit.exceptions import ParseError, TOMLKitError

assert yaml.__version__ == "6.0.3", yaml.__version__
assert tomlkit.__version__ == "0.15.1", tomlkit.__version__


def deep_yaml():
    out = []
    for n in (10, 50, 99, 100, 101, 150, 200, 250, 300, 330, 400, 491, 495, 1000):
        out.append("[" * n + "]" * n + "\n")
        out.append("{a: " * n + "1" + "}" * n + "\n")
        if n <= 491 and n not in (330, 300, 250):  # block nesting is O(n^2) bytes
            out.append("".join("  " * i + "- \n" for i in range(n)) + "  " * n + "x\n")
            out.append("".join("  " * i + "k:\n" for i in range(n)) + "  " * n + "v\n")
        out.append("[" * n + "\n")  # unterminated
        out.append("a: " + "[" * n + "1" + "]" * (n - 1) + "\n")  # one short
    out.append("".join("  " * i + "k:\n" for i in range(600)) + "  " * 600 + "v\n")  # past PyYAML's limit
    out.append("- " * 200 + "x\n")
    out.append("&a [" * 50 + "]" * 50 + "\n")
    return out


YAML = deep_yaml() + [
    # tabs
    "a:\tb\n", "a: b\t\n", "\ta: b\n", "a:\n\t- 1\n", "a:\n  -\t1\n", "- \t- x\n", "[\t1,\t2]\n",
    "{\t\"a\":\t1\t}\n", "{\n\t\"a\": 1\n}\n", "a: |\n\tx\n", "a: |\n  x\n\ty\n", "a: >\n \tx\n",
    "a: 'x\ty'\n", "a: \"x\\\ty\"\n", "? \ta\n: b\n", "a: !Ref\tb\n", "a: b #\tc\n", "\t# c\na: b\n",
    "a:\n  b: 1\n\t c: 2\n", "a: [1,\n\t2]\n",
    # bad unicode / control characters
    "a: \x00\n", "a: b\x01\n", "a: \x7f\n", "a: \x80\n", "a: \x9f\n", "a: \ufffe\n", "a: \uffff\n", "a: \U0001f600\n", "\U0001f600: x\n", "a: \"\\ud800\"\n",
    "a: \"\\udc00\\ud800\"\n", "a: \"\\U0010ffff\"\n", "a: \"\\U00110000\"\n", "a: \"\\xZZ\"\n",
    "a: \"\\u12G4\"\n", "a: \"\\\n", "\ufeffa: b\n", "a: \ufeffb\n", "a: b\n\ufeff---\nc\n",
    "a: \u2028b\n", "a:\u2029 b\n", "a\x85: b\n", "a: b\r\nc: d\r\n", "a: b\rc: d\r", "a: 'x\r\ny'\n",
    "\x1b[31m: x\n", "a: \u200b\n", "a: \x0b\n", "a: \x0c\n",
    # duplicate keys / anchors
    "a: 1\na: 2\n", "{a: 1, a: 2}\n", "a: &x 1\nb: &x 2\nc: *x\n", "a: *x\n", "a: &x\nb: *x\n",
    "? [a]\n: 1\n? [a]\n: 2\n", "<<: {a: 1}\n<<: {b: 2}\n", "a: !!map {b: 1, b: 2}\n",
    # unterminated strings / flow
    "a: 'x\n", "a: \"x\n", "a: 'x\n\nb: c\n", "a: \"x\\\n", "a: [1, 'x\n", "a: {b: \"c}\n",
    "'", "\"", "a: '", "a: \"\\", "a: ''''\n", "a: '''\n", "a: \"\"\"\n", "[", "{", "{a: [}\n",
    "[a, {b: c]\n", "a: [b, c\nd: e\n", "a: |", "a: >", "a: |-\n", "key: \"multi\n  line\n",
    "key: 'multi\n line\n---\n",
    # misc structure
    "---\n...\n---\n", "--- !Ref a\n", "--- |\n x\n--- >\n y\n", "a: b\n--- \nc\n", "!!binary x\n",
    "!<tag:yaml.org,2002:str> x\n", "a: !<!> x\n", "%TAG !! tag:x:\n--- !!y z\n", "%YAML 1.2\n--- a\n",
    "%YAML 1.1\n", "%YAML\n--- a\n", "%YAML 1\n--- a\n", "%YAML a.b\n--- a\n", "%TAG !x tag:\n--- a\n",
    "a: -\n", "-\n-\n", "- a\n -b\n", "? \n", ":\n", ": a\n", "a: :\n", "a:: b\n", "?\n?\n",
    "a: b: c: d\n", "a: [b]: c\n", "a: {b}: c\n", "a: \"b\": c\n", "- a: b\n  c\n", "x" * 1100 + ": y\n",
    "a: " + "\"" + "x" * 2000 + "\n", "a:\n" + " " * 200 + "b\n" + " " * 199 + "c\n",
    "", "\n", " ", "#", "# only comment\n", "...\n", "---", "--- # c\n", "a: b # c\n#\n",
]

TOML = [
    # deep nesting
    *["a = " + "[" * n + "]" * n + "\n" for n in (10, 99, 100, 101, 200, 1000, 5000)],
    *["a = " + "{b = " * n + "1" + "}" * n + "\n" for n in (10, 99, 100, 101, 200, 1000)],
    "a = " + "[" * 300 + "\n", "a = " + "{b = " * 300 + "\n",
    # tabs
    "a\t=\t1\n", "\ta = 1\n", "[\ta\t]\n", "[a]\n\tb = 1\n", "a = \"x\ty\"\n", "a = 'x\ty'\n",
    "a = [\t1\t,\t2\t]\n", "a = {\tb = 1\t}\n", "a = 1\t# c\n", "a = \"\"\"\tx\t\"\"\"\n",
    # bad unicode / control characters
    "a = \"\x00\"\n", "a = \"\x01\"\n", "a = \"\x7f\"\n", "a = '\x1f'\n", "a = \"\\ud800\"\n",
    "a = \"\\U00110000\"\n", "a = \"\\UFFFFFFFF\"\n", "a = \"\\u00e9\"\n", "é = 1\n", "\"é\" = 1\n",
    "\ufeffa = 1\n", "a = 1\ufeff\n", "a = \"\\x41\"\n", "a = \"\\e\"\n",
    "a = 1 # \x00\n", "a = 1 # \x7f\n", "# \x08\na = 1\n", "a = \"\u2028\"\n", "a\u00a0= 1\n",
    "a = 1\r\nb = 2\r\n", "a = 1\rb = 2\r", "a = '''x\r\ny'''\n",
    # duplicate keys / tables (container semantics)
    "a = 1\na = 2\n", "[a]\n[a]\n", "[a]\nb = 1\n[a]\nc = 2\n", "a = {b = 1, b = 2}\n",
    "a.b = 1\na.b = 2\n", "a = 1\n[a]\n", "[[a]]\n[a]\n", "[a]\n[[a]]\n", "a.b = 1\n[a]\nc = 2\n",
    "[default.deploy.parameters]\nx = 1\n[default.deploy.parameters]\ny = 2\n",
    "version = 0.1\nversion = 0.2\n", "a = {b = 1}\na.c = 2\n", "a = [1]\n[[a]]\n",
    # unterminated strings
    "a = \"x\n", "a = 'x\n", "a = \"\"\"x\n", "a = '''x\n", "a = \"x", "a = 'x", "a = \"\"\"",
    "a = \"\\", "a = \"x\\\"\n", "\"a = 1\n", "'a = 1\n", "[\"a]\n", "a = \"\"\"x\"\"\"\"\"\"\"\n",
    "a = '''x''''''\n", "a = \"\"\"\\\n  \"\"\"\n",
    # misc
    "", "\n", "#", "a", "a =", "= ", "[", "[[", "]]\n", "a = [1,\n# c\n2,]\n", "a = [,]\n",
    "a = 1979-05-27T07:32:00.\n", "a = 1979-05-27T07:32:00+25:00\n", "a = 00:00:60\n",
    "a = 1979-13-01\n", "a = 9999999999999999999999\n", "a = 1e400\n", "a = -0\n", "a = +nan\n",
    "a = 0_1\n", "a = 1_\n", "a = _1\n", "a = 1e_1\n", "a = 0x_1\n", "a = true1\n",
    "a=1\nb=2 c=3\n", "a.\"b\".'c' = 1\n", "a . b = 1\n", "a = { }\n", "a = {b = 1,}\n",
    "a = {\nb = 1}\n", "[a.b]\n[a]\n", "[ a . b ]\n", "x" * 5000 + " = 1\n",
]


def yaml_result(text):
    try:
        yaml.compose(text, Loader=yaml.SafeLoader)
        return None
    except yaml.YAMLError as e:
        return str(e)
    except Exception as e:  # noqa: BLE001 - an upstream crash, recorded as such
        return f"<crash:{type(e).__name__}>"


def toml_result(text):
    # sam reads samconfig.toml with Path.read_text(): universal newlines.
    text = text.replace("\r\n", "\n").replace("\r", "\n")
    try:
        tomlkit.loads(text)
        return None
    except ParseError as e:
        return str(e)
    except TOMLKitError as e:
        return f"<semantic:{e}>"
    except Exception as e:  # noqa: BLE001
        return f"<crash:{type(e).__name__}>"


def main():
    sys.setrecursionlimit(1000)  # CPython's default, as sam runs
    y = [{"yaml": s, "pyyaml": yaml_result(s)} for s in YAML]
    t = [{"toml": s, "tomlkit": toml_result(s)} for s in TOML]
    for out, rows in ((sys.argv[1], y), (sys.argv[2], t)):
        with open(out, "w") as fh:
            json.dump(rows, fh, indent=0, ensure_ascii=True)
            fh.write("\n")
    print(f"pyyaml {len(y)} rows, tomlkit {len(t)} rows")


main()
