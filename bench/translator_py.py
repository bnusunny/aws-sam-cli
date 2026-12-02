"""r19 benchmark: aws-sam-translator 1.118.0 over the M1 cases, the Python side of section E.

    PYTHONPATH=<upstream>/serverless-application-model python3 translator_py.py \
        loop <outputs.jsonl> <times.csv> <warmup> <measured> <import.json>
    PYTHONPATH=... python3 translator_py.py one <fixture> <partition>

Run only from bench/translator.py (under `unshare -rn`, clean environment, temp HOME). Dummy
credentials and region are set below before boto3/botocore is imported, so nothing reads the
caller's AWS setup; the managed-policy loader and SAR are the mocks of upstream's
tests/translator/test_translator.py (the same fixtures M1 ports to Rust), so no AWS call is
made. Each case is timed from YAML text to transformed template (`yaml_parse` +
`transform`); upstream's json round trip of the parsed input and the mock patching are outside
the timed part. Refuses any samtranslator but 1.118.0.
"""

import time

_T_START = time.perf_counter_ns()

import os  # noqa: E402
import sys  # noqa: E402

for _var in list(os.environ):
    if _var.startswith("AWS_"):
        os.environ.pop(_var)
os.environ["AWS_CONFIG_FILE"] = os.devnull
os.environ["AWS_SHARED_CREDENTIALS_FILE"] = os.devnull
os.environ["AWS_EC2_METADATA_DISABLED"] = "true"
os.environ["AWS_ACCESS_KEY_ID"] = "testing"
os.environ["AWS_SECRET_ACCESS_KEY"] = "testing"
os.environ["AWS_SESSION_TOKEN"] = "testing"
os.environ["AWS_DEFAULT_REGION"] = "us-east-1"

import json  # noqa: E402
from types import SimpleNamespace  # noqa: E402
from unittest.mock import MagicMock, patch  # noqa: E402

import samtranslator  # noqa: E402

assert samtranslator.__version__ == "1.118.0", f"samtranslator {samtranslator.__version__}"

from samtranslator.model.exceptions import InvalidDocumentException  # noqa: E402
from samtranslator.translator.transform import transform  # noqa: E402
from samtranslator.yaml_helper import yaml_parse  # noqa: E402

_T_IMPORTED = time.perf_counter_ns()

PARTITIONS = [("aws", "ap-southeast-1"), ("aws-cn", "cn-north-1"), ("aws-us-gov", "us-gov-west-1")]
TRANSLATOR_DIR = os.path.join(os.path.dirname(samtranslator.__file__), "..", "tests", "translator")
INPUT = os.path.join(TRANSLATOR_DIR, "input")
PARAMS = {"param1": "value1", "param2": "value2"}


def policy_loader(partition):
    """`_compare_transform`'s mock policy loader."""
    loader = MagicMock()
    loader.load.return_value = {
        "AWSLambdaBasicExecutionRole": f"arn:{partition}:iam::aws:policy/service-role/AWSLambdaBasicExecutionRole",
        "AmazonDynamoDBFullAccess": f"arn:{partition}:iam::aws:policy/AmazonDynamoDBFullAccess",
        "AmazonDynamoDBReadOnlyAccess": f"arn:{partition}:iam::aws:policy/AmazonDynamoDBReadOnlyAccess",
        "AWSLambdaRole": f"arn:{partition}:iam::aws:policy/service-role/AWSLambdaRole",
    }
    if partition == "aws":
        loader.load.return_value["AWSXrayWriteOnlyAccess"] = "arn:aws:iam::aws:policy/AWSXrayWriteOnlyAccess"
    else:
        loader.load.return_value["AWSXRayDaemonWriteAccess"] = (
            f"arn:{partition}:iam::aws:policy/AWSXRayDaemonWriteAccess"
        )
    return loader


def enumerate_cases():
    names = sorted(os.path.splitext(f)[0] for f in os.listdir(INPUT) if f.endswith(".yaml"))
    cases = []
    for name in names:
        with open(os.path.join(INPUT, name + ".yaml"), encoding="utf-8") as f:
            text = f.read()
        if name.startswith("error_"):
            cases.append((name, None, text))
        elif not name.startswith(("translate_", "feature_toggle_")):
            for partition, _ in PARTITIONS:
                cases.append((name, partition, text))
    return cases


def case_id(name, partition):
    return f"{name}[{partition}]" if partition else name


def translate(name, partition, text, helpers):
    """One case as upstream's test runs it; returns (record, timed ns)."""
    # `one` mode (helpers None) takes success fixtures with no AWS::Serverless::Application,
    # so it needs neither the SAR mock nor upstream's test modules (pytest, parameterized).
    sar_patch = [
        patch(
            "samtranslator.plugins.application.serverless_app_plugin.ServerlessAppPlugin._sar_service_call",
            helpers.mock_sar_service_call,
        )
    ] if helpers else []
    if partition is None:
        patches = sar_patch + [
            patch("boto3.session.Session.region_name", "ap-southeast-1"),
            patch("botocore.client.ClientEndpointBridge._check_default_region", helpers.mock_get_region),
        ]
        loader = MagicMock()
    else:
        region = dict(PARTITIONS)[partition]
        patches = sar_patch + [
            patch("samtranslator.translator.arn_generator._get_region_from_session", return_value=region),
            patch("boto3.session.Session.region_name", region),
        ]
        loader = policy_loader(partition)
    for p in patches:
        p.start()
    try:
        t0 = time.perf_counter_ns()
        manifest = yaml_parse(text)
        t1 = time.perf_counter_ns()
        # upstream `_read_input`: "convert dict to JSON string and parse JSON back" (untimed)
        if partition is not None:
            manifest = json.loads(json.dumps(manifest))
        t2 = time.perf_counter_ns()
        try:
            out = transform(manifest, PARAMS, loader)
            rec = {"id": case_id(name, partition), "ok": out}
        except InvalidDocumentException as e:
            msg = helpers.error_message(e) if helpers else str(e)
            rec = {"id": case_id(name, partition), "err": msg}
        except Exception as e:  # noqa: BLE001 - recorded, compared, never hidden
            rec = {"id": case_id(name, partition), "fail": f"{type(e).__name__}: {e}"}
        t3 = time.perf_counter_ns()
    finally:
        for p in reversed(patches):
            p.stop()
    return rec, (t1 - t0) + (t3 - t2)


HELPERS = {
    "tests/translator/test_translator.py": [
        "deep_sort_lists",
        "custom_list_data_comparator",
        "mock_sar_service_call",
        "get_exception_error_message",
        "_exception_sort_key",
    ],
    "tests/plugins/application/test_serverless_app_plugin.py": ["mock_get_region"],
}


def load_helpers():
    """Upstream's own test helpers, their source taken verbatim from the test modules (the
    modules themselves import pytest and parameterized, which this interpreter may lack)."""
    import ast
    import re
    from functools import cmp_to_key, reduce

    from samtranslator.model.exceptions import InvalidResourceException

    ns = {"json": json, "cmp_to_key": cmp_to_key, "reduce": reduce, "InvalidResourceException": InvalidResourceException}
    root = os.path.join(TRANSLATOR_DIR, "..", "..")
    for rel, names in HELPERS.items():
        path = os.path.join(root, rel)
        with open(path, encoding="utf-8") as f:
            tree = ast.parse(f.read(), path)
        defs = [n for n in tree.body if isinstance(n, ast.FunctionDef) and n.name in names]
        assert sorted(d.name for d in defs) == sorted(names), f"{rel}: {[d.name for d in defs]}"
        exec(compile(ast.Module(body=defs, type_ignores=[]), path, "exec"), ns)  # noqa: S102

    def error_message(e):
        msg = ns["get_exception_error_message"](SimpleNamespace(value=e))
        return re.sub(r"u'([A-Za-z0-9]*)'", r"'\1'", msg)

    return SimpleNamespace(
        mock_sar_service_call=ns["mock_sar_service_call"],
        mock_get_region=ns["mock_get_region"],
        error_message=error_message,
        deep_sort_lists=ns["deep_sort_lists"],
    )


def check_expected(rec, name, partition, helpers):
    """True when `rec` passes upstream's own assertion against the golden output."""
    if partition is None:
        path = os.path.join(TRANSLATOR_DIR, "output", name + ".json")
    else:
        sub = "" if partition == "aws" else partition
        path = os.path.join(TRANSLATOR_DIR, "output", sub, name + ".json")
    with open(path, encoding="utf-8") as f:
        expected = json.load(f)
    if partition is None:
        return rec.get("err") == expected.get("errorMessage")
    return "ok" in rec and helpers.deep_sort_lists(rec["ok"]) == helpers.deep_sort_lists(expected)


def run_loop(outputs, times, warmup, measured, import_json):
    t_helpers = time.perf_counter_ns()
    helpers = load_helpers()
    t_helpers_done = time.perf_counter_ns()
    cases = enumerate_cases()
    warmup, measured = int(warmup), int(measured)
    last = []
    with open(times, "w", encoding="utf-8") as csv:
        csv.write("pass,case,ns\n")
        passes = warmup + measured
        for n in range(passes):
            started = time.perf_counter()
            for name, partition, text in cases:
                rec, ns = translate(name, partition, text, helpers)
                if n >= warmup:
                    csv.write(f"{n - warmup},{rec['id']},{ns}\n")
                # as translate_bench.rs: only the final pass keeps its outputs
                if n + 1 == passes:
                    last.append(rec)
            kind = "warm-up" if n < warmup else "measured"
            print(f"pass {n} ({kind}): {len(cases)} cases in {time.perf_counter() - started:.3f} s", file=sys.stderr)
    passing = 0
    with open(outputs, "w", encoding="utf-8") as out:
        for (name, partition, _), rec in zip(cases, last):
            rec["upstream_pass"] = check_expected(rec, name, partition, helpers)
            passing += rec["upstream_pass"]
            out.write(json.dumps(rec, sort_keys=True) + "\n")
    with open(import_json, "w", encoding="utf-8") as f:
        json.dump(
            {
                "samtranslator_import_ms": (_T_IMPORTED - _T_START) / 1e6,
                "test_helpers_import_ms": (t_helpers_done - t_helpers) / 1e6,
                "cases": len(cases),
                "upstream_golden_pass": passing,
            },
            f,
            indent=2,
        )


def run_one(name, partition):
    assert not name.startswith("error_"), "one mode takes success fixtures"
    with open(os.path.join(INPUT, name + ".yaml"), encoding="utf-8") as f:
        text = f.read()
    assert "AWS::Serverless::Application" not in text, "one mode has no SAR mock"
    rec, _ = translate(name, partition, text, None)
    print(json.dumps(rec, sort_keys=True))


def run_compare(rs_path, py_path, result):
    """sam-rs records against Python records, case by case: the same kind (template, error,
    failure); templates byte-identical as `json.dumps(sort_keys=True)` (`strict`) and equal
    after upstream's `deep_sort_lists` with Python `==` (`m1`, M1's comparison); errors as
    equal strings after upstream's `u'x'` -> `'x'` substitution."""
    import re

    helpers = load_helpers()

    def u_sub(msg):
        # upstream's test (and M1) compare after `u'x'` -> `'x'`
        return re.sub(r"u'([A-Za-z0-9]*)'", r"'\1'", msg)

    def load(path):
        with open(path, encoding="utf-8") as f:
            return {r["id"]: r for r in map(json.loads, filter(str.strip, f))}

    rs, py = load(rs_path), load(py_path)
    res = {"cases_sam_rs": len(rs), "cases_python": len(py), "missing": sorted(set(rs) ^ set(py))}
    counts = {"ok_strict": 0, "ok_m1_only": 0, "err_equal": 0, "differ": 0, "python_upstream_fail": 0}
    differ = []
    for cid in sorted(set(rs) & set(py)):
        a, b = rs[cid], py[cid]
        if b.get("upstream_pass") is False:
            counts["python_upstream_fail"] += 1
        if "ok" in a and "ok" in b:
            if json.dumps(a["ok"], sort_keys=True) == json.dumps(b["ok"], sort_keys=True):
                counts["ok_strict"] += 1
            elif helpers.deep_sort_lists(a["ok"]) == helpers.deep_sort_lists(b["ok"]):
                counts["ok_m1_only"] += 1
            else:
                counts["differ"] += 1
                differ.append(cid)
        elif "err" in a and "err" in b and u_sub(a["err"]) == u_sub(b["err"]):
            counts["err_equal"] += 1
        else:
            counts["differ"] += 1
            differ.append(cid)
    res.update(counts)
    res["differ_ids"] = differ[:50]
    res["identical_under_m1"] = counts["ok_strict"] + counts["ok_m1_only"] + counts["err_equal"]
    with open(result, "w", encoding="utf-8") as f:
        json.dump(res, f, indent=2)


if __name__ == "__main__":
    mode, rest = sys.argv[1], sys.argv[2:]
    if mode == "loop":
        run_loop(*rest)
    elif mode == "one":
        run_one(*rest)
    elif mode == "compare":
        run_compare(*rest)
    else:
        sys.exit("usage: translator_py.py loop|one ...")
