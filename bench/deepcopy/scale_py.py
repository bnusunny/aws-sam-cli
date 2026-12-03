"""r21: aws-sam-translator 1.118.0 on one scaled template (the Python side of bench/deepcopy).

    python3 scale_py.py time <template.yaml> <name> <runs> <record.jsonl> <times.csv>
    python3 scale_py.py profile <template.yaml> <name> <out.pstats> <summary.json>

Run only from bench/deepcopy/scale.py (under `unshare -rn`, cleared environment, temp HOME).
Everything AWS-related comes from bench/translator_py.py, imported first: it replaces every
AWS_* variable with dummy values in-process before botocore is imported, asserts
samtranslator 1.118.0, and its `translate` is the M1 way to run one case (aws partition,
mocked managed-policy loader; the templates here have no AWS::Serverless::Application).
"""

import os
import sys

sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), ".."))

import translator_py  # noqa: E402  (sets dummy AWS env, asserts samtranslator 1.118.0)

import json  # noqa: E402

# A series stops once one translate takes longer than this (the brief's cap).
CAP_NS = 120 * 10**9


def run_time(path, name, runs, record, times):
    with open(path, encoding="utf-8") as f:
        text = f.read()
    runs = int(runs)
    samples = []
    rec = None
    while len(samples) < runs:
        rec, ns = translator_py.translate(name, "aws", text, None)
        samples.append(ns)
        if ns > CAP_NS:
            break
        # fewer runs for very slow points
        if len(samples) == 1 and ns > 60 * 10**9:
            runs = 1
        elif len(samples) == 1 and ns > 20 * 10**9:
            runs = min(runs, 3)
    with open(record, "w", encoding="utf-8") as f:
        f.write(json.dumps(rec, sort_keys=True) + "\n")
    with open(times, "w", encoding="utf-8") as f:
        f.write("run,ns\n")
        for i, ns in enumerate(samples):
            f.write(f"{i},{ns}\n")


def run_profile(path, name, out, summary):
    import cProfile
    import pstats

    with open(path, encoding="utf-8") as f:
        text = f.read()
    translator_py.translate(name, "aws", text, None)  # warm caches/imports
    prof = cProfile.Profile()
    prof.enable()
    translator_py.translate(name, "aws", text, None)
    prof.disable()
    prof.dump_stats(out)
    st = pstats.Stats(out)
    total = st.total_tt
    raw = st.stats  # (file, line, func) -> (cc, nc, tt, ct, callers)

    def is_copy_machinery(key):
        f, _, fn = key
        return f.endswith("/copy.py") or fn == "__deepcopy__"

    deep = [k for k in raw if k[0].endswith("/copy.py") and k[2] == "deepcopy"]
    assert len(deep) == 1, deep
    deep = deep[0]
    cc, nc, tt, ct, callers = raw[deep]
    entry = []
    for ck, (c_cc, c_nc, c_tt, c_ct) in callers.items():
        if is_copy_machinery(ck):
            continue
        entry.append(
            {
                "caller": f"{os.path.relpath(ck[0], os.path.dirname(os.path.dirname(translator_py.samtranslator.__file__)))}:{ck[1]}({ck[2]})",
                "calls": c_nc,
                "cumulative_s": c_ct,
            }
        )
    entry.sort(key=lambda e: -e["cumulative_s"])
    # time inside the copy machinery (copy.py + every __deepcopy__), self time only
    machinery_tt = sum(v[2] for k, v in raw.items() if is_copy_machinery(k))
    top = sorted(raw.items(), key=lambda kv: -kv[1][2])[:15]
    res = {
        "total_s": total,
        "deepcopy_cumulative_s": ct,
        "deepcopy_share": ct / total,
        "copy_machinery_self_s": machinery_tt,
        "copy_machinery_share": machinery_tt / total,
        "deepcopy_calls_total": nc,
        "deepcopy_calls_primitive": cc,
        "entry_callers": entry,
        "top_self_time": [
            {"fn": f"{os.path.basename(k[0])}:{k[1]}({k[2]})", "self_s": v[2], "calls": v[1]} for k, v in top
        ],
    }
    with open(summary, "w", encoding="utf-8") as f:
        json.dump(res, f, indent=2)


if __name__ == "__main__":
    mode, rest = sys.argv[1], sys.argv[2:]
    if mode == "time":
        run_time(*rest)
    elif mode == "profile":
        run_profile(*rest)
    else:
        sys.exit("usage: scale_py.py time|profile ...")
