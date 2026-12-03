#!/usr/bin/env python3
"""r21 deep-copy scaling bench: sam-rs's translator against aws-sam-translator 1.118.0 on
templates that grow with N (the hot paths of the "Deepcopy Performance Optimization in SAM
Translator" doc: one implicit API shared by N functions, and its siblings).

    bench/deepcopy/run.sh time    <label> [--families F,...] [--ns 10,50,...] [--runs 5]
    bench/deepcopy/run.sh profile <label> <family> <N>
    bench/deepcopy/run.sh count   <label> [--families ...] [--ns ...]
    bench/deepcopy/run.sh rss     <label> --base-bench <translate_bench> [--families ...]
                                  [--ns ...] [--runs 5] [--jobs 8] [--m1]

Never call this file directly: run.sh enters a fresh network namespace (`unshare -rn`).
Isolation is bench/run.py's (imported): only `lo`, a cleared environment per child, HOME /
__SAM_CLI_APP_DIR / TMPDIR in a temp dir under target/r19-bench-tmp, dummy AWS settings set in
code (rust_env here; translator_py.py in-process for Python), and the real ~/.aws-sam stat'ed
before and after.

`time`: Python is bench/deepcopy/scale_py.py (median of --runs translates in one process,
fewer when one takes > 20 s; a series stops once one takes > 120 s). Rust is
`translate_bench loop` (1 warm-up + --runs measured passes, aws partition rows). Each point's
two aws-partition outputs are compared with translator_py.py's `compare` (M1's comparison).
`profile`: cProfile of one Python translate. `count`: runs `translate_bench one` and keeps
the `R21COUNT` lines a temporary, uncommitted counter build prints on stderr.
`rss`: peak RSS (`ru_maxrss` from wait4, what GNU `time -v` reports) of one process per
template and side, median of --runs processes: `translate_bench one` for the --base-bench
build (A) and this tree's (B), `scale_py.py time` with one translate for Python (C). Runs are
independent processes, --jobs at a time (parallelism does not change a process's own peak).
--m1 adds one whole-suite process per side: `translate_bench loop` / `translator_py.py loop`
over the 2,064 M1 cases, 1 pass.
Results go to analysis/r21-deepcopy-data/<label>/.
"""

import argparse
import json
import math
import os
import statistics
import subprocess
import sys
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent))

import run as r19  # noqa: E402  (bench/run.py: isolation helpers)

DATA = r19.MEMBER / "analysis" / "r21-deepcopy-data"
NS_DEFAULT = [10, 50, 100, 250, 500, 1000]
FAMILIES = ["implicit_api", "explicit_api_auth", "http_api", "globals"]

FN = """  Fn{i}:
    Type: AWS::Serverless::Function
    Properties:
      CodeUri: s3://bucket/key{i}.zip
"""
FN_PROPS = """      Handler: index.handler
      Runtime: python3.12
"""


def template(family, n):
    """The YAML text of one scaled template."""
    out = ["Transform: AWS::Serverless-2016-10-31\n"]
    if family == "globals":
        out.append(
            "Globals:\n  Function:\n    Runtime: python3.12\n    Handler: index.handler\n"
            "    Timeout: 30\n    MemorySize: 256\n    Tracing: Active\n"
            "    Environment:\n      Variables:\n        STAGE: prod\n        TABLE: t\n"
            "    Tags:\n      team: sam\n      cost: x\n"
        )
    out.append("Resources:\n")
    if family == "explicit_api_auth":
        out.append(
            "  MyApi:\n    Type: AWS::Serverless::Api\n    Properties:\n      StageName: prod\n"
            "      Auth:\n        DefaultAuthorizer: MyCognitoAuth\n        Authorizers:\n"
            "          MyCognitoAuth:\n"
            "            UserPoolArn: arn:aws:cognito-idp:us-east-1:123456789012:userpool/us-east-1_abc\n"
        )
    for i in range(n):
        out.append(FN.format(i=i))
        if family != "globals":
            out.append(FN_PROPS)
        if family == "implicit_api":
            out.append(
                f"      Events:\n        Api:\n          Type: Api\n          Properties:\n"
                f"            Path: /p{i}\n            Method: get\n"
            )
        elif family == "explicit_api_auth":
            out.append(
                f"      Events:\n        Api:\n          Type: Api\n          Properties:\n"
                f"            RestApiId: !Ref MyApi\n            Path: /p{i}\n            Method: get\n"
            )
        elif family == "http_api":
            out.append(
                f"      Events:\n        Api:\n          Type: HttpApi\n          Properties:\n"
                f"            Path: /p{i}\n            Method: GET\n"
            )
    return "".join(out)


def run(argv, env, cwd, log):
    t = time.perf_counter()
    p = subprocess.run(argv, env=env, cwd=cwd, capture_output=True, text=True)
    with open(log, "a", encoding="utf-8") as f:
        f.write(f"$ {' '.join(map(str, argv))}\n[exit {p.returncode}, {time.perf_counter() - t:.1f} s]\n")
        f.write(p.stdout[-4000:] + p.stderr[-4000:] + "\n")
    if p.returncode != 0:
        sys.exit(f"scale.py: {argv[:3]} exited {p.returncode}; see {log}")
    return p


def slope(points):
    """Least-squares slope of log(t) against log(N)."""
    if len(points) < 2:
        return None
    xs = [math.log(n) for n, _ in points]
    ys = [math.log(t) for _, t in points]
    mx, my = statistics.fmean(xs), statistics.fmean(ys)
    den = sum((x - mx) ** 2 for x in xs)
    return sum((x - mx) * (y - my) for x, y in zip(xs, ys)) / den


def slopes(series):
    pts = sorted(series.items())
    return {
        "all": slope(pts),
        "n_ge_100": slope([p for p in pts if p[0] >= 100]),
        "last_two": slope(pts[-2:]),
    }


def section_time(args, out, env_py, env_rs, work, log):
    fams = args.families.split(",")
    ns = [int(x) for x in args.ns.split(",")]
    results = {"python": {}, "sam_rs": {}}
    rs_recs, py_recs = [], []
    with open(out / "samples.csv", "w", encoding="utf-8") as samples:
        samples.write("family,n,side,run,ns\n")
        for fam in fams:
            py_stopped = False
            for n in ns:
                name = f"{fam}_{n}"
                d = work / name / "input"
                d.mkdir(parents=True, exist_ok=True)
                yaml = d / f"{name}.yaml"
                yaml.write_text(template(fam, n), encoding="utf-8")
                # Rust
                rs_out, rs_times = work / name / "rs.jsonl", work / name / "rs.csv"
                run([str(r19.TRANSLATE_BENCH), "loop", str(work / name), str(rs_out), str(rs_times), "1", str(args.runs)], env_rs, work, log)
                ts = []
                for line in rs_times.read_text().splitlines()[1:]:
                    p, cid, t = line.rsplit(",", 2)
                    if cid == f"{name}[aws]":
                        ts.append(int(t))
                        samples.write(f"{fam},{n},sam_rs,{p},{t}\n")
                results["sam_rs"].setdefault(fam, {})[n] = statistics.median(ts) / 1e9
                for line in rs_out.read_text().splitlines():
                    if json.loads(line)["id"] == f"{name}[aws]":
                        rs_recs.append(line)
                print(f"{fam} N={n}: sam-rs {results['sam_rs'][fam][n]:.4f} s", flush=True)
                # Python
                if py_stopped:
                    continue
                py_out, py_times = work / name / "py.jsonl", work / name / "py.csv"
                if args.python_from:
                    # reuse an earlier run's Python records and times (Python did not change)
                    src = Path(args.python_from) / name
                    if not (src / "py.jsonl").exists():
                        py_stopped = True
                        continue
                    py_out.write_text((src / "py.jsonl").read_text())
                    py_times.write_text((src / "py.csv").read_text())
                else:
                    run([r19.PY, str(HERE / "scale_py.py"), "time", str(yaml), name, str(args.runs), str(py_out), str(py_times)], env_py, work, log)
                ts = [int(x.split(",")[1]) for x in py_times.read_text().splitlines()[1:]]
                for i, t in enumerate(ts):
                    samples.write(f"{fam},{n},python,{i},{t}\n")
                results["python"].setdefault(fam, {})[n] = statistics.median(ts) / 1e9
                py_recs.append(py_out.read_text().strip())
                if max(ts) > 120 * 10**9:
                    py_stopped = True
                samples.flush()
                print(f"{fam} N={n}: python {results['python'][fam][n]:.4f} s", flush=True)
    (work / "rs-all.jsonl").write_text("\n".join(rs_recs) + "\n")
    (work / "py-all.jsonl").write_text("\n".join(py_recs) + "\n")
    run([r19.PY, str(r19.HERE / "translator_py.py"), "compare", str(work / "rs-all.jsonl"), str(work / "py-all.jsonl"), str(out / "compare.json")], env_py, work, log)
    cmp = json.loads((out / "compare.json").read_text())
    summary = {
        "median_s": results,
        "slopes": {side: {fam: slopes(s) for fam, s in r.items()} for side, r in results.items()},
        "compare": {k: cmp[k] for k in ("cases_python", "cases_sam_rs", "ok_strict", "ok_m1_only", "differ", "identical_under_m1", "differ_ids", "missing")},
    }
    summary["python_from"] = args.python_from
    summary["work"] = str(work)
    (out / "time.json").write_text(json.dumps(summary, indent=2))
    print(json.dumps(summary, indent=2))


def section_profile(args, out, env_py, work, log):
    name = f"{args.family}_{args.n}"
    yaml = work / f"{name}.yaml"
    yaml.write_text(template(args.family, int(args.n)), encoding="utf-8")
    run([r19.PY, str(HERE / "scale_py.py"), "profile", str(yaml), name, str(out / f"profile-{name}.pstats"), str(out / f"profile-{name}.json")], env_py, work, log)
    print((out / f"profile-{name}.json").read_text())


def section_count(args, out, env_rs, work, log):
    res = {}
    for fam in args.families.split(","):
        for n in [int(x) for x in args.ns.split(",")]:
            name = f"{fam}_{n}"
            d = work / name / "input"
            d.mkdir(parents=True, exist_ok=True)
            (d / f"{name}.yaml").write_text(template(fam, n), encoding="utf-8")
            p = run([str(r19.TRANSLATE_BENCH), "one", str(work / name), name, "aws"], env_rs, work, log)
            counts = {}
            for line in p.stderr.splitlines():
                if line.startswith("R21COUNT "):
                    for kv in line.split()[1:]:
                        k, v = kv.split("=")
                        counts[k] = counts.get(k, 0) + int(v)
            assert counts, f"no R21COUNT lines for {name}: is this the counter build?"
            res.setdefault(fam, {})[n] = counts
            print(f"{fam} N={n}: {counts}", flush=True)
    growth = {}
    for fam, by_n in res.items():
        keys = set().union(*by_n.values())
        growth[fam] = {k: slopes({n: max(c.get(k, 0), 1) for n, c in by_n.items()}) for k in sorted(keys)}
    (out / "count.json").write_text(json.dumps({"counts": res, "slopes": growth}, indent=2))
    print(json.dumps(growth, indent=2))


def section_m1bytes(args, out, env_rs, work, log):
    """Both translate_bench builds over every M1 case; outputs compared byte for byte (key
    order included, which M1's own comparison ignores)."""
    import hashlib

    res = {}
    for side, exe in (("base", args.base_bench), ("this", str(r19.TRANSLATE_BENCH))):
        o = work / f"m1-{side}.jsonl"
        run([exe, "loop", str(r19.TRANSLATOR_DIR), str(o), str(work / f"m1-{side}.csv"), "0", "1"], env_rs, work, log)
        res[side] = {"bench": exe, "sha256": hashlib.sha256(o.read_bytes()).hexdigest(), "records": len(o.read_text().splitlines())}
    a = (work / "m1-base.jsonl").read_text().splitlines()
    b = (work / "m1-this.jsonl").read_text().splitlines()
    res["differing_records"] = [json.loads(x)["id"] for x, y in zip(a, b) if x != y][:50]
    res["identical"] = a == b
    (out / "m1bytes.json").write_text(json.dumps(res, indent=2))
    print(json.dumps(res, indent=2))


def section_rss(args, out, env_py, env_rs, work, log):
    from concurrent.futures import ThreadPoolExecutor

    if not args.base_bench:
        sys.exit("scale.py rss: --base-bench <translate_bench> is required (side A)")
    benches = {"A": args.base_bench, "B": str(r19.TRANSLATE_BENCH)}
    jobs = []  # (key, argv, env, tag dir, tag)
    for fam in args.families.split(","):
        for n in [int(x) for x in args.ns.split(",")]:
            name = f"{fam}_{n}"
            d = work / name / "input"
            d.mkdir(parents=True, exist_ok=True)
            yaml = d / f"{name}.yaml"
            yaml.write_text(template(fam, n), encoding="utf-8")
            for i in range(args.runs):
                for side, exe in benches.items():
                    jobs.append(((fam, n, side), [exe, "one", str(work / name), name, "aws"], env_rs, work / name, f"{side}-{i}"))
                py = [r19.PY, str(HERE / "scale_py.py"), "time", str(yaml), name, "1", str(work / name / f"C-{i}.jsonl"), str(work / name / f"C-{i}.csv")]
                jobs.append(((fam, n, "C"), py, env_py, work / name, f"C-{i}"))
    if args.m1:
        m1 = work / "m1"
        m1.mkdir(exist_ok=True)
        for side, exe in benches.items():
            jobs.append((("m1", 2064, side), [exe, "loop", str(r19.TRANSLATOR_DIR), str(m1 / f"{side}.jsonl"), str(m1 / f"{side}.csv"), "0", "1"], env_rs, m1, side))
        py = [r19.PY, str(r19.HERE / "translator_py.py"), "loop", str(m1 / "C.jsonl"), str(m1 / "C.csv"), "0", "1", str(m1 / "C-import.json")]
        jobs.append((("m1", 2064, "C"), py, env_py, m1, "C"))

    def one(job):
        key, argv, env, d, tag = job
        s = r19.run_once(argv, env, work, d, tag)
        if s["rc"] != 0:
            raise SystemExit(f"scale.py rss: {key} {tag} exited {s['rc']}: {s['err'].read_text()[-2000:]}")
        return key, tag, s

    samples = {}
    with ThreadPoolExecutor(max_workers=args.jobs) as pool, open(out / "rss-samples.csv", "w", encoding="utf-8") as csv:
        csv.write("family,n,side,tag,maxrss_kb,wall_ms\n")
        for key, tag, s in pool.map(one, jobs):
            samples.setdefault(key, []).append(s)
            csv.write(f"{key[0]},{key[1]},{key[2]},{tag},{s['maxrss_kb']},{s['wall_ms']:.1f}\n")
            csv.flush()
    res = {}
    for (fam, n, side), ss in sorted(samples.items(), key=lambda kv: (kv[0][0], kv[0][1], kv[0][2])):
        kb = [s["maxrss_kb"] for s in ss]
        res.setdefault(fam, {}).setdefault(str(n), {})[side] = {"median_kb": statistics.median(kb), "min_kb": min(kb), "max_kb": max(kb), "runs": len(kb)}
    # A and B must translate to the same output; per-template records are on stdout.
    same = {}
    for fam in args.families.split(","):
        for n in args.ns.split(","):
            d = work / f"{fam}_{n}"
            outs = {(d / f"{side}-{i}.out").read_bytes() for side in benches for i in range(args.runs)}
            same[f"{fam}_{n}"] = len(outs) == 1
    if args.m1:
        same["m1"] = (work / "m1" / "A.jsonl").read_bytes() == (work / "m1" / "B.jsonl").read_bytes()
    for fam, by_n in res.items():
        for n, sides in by_n.items():
            a, b = sides["A"]["median_kb"], sides["B"]["median_kb"]
            c = sides["C"]["median_kb"]
            sides["B_over_A"] = b / a
            sides["B_below_C"] = b < c
            print(f"{fam} N={n}: A {a / 1024:.1f} MiB, B {b / 1024:.1f} MiB ({(b / a - 1) * 100:+.1f}%), C {c / 1024:.1f} MiB", flush=True)
    summary = {"base_bench": args.base_bench, "this_bench": str(r19.TRANSLATE_BENCH), "runs": args.runs, "rss": res, "a_b_outputs_identical": same, "work": str(work)}
    (out / "rss.json").write_text(json.dumps(summary, indent=2))
    print(json.dumps(same, indent=2))


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("section", choices=["time", "profile", "count", "m1bytes", "rss"])
    ap.add_argument("--jobs", type=int, default=8, help="rss: processes at a time")
    ap.add_argument("--m1", action="store_true", help="rss: add one whole-suite M1 process per side")
    ap.add_argument("--base-bench", help="m1bytes: the translate_bench to compare against")
    ap.add_argument("label")
    ap.add_argument("family", nargs="?")
    ap.add_argument("n", nargs="?")
    ap.add_argument("--families", default=",".join(FAMILIES))
    ap.add_argument("--ns", default=",".join(map(str, NS_DEFAULT)))
    ap.add_argument("--runs", type=int, default=5)
    ap.add_argument("--python-from", help="work dir of an earlier `time` run whose Python results to reuse")
    args = ap.parse_args()
    r19.require_netns()
    before = r19.real_aws_sam_state()
    home, tmp, work = r19.fresh_dirs(f"r21-{args.section}-{args.label}")
    out = DATA / args.label
    out.mkdir(parents=True, exist_ok=True)
    log = out / f"{args.section}.log"
    env_py = r19.py_env(home, tmp, r19.TRANSLATOR_PY_PATH)
    env_rs = r19.rust_env(home, tmp)
    if args.section == "time":
        section_time(args, out, env_py, env_rs, work, log)
    elif args.section == "profile":
        section_profile(args, out, env_py, work, log)
    elif args.section == "m1bytes":
        section_m1bytes(args, out, env_rs, work, log)
    elif args.section == "rss":
        section_rss(args, out, env_py, env_rs, work, log)
    else:
        section_count(args, out, env_rs, work, log)
    after = r19.real_aws_sam_state()
    if before != after:
        sys.exit("home guard: the real ~/.aws-sam changed")
    print(f"home guard: real ~/.aws-sam unchanged ({len(after)} entries)")


if __name__ == "__main__":
    main()
