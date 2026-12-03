"""Differential oracle for the cfn-language-extensions crate.

Runs aws-sam-cli 1.174.1's own `samcli.lib.cfn_language_extensions` over three corpora and
writes one JSON line per case to `<crate>/tests/golden/langext.jsonl`:

* `compat`: every template under upstream's
  `tests/unit/lib/cfn_language_extensions/compatibility/templates/` (inputs only, not the
  `*Expected` / `*Resolved` files), through `api.process_template`, plus the parameterised
  calls `test_kotlin_compatibility.py` makes;
* `integ`: the 14 `AWS::LanguageExtensions` templates of upstream's integration tests
  (`tests/integration/testdata/{buildcmd,package,validate,start_api}`), loaded with
  `samcli.yamlhelper.yaml_parse` and expanded with `sam_integration.expand_language_extensions`
  the way `sam package` calls it (DEFAULT_PSEUDO_PARAM_VALUES as parameter values);
* `fuzz`: `<crate>/tests/fixtures/fuzz/*.json` (see `gen_fuzz.py`).

Each line: `{"id", "corpus", "source", "api", "parameters", "pseudo", "mode",
"placeholder", "expect", "ok", "output" | "error"}`. `output` is
`json.dumps(result, ensure_ascii=False)` (key order kept); `error` is
`"<ExceptionClass>: <str(e)>"`. `expect` is `ok`, `error` or `unknown` (a compat template
upstream's tests do not classify).

Usage (no AWS: dummy credentials are set below before botocore is imported):

    env -i PATH=/usr/bin:/bin HOME=<scratch> LANG=C.UTF-8 \
      PYTHONPATH=<upstream>/aws-sam-cli unshare -rn python3 langext_oracle.py <upstream> <crate>

Do not use `python3 -I` (it ignores PYTHONPATH).
"""

import copy
import json
import os
import sys

for _var in ("AWS_PROFILE", "AWS_DEFAULT_PROFILE", "AWS_SESSION_TOKEN", "AWS_SECURITY_TOKEN"):
    os.environ.pop(_var, None)
os.environ["AWS_CONFIG_FILE"] = os.devnull
os.environ["AWS_SHARED_CREDENTIALS_FILE"] = os.devnull
os.environ["AWS_EC2_METADATA_DISABLED"] = "true"
os.environ["AWS_ACCESS_KEY_ID"] = "testing"
os.environ["AWS_SECRET_ACCESS_KEY"] = "testing"
os.environ["AWS_DEFAULT_REGION"] = "us-east-1"
os.environ["SAM_CLI_TELEMETRY"] = "0"

# The pinned upstream checkouts first on sys.path, or exit (scripts/upstream_pins.py).
sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "..", "..", "..", "scripts"))
import upstream_pins  # noqa: E402

upstream_pins.pin()

import samcli  # noqa: E402

assert samcli.__version__ == "1.174.1", f"samcli {samcli.__version__} from {samcli.__file__}"

from samcli.lib.cfn_language_extensions.api import process_template  # noqa: E402
from samcli.lib.cfn_language_extensions.models import PseudoParameterValues, ResolutionMode  # noqa: E402
from samcli.lib.cfn_language_extensions import sam_integration  # noqa: E402
from samcli.lib.intrinsic_resolver.intrinsics_symbol_table import IntrinsicsSymbolTable  # noqa: E402
from samcli.lib.telemetry.event import EventTracker  # noqa: E402
from samcli.yamlhelper import yaml_parse  # noqa: E402

EventTracker.track_event = staticmethod(lambda *a, **k: None)

COMPAT = "aws-sam-cli/tests/unit/lib/cfn_language_extensions/compatibility"
INTEG = [
    "buildcmd/language-extensions.yaml",
    "buildcmd/language-extensions-dynamic-codeuri/template.yaml",
    "buildcmd/language-extensions-nested-foreach-dynamic-codeuri/template.yaml",
    "buildcmd/language-extensions-zipfile-fnsub/template.yaml",
    "buildcmd/microvm-image-foreach/template.yaml",
    "buildcmd/language-extensions-foreach-zipfile-static/template.yaml",
    "buildcmd/language-extensions-foreach-zipfile-dynamic/template.yaml",
    "package/aws-s3-with-lang-ext.yaml",
    "package/language-extensions-dynamic-codeuri/template.yaml",
    "package/language-extensions-foreach/template.yaml",
    "start_api/language-extensions-api.yaml",
    "start_api/language-extensions-api/template.yaml",
    "validate/language-extensions-depth-limit/template.yaml",
    "validate/language-extensions-invalid-syntax/template.yaml",
]
INTEG_FAIL = {"validate/language-extensions-depth-limit/template.yaml", "validate/language-extensions-invalid-syntax/template.yaml"}


def compat_lists():
    """The classification lists of test_kotlin_compatibility.py, read from its source."""
    import ast

    src = open(os.path.join(UPSTREAM, COMPAT, "test_kotlin_compatibility.py")).read()
    lists = {}
    for node in ast.walk(ast.parse(src)):
        if isinstance(node, (ast.Assign, ast.AnnAssign)):
            target = node.targets[0] if isinstance(node, ast.Assign) else node.target
            if isinstance(target, ast.Name) and isinstance(node.value, ast.List):
                lists[target.id] = [e.value for e in node.value.elts if isinstance(e, ast.Constant)]
    return lists


# The parameterised calls of test_kotlin_compatibility.py: (name, parameters, pseudo, placeholder).
COMPAT_CALLS = [
    ("templateWithFnLengthWithRef", {"queues": ["a", "b", "c"]}, None, False),
    ("toJsonStringReferringToParamWithoutDefaultValue", {"PasswordParameter": "Pa$$word"}, None, False),
    ("resourceAttributesReferringToParam", {"DeletionPolicyParam": "Retain"}, None, False),
    (
        "resourceAttributesReferringToMultipleParams",
        {"ResourceAttributeParameter1": "Retain", "ResourceAttributeParameter2": "Delete"},
        None,
        False,
    ),
    ("resourceAttributesReferringToPartition", None, {"region": "us-east-1", "account_id": "123456789012"}, True),
]


def describe_exc(e):
    return f"{type(e).__name__}: {e}"


def pseudo_of(p):
    return None if p is None else PseudoParameterValues(**p)


def run_process(template, parameters, pseudo, mode):
    return process_template(
        template,
        parameter_values=parameters,
        pseudo_parameters=pseudo_of(pseudo),
        resolution_mode=ResolutionMode.FULL if mode == "full" else ResolutionMode.PARTIAL,
    )


def dyn_to_dict(p):
    return {
        "foreach_key": p.foreach_key,
        "loop_name": p.loop_name,
        "loop_variable": p.loop_variable,
        "collection": p.collection,
        "resource_key": p.resource_key,
        "resource_type": p.resource_type,
        "property_name": p.property_name,
        "property_value": p.property_value,
        "collection_is_parameter_ref": p.collection_is_parameter_ref,
        "collection_parameter_name": p.collection_parameter_name,
        "outer_loops": [list(o) for o in p.outer_loops],
    }


def run_expand(template, parameters):
    r = sam_integration.expand_language_extensions(template, parameters, enabled=True)
    return {
        "had_language_extensions": r.had_language_extensions,
        "expanded_template": r.expanded_template,
        "dynamic_artifact_properties": [dyn_to_dict(p) for p in r.dynamic_artifact_properties],
    }


def run_case(case, template):
    rec = dict(case)
    try:
        template = copy.deepcopy(template)
        if case["api"] == "expand":
            out = run_expand(template, case["parameters"])
        else:
            out = run_process(template, case["parameters"], case["pseudo"], case["mode"])
        rec["ok"] = True
        rec["output"] = json.dumps(out, ensure_ascii=False)
    except Exception as e:  # noqa: BLE001 - the error text is the result
        # (expand_language_extensions re-raises InvalidTemplateException as
        # InvalidSamDocumentException(str(e)); the class name records that.)
        rec["ok"] = False
        rec["error"] = describe_exc(e)
    return rec


def main():
    global UPSTREAM
    UPSTREAM, crate = sys.argv[1], sys.argv[2]
    lists = compat_lists()
    fail = set(lists["ERROR_TEMPLATES_PASSING"]) | set(lists["ERROR_TEMPLATES_WITH_PLACEHOLDER"]) | set(lists["LAMBDA_FORMAT_TEMPLATES"])
    succeed = set(lists["SUCCESS_TEMPLATES_PASSING"]) | {"templateWithIntrinsicInPolicyDocument", "templateWithDecimalNumbers"}
    placeholder = set(lists["ERROR_TEMPLATES_WITH_PLACEHOLDER"])
    records = []

    def base(cid, corpus, source, api="process", parameters=None, pseudo=None, mode="partial", ph=False, expect="unknown"):
        return {
            "id": cid, "corpus": corpus, "source": source, "api": api, "parameters": parameters,
            "pseudo": pseudo, "mode": mode, "placeholder": ph, "expect": expect,
        }

    def load_compat(rel, ph):
        text = open(os.path.join(UPSTREAM, rel)).read()
        if ph:
            text = text.replace("$RESOURCE_ATTRIBUTE", "DeletionPolicy")
        return dict(json.loads(text))

    tdir = os.path.join(UPSTREAM, COMPAT, "templates")
    for sub in ["", "forEach/conditions", "forEach/outputs", "forEach/resources"]:
        d = os.path.join(tdir, sub)
        for f in sorted(os.listdir(d)):
            if not f.endswith(".json"):
                continue
            stem = f[:-5]
            if stem.endswith("Expected") or stem.endswith("Resolved"):
                continue
            rel = os.path.join(COMPAT, "templates", sub, f)
            has_expected = os.path.exists(os.path.join(d, stem + "Expected.json")) or os.path.exists(
                os.path.join(d, stem + "Resolved.json")
            )
            if sub:
                expect = "ok" if has_expected else "unknown"
            elif stem in fail:
                expect = "error"
            elif stem in succeed or has_expected:
                expect = "ok"
            else:
                expect = "unknown"
            ph = stem in placeholder
            case = base(f"compat/{sub + '/' if sub else ''}{stem}", "compat", rel, ph=ph, expect=expect)
            records.append(run_case(case, load_compat(rel, ph)))
    for stem, params, pseudo, ph in COMPAT_CALLS:
        rel = os.path.join(COMPAT, "templates", stem + ".json")
        case = base(f"compat-call/{stem}", "compat", rel, parameters=params, pseudo=pseudo, ph=ph, expect="ok")
        records.append(run_case(case, load_compat(rel, ph)))

    params = dict(IntrinsicsSymbolTable.DEFAULT_PSEUDO_PARAM_VALUES)
    for rel in INTEG:
        src = os.path.join("aws-sam-cli/tests/integration/testdata", rel)
        template = yaml_parse(open(os.path.join(UPSTREAM, src)).read())
        expect = "error" if rel in INTEG_FAIL else "ok"
        case = base(f"integ/{rel}", "integ", src, api="expand", parameters=params, expect=expect)
        records.append(run_case(case, template))

    fdir = os.path.join(crate, "tests/fixtures/fuzz")
    for f in sorted(os.listdir(fdir)):
        spec = json.load(open(os.path.join(fdir, f)))
        case = base(
            f"fuzz/{f[:-5]}", "fuzz", f"tests/fixtures/fuzz/{f}", api=spec.get("api", "process"),
            parameters=spec.get("parameters"), pseudo=spec.get("pseudo"), mode=spec.get("mode", "partial"),
            expect=spec["expect"],
        )
        records.append(run_case(case, spec["template"]))

    out = os.path.join(crate, "tests/golden/langext.jsonl")
    os.makedirs(os.path.dirname(out), exist_ok=True)
    with open(out, "w", encoding="utf-8") as fh:
        for r in records:
            fh.write(json.dumps(r, ensure_ascii=False) + "\n")
    mislabeled = [r["id"] for r in records if r["expect"] != "unknown" and (r["expect"] == "ok") != r["ok"]]
    errs = sum(1 for r in records if not r["ok"])
    print(f"{len(records)} cases, {errs} errors, mislabeled: {len(mislabeled)}")
    for m in mislabeled:
        print("  MISLABELED", m)


if __name__ == "__main__":
    main()
