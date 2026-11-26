"""Creates the M2 `sam build --language-extensions` cases from upstream's buildcmd testdata
(tests/integration/buildcmd/test_build_cmd_language_extensions.py), one per upstream test.

    python3 -I langext_build_cases_gen.py <SAM_UPSTREAM_DIR> crates/sam-cli/tests/m2/cases/build

Then record expected.json with `oracle.sh langext-upstream` (it rewrites the case dirs, so
record again after running it)."""
import json, os, shutil, sys

up, cases = sys.argv[1], sys.argv[2]
D = os.path.join(up, "aws-sam-cli/tests/integration/testdata/buildcmd")
SRC = "test_build_cmd_language_extensions.py"
NO_NET = ("Python/requirements.txt is emptied: upstream pins numpy and cryptography, which "
          "need network (the oracle runs under unshare -rn); the template write-back is unchanged.")

def case(name, test, template, dirs, args, files, covers, note=None, samconfig=None, divergence=None):
    c = os.path.join(cases, name)
    # Keep a divergence case's reviewed sam-rs pin (sam_rs_expect, from `m2 show-rs`) on a re-run.
    try:
        with open(os.path.join(c, "case.json")) as f:
            pin = json.load(f).get("sam_rs_expect")
    except FileNotFoundError:
        pin = None
    shutil.rmtree(c, ignore_errors=True)
    inp = os.path.join(c, "input")
    os.makedirs(inp)
    shutil.copy(os.path.join(D, template), os.path.join(inp, "template.yaml"))
    for d in dirs:
        shutil.copytree(os.path.join(D, d), os.path.join(inp, os.path.basename(d)),
                        ignore=shutil.ignore_patterns("__pycache__"))
    if samconfig:
        shutil.copy(os.path.join(D, samconfig), os.path.join(inp, "samconfig.toml"))
    if "Python" in dirs:
        open(os.path.join(inp, "Python/requirements.txt"), "w").close()
    spec = {"args": ["build"] + args, "requires": ["python3.12"],
            "files": [".aws-sam/build/template.yaml"] + files, "covers": covers,
            "upstream": f"tests/integration/buildcmd/{SRC}::{test}"}
    if note:
        spec["note"] = note
    if divergence:
        spec["divergence"] = divergence
    if divergence and pin is not None:
        spec["sam_rs_expect"] = pin
    with open(os.path.join(c, "case.json"), "w") as f:
        json.dump(spec, f, indent=2)
        f.write("\n")

NO_FLAG = "upstream crashes with a traceback (AttributeError: ServerlessAppPlugin iterates the unexpanded Fn::ForEach list as a resource); sam-rs builds the regular functions and keeps Fn::ForEach. Upstream's test accepts either outcome."


def art(fn, names):
    return [f".aws-sam/build/{fn}/{n}" for n in names]

LE = ["--language-extensions"]
PY = ["--parameter-overrides", "Runtime=python3.12"]
pre = ["__init__.py", "main.py"]
foreach_files = (art("AlphaFunction", pre) + art("BetaFunction", pre) + art("ConfigFunction", pre)
                 + art("ArrayLengthFunction", pre + ["requirements.txt"]))
case("langext-upstream-foreach", "test_build_with_foreach_template", "language-extensions.yaml",
     ["PreBuiltPython", "Python"], PY + LE, foreach_files, ["mode:language-extensions"], NO_NET)
case("langext-upstream-without-flag", "test_build_without_flag_does_not_expand_foreach",
     "language-extensions.yaml", ["PreBuiltPython", "Python"], PY,
     [".aws-sam/build/AlphaFunction/main.py"], [], NO_NET,
     divergence=NO_FLAG)
case("langext-upstream-dynamic-codeuri", "test_build_dynamic_codeuri_generates_mappings",
     "language-extensions-dynamic-codeuri/template.yaml",
     ["language-extensions-dynamic-codeuri/Alpha", "language-extensions-dynamic-codeuri/Beta"],
     PY + LE, art("AlphaFunction", pre) + art("BetaFunction", pre), ["mode:language-extensions"],
     samconfig="language-extensions-dynamic-codeuri/samconfig.toml")
case("langext-upstream-nested-foreach", "test_build_nested_foreach_dynamic_codeuri_generates_mappings",
     "language-extensions-nested-foreach-dynamic-codeuri/template.yaml",
     ["language-extensions-nested-foreach-dynamic-codeuri/services"], PY + LE,
     [f for e in ["dev", "prod"] for s in ["Users", "Orders"] for f in art(f"{e}{s}Function", ["main.py"])],
     ["mode:language-extensions"],
     samconfig="language-extensions-nested-foreach-dynamic-codeuri/samconfig.toml")
case("langext-upstream-zipfile-fnsub", "test_build_zipfile_fnsub_preserves_intrinsic",
     "language-extensions-zipfile-fnsub/template.yaml", [], [], [], [])
case("langext-upstream-zipfile-fnsub-flag", "test_build_zipfile_fnsub_preserves_intrinsic (with the flag)",
     "language-extensions-zipfile-fnsub/template.yaml", [], LE, [], ["mode:language-extensions"])
case("langext-upstream-foreach-zipfile-static", "test_build_foreach_static_zipfile_fnsub_preserves_intrinsic",
     "language-extensions-foreach-zipfile-static/template.yaml", [], LE, [], ["mode:language-extensions"])
case("langext-upstream-foreach-zipfile-dynamic", "test_build_foreach_dynamic_inline_zipfile_preserved",
     "language-extensions-foreach-zipfile-dynamic/template.yaml", [], LE, [], ["mode:language-extensions"])
