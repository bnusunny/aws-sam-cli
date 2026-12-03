#!/usr/bin/env python3
"""r19 benchmark harness: sam-rs against Python sam 1.174.1 / aws-sam-translator 1.118.0.

    bench/run.sh <section> [options]     (never call this file directly: run.sh enters the netns)

Sections: host, startup (A), build (B), translator (E1 + E2), cold. Peak memory (C) is the
`ru_maxrss` that wait4(2) reports for every timed run of A and B, the same number GNU
`time -v` prints as "Maximum resident set size" (the largest single process of the tree).
Install footprint (D) is bench/footprint.sh, which needs the network for pip.

Isolation (the M2 harness's, crates/sam-cli/tests/m2/harness.rs):
- the process refuses to run unless its network namespace has only `lo` (run.sh is
  `unshare -rn`);
- every child gets a cleared environment. sam-rs: static dummy credentials and region set
  here in code, AWS_CONFIG_FILE and AWS_SHARED_CREDENTIALS_FILE=/dev/null, IMDS off, and
  AWS_ENDPOINT_URL at a closed loopback port. Python sam: bench/sam_py.py, which runs the M2
  oracle (dummy credentials set in-process before botocore is imported, samcli 1.174.1
  asserted) after checking samtranslator 1.118.0 and aws-lambda-builders 1.71.0;
- HOME, __SAM_CLI_APP_DIR and TMPDIR point into a per-series temp dir under
  target/r19-bench-tmp; the real ~/.aws-sam is stat'ed (never read) before and after, and a
  change fails the run.

Timing: wall time from fork to wait4 (time.perf_counter_ns), 3 warm-up runs then 20 measured
runs per series unless --warmup/--runs say otherwise; median, p90 (inclusive quantiles), min.
Raw samples go to <data>/<section>-samples.csv, summaries to <data>/<section>.json.
"""

import argparse
import csv
import hashlib
import json
import os
import platform
import shutil
import socket
import statistics
import subprocess
import sys
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parent
MEMBER = REPO.parent.parent.parent
UPSTREAM = Path(os.environ.get("SAM_UPSTREAM_DIR") or MEMBER / "upstream")
TARGET = Path(os.environ.get("CARGO_TARGET_DIR") or REPO / "target")
SAM_RS = TARGET / "x86_64-unknown-linux-musl" / "release" / "sam"
TRANSLATE_BENCH = TARGET / "release" / "examples" / "translate_bench"
TMP_ROOT = TARGET / "r19-bench-tmp"
PY = shutil.which("python3")
TRANSLATOR_DIR = UPSTREAM / "serverless-application-model" / "tests" / "translator"
BUILDCMD = UPSTREAM / "aws-sam-cli" / "tests" / "integration" / "testdata" / "buildcmd"
M2_CASES = REPO / "crates" / "sam-cli" / "tests" / "m2" / "cases"

# ---------------------------------------------------------------------------------------
# Isolation.


def require_netns():
    names = sorted(n for _, n in socket.if_nameindex())
    if names != ["lo"]:
        sys.exit(f"run.py: network interfaces {names}; run through bench/run.sh (unshare -rn)")


def real_aws_sam_state():
    """Path -> (size, mtime_ns) of every entry under the real ~/.aws-sam (stat only)."""
    root = Path(os.environ["HOME"]) / ".aws-sam"
    out = {}
    if not root.exists():
        return out
    for dirpath, dirnames, filenames in os.walk(root):
        for n in dirnames + filenames:
            p = os.path.join(dirpath, n)
            st = os.lstat(p)
            out[p] = (st.st_size, st.st_mtime_ns)
    st = os.lstat(root)
    out[str(root)] = (st.st_size, st.st_mtime_ns)
    return out


def base_env(home, tmp):
    return {
        "PATH": os.environ.get("PATH", ""),
        "HOME": str(home),
        "__SAM_CLI_APP_DIR": str(home / ".aws-sam"),
        "TMPDIR": str(tmp),
        "LANG": "C.UTF-8",
        "SAM_CLI_TELEMETRY": "0",
    }


def rust_env(home, tmp):
    env = base_env(home, tmp)
    # Static dummy credentials and region, set here in code (as harness.rs does): the binary
    # never sees the caller's AWS setup, and any AWS call goes to a closed loopback port.
    env.update(
        {
            "AWS_ACCESS_KEY_ID": "testing",
            "AWS_SECRET_ACCESS_KEY": "testing",
            "AWS_DEFAULT_REGION": "us-east-1",
            "AWS_CONFIG_FILE": "/dev/null",
            "AWS_SHARED_CREDENTIALS_FILE": "/dev/null",
            "AWS_EC2_METADATA_DISABLED": "true",
            "AWS_ENDPOINT_URL": "http://127.0.0.1:9",
        }
    )
    return env


def py_env(home, tmp, pythonpath):
    env = base_env(home, tmp)
    env["PYTHONPATH"] = ":".join(str(p) for p in pythonpath)
    return env


SAM_PY_PATH = [UPSTREAM / "aws-sam-cli", UPSTREAM / "serverless-application-model"]
TRANSLATOR_PY_PATH = [UPSTREAM / "serverless-application-model"]


class Side:
    """How one side runs a sam command line."""

    def __init__(self, name):
        self.name = name

    def argv(self, args):
        if self.name == "sam-rs":
            return [str(SAM_RS), *args]
        return [PY, str(HERE / "sam_py.py"), "--endpoint", "http://127.0.0.1:9", "--", *args]

    def env(self, home, tmp):
        if self.name == "sam-rs":
            return rust_env(home, tmp)
        return py_env(home, tmp, SAM_PY_PATH)


SIDES = [Side("sam-rs"), Side("python")]

_series_no = 0


def fresh_dirs(label):
    """A new HOME and TMPDIR under target/r19-bench-tmp."""
    global _series_no
    _series_no += 1
    root = TMP_ROOT / f"{_series_no:03d}-{label}"
    if root.exists():
        shutil.rmtree(root)
    home, tmp, work = root / "home", root / "tmp", root / "work"
    for d in (home, tmp, work):
        d.mkdir(parents=True)
    return home, tmp, work


# ---------------------------------------------------------------------------------------
# Measuring.


def run_once(argv, env, cwd, out_dir, tag):
    """One run: (wall ms, max RSS KiB, exit code, stdout path, stderr path)."""
    out = out_dir / f"{tag}.out"
    err = out_dir / f"{tag}.err"
    with open(out, "wb") as fo, open(err, "wb") as fe:
        t0 = time.perf_counter_ns()
        p = subprocess.Popen(argv, env=env, cwd=cwd, stdin=subprocess.DEVNULL, stdout=fo, stderr=fe)
        _, status, ru = os.wait4(p.pid, 0)
        t1 = time.perf_counter_ns()
        p.returncode = os.waitstatus_to_exitcode(status)
    return {"wall_ms": (t1 - t0) / 1e6, "maxrss_kb": ru.ru_maxrss, "rc": p.returncode, "out": out, "err": err}


def summarize(values):
    v = sorted(values)
    return {
        "n": len(v),
        "median": statistics.median(v),
        "p90": statistics.quantiles(v, n=10, method="inclusive")[8] if len(v) > 1 else v[0],
        "min": v[0],
        "max": v[-1],
        "mean": statistics.fmean(v),
        "stdev": statistics.stdev(v) if len(v) > 1 else 0.0,
    }


class Recorder:
    def __init__(self, data, section):
        self.data = data
        self.section = section
        self.rows = []
        self.summary = {"section": section, "load_start": os.getloadavg(), "series": {}}

    def series(self, case, side, argv, env, cwd, warmup, runs, prepare=None):
        out_dir = cwd.parent / "out"
        out_dir.mkdir(exist_ok=True)
        samples = []
        first = None
        for i in range(warmup + runs):
            if prepare:
                prepare()
            s = run_once(argv, env, cwd, out_dir, f"{side}-{i}")
            if first is None:
                first = s
            if s["rc"] != first["rc"]:
                raise SystemExit(f"{case}/{side}: exit code {s['rc']} on run {i}, {first['rc']} on run 0")
            if i >= warmup:
                samples.append(s)
                self.rows.append([self.section, case, side, i - warmup, f"{s['wall_ms']:.3f}", s["maxrss_kb"], s["rc"]])
        last = samples[-1]
        res = {
            "argv": [str(a) for a in argv],
            "rc": last["rc"],
            "wall_ms": summarize([s["wall_ms"] for s in samples]),
            "maxrss_kb": summarize([s["maxrss_kb"] for s in samples]),
            "stdout": last["out"].read_text(errors="replace")[:4000],
            # The full last stdout; the next series in the same dir overwrites it.
            "stdout_path": str(last["out"]),
            "stderr": last["err"].read_text(errors="replace")[:4000],
        }
        self.summary["series"].setdefault(case, {})[side] = res
        w = res["wall_ms"]
        print(
            f"{self.section} {case:24} {side:7} rc={res['rc']} median={w['median']:9.2f} ms "
            f"p90={w['p90']:9.2f} min={w['min']:9.2f} rss={res['maxrss_kb']['median'] / 1024:7.1f} MiB",
            flush=True,
        )
        return res

    def save(self):
        self.summary["load_end"] = os.getloadavg()
        with open(self.data / f"{self.section}-samples.csv", "w", newline="") as f:
            w = csv.writer(f)
            w.writerow(["section", "case", "side", "run", "wall_ms", "maxrss_kb", "rc"])
            w.writerows(self.rows)
        with open(self.data / f"{self.section}.json", "w") as f:
            json.dump(self.summary, f, indent=2, default=str)


# ---------------------------------------------------------------------------------------
# Sections.


def sha256(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def section_host(args):
    def cmd(*c):
        return subprocess.run(c, capture_output=True, text=True).stdout.strip()

    lscpu = cmd("lscpu")
    model = next((ln.split(":", 1)[1].strip() for ln in lscpu.splitlines() if ln.startswith("Model name")), "?")
    info = {
        "cpu_model": model,
        "cores_online": os.cpu_count(),
        "loadavg": os.getloadavg(),
        "kernel": platform.release(),
        "machine": platform.machine(),
        "os_release": cmd("sh", "-c", ". /etc/os-release && echo $PRETTY_NAME"),
        "mem_total_kb": next(
            int(ln.split()[1]) for ln in open("/proc/meminfo") if ln.startswith("MemTotal")
        ),
        "python": cmd(PY, "-c", "import sys; print(sys.version)"),
        "python_exe": PY,
        "sam_rs_binary": str(SAM_RS),
        "sam_rs_sha256": sha256(SAM_RS) if SAM_RS.exists() else None,
        "sam_rs_file": cmd("file", "-b", str(SAM_RS)),
        "git_head": cmd("git", "-C", str(REPO), "rev-parse", "HEAD"),
        "git_status": cmd("git", "-C", str(REPO), "status", "--porcelain"),
        "lscpu": lscpu,
    }
    (args.data / "host.json").write_text(json.dumps(info, indent=2))
    print(json.dumps({k: v for k, v in info.items() if k != "lscpu"}, indent=2))


VALIDATE_TEMPLATES = {
    # Success fixtures that name no managed policy (Python validate would call IAM for one; none
    # of these reach ManagedPolicyLoader.load, so no mock is needed and none is installed).
    "validate-small": "function_with_alias.yaml",
    "validate-medium": "api_with_auth_all_maximum.yaml",
    "validate-large": "implicit_http_api_with_many_conditions.yaml",
}

STARTUP_CASES = [("version", ["--version"]), ("help", ["--help"]), ("build-help", ["build", "--help"])]


def section_startup(args):
    rec = Recorder(args.data, "startup")
    cases = list(STARTUP_CASES) + [(k, ["validate", "-t", "template.yaml"]) for k in VALIDATE_TEMPLATES]
    if args.only:
        cases = [c for c in cases if c[0] in args.only]
    for case, sam_args in cases:
        for side in SIDES:
            home, tmp, work = fresh_dirs(f"{case}-{side.name}")
            if case in VALIDATE_TEMPLATES:
                shutil.copy(TRANSLATOR_DIR / "input" / VALIDATE_TEMPLATES[case], work / "template.yaml")
            rec.series(case, side.name, side.argv(sam_args), side.env(home, tmp), work, args.warmup, args.runs)
        both = rec.summary["series"][case]
        r, p = both["sam-rs"], both["python"]
        if case in VALIDATE_TEMPLATES:
            verdict = {
                s: {"rc": x["rc"], "valid": "is a valid SAM Template" in x["stdout"]} for s, x in both.items()
            }
            verdict["same"] = verdict["sam-rs"] == verdict["python"]
            both["verdict"] = verdict
            print(f"  verdict {verdict}")
        else:
            both["stdout_identical"] = r["stdout"] == p["stdout"]
    rec.save()


def tagged_yaml_load(text):
    import yaml

    class Loader(yaml.SafeLoader):
        pass

    def tag(loader, suffix, node):
        if isinstance(node, yaml.ScalarNode):
            v = loader.construct_scalar(node)
        elif isinstance(node, yaml.SequenceNode):
            v = loader.construct_sequence(node, deep=True)
        else:
            v = loader.construct_mapping(node, deep=True)
        return {"!" + suffix: v}

    Loader.add_multi_constructor("!", tag)
    return yaml.load(text, Loader=Loader)


def tree_digest(root):
    out = {}
    for dirpath, _, filenames in os.walk(root):
        for n in filenames:
            p = Path(dirpath) / n
            out[str(p.relative_to(root))] = sha256(p)
    return out


def compare_build_trees(a, b):
    """Compares two .aws-sam/build dirs the M3 way: same relative file set, same bytes; the
    built template.yaml, when the bytes differ, as parsed YAML."""
    da, db = tree_digest(a), tree_digest(b)
    res = {"files_sam_rs": len(da), "files_python": len(db)}
    res["only_sam_rs"] = sorted(set(da) - set(db))
    res["only_python"] = sorted(set(db) - set(da))
    differ = sorted(k for k in set(da) & set(db) if da[k] != db[k])
    template_parsed_equal = None
    if "template.yaml" in differ:
        template_parsed_equal = tagged_yaml_load((a / "template.yaml").read_text()) == tagged_yaml_load(
            (b / "template.yaml").read_text()
        )
        if template_parsed_equal:
            differ.remove("template.yaml")
    res["bytes_differ"] = differ
    res["template_bytes_identical"] = da.get("template.yaml") == db.get("template.yaml")
    res["template_parsed_equal"] = template_parsed_equal
    res["match"] = not (res["only_sam_rs"] or res["only_python"] or differ)
    return res


PARAMS_PY = "Runtime=python3.12 CodeUri=PreBuiltPython Handler=main.handler"
BUILD_PROJECTS = {
    # python_pip, no requirements.txt (upstream buildcmd template.yaml + PreBuiltPython)
    "python-pip": {
        "files": [(BUILDCMD / "template.yaml", "template.yaml"), (BUILDCMD / "PreBuiltPython", "PreBuiltPython")],
        "args": ["build", "-t", "template.yaml", "--parameter-overrides", PARAMS_PY],
    },
    # nodejs_npm with a package.json and no dependencies: every upstream buildcmd Node project
    # has dependencies, so this is the M2 case build/nodejs-hello (npm pack + npm install).
    "nodejs-npm": {
        "files": [(M2_CASES / "build" / "nodejs-hello" / "input", ".")],
        "args": ["build"],
    },
    # BuildMethod: makefile (upstream dedup-functions-makefile-template.yaml); only
    # HelloWorldFunction, whose Makefile pip-installs an empty requirements file (HelloMars
    # installs `requests` from PyPI, which needs the network).
    "makefile": {
        "files": [
            (BUILDCMD / "dedup-functions-makefile-template.yaml", "template.yaml"),
            (BUILDCMD / "ProvidedWithMultipleFunctions", "ProvidedWithMultipleFunctions"),
        ],
        "args": ["build", "HelloWorldFunction", "-t", "template.yaml"],
    },
    # Four python3.12 functions on one CodeUri (upstream many-more-functions-template.yaml).
    "four-functions": {
        "files": [
            (BUILDCMD / "many-more-functions-template.yaml", "template.yaml"),
            (BUILDCMD / "PreBuiltPython", "PreBuiltPython"),
        ],
        "args": ["build", "-t", "template.yaml", "--parameter-overrides", PARAMS_PY],
    },
}


def stage(project, work):
    for src, dst in project["files"]:
        d = work / dst
        if src.is_dir():
            shutil.copytree(src, d, dirs_exist_ok=True)
        else:
            shutil.copy(src, d)


def section_build(args):
    rec = Recorder(args.data, "build")
    rec.summary["outputs"] = {}
    names = [n for n in BUILD_PROJECTS if not args.only or n in args.only]
    for name in names:
        project = BUILD_PROJECTS[name]
        built = {}
        for side in SIDES:
            home, tmp, work = fresh_dirs(f"build-{name}-{side.name}")
            stage(project, work)
            env = side.env(home, tmp)

            def wipe(work=work):
                shutil.rmtree(work / ".aws-sam", ignore_errors=True)

            rec.series(f"{name}-clean", side.name, side.argv(project["args"]), env, work, args.warmup, args.runs, wipe)
            keep = work.parent / "build-clean"
            shutil.copytree(work / ".aws-sam" / "build", keep)
            built[side.name] = keep
            # --cached: one untimed build fills the cache, then every timed run is a cache hit.
            wipe()
            cached = side.argv(project["args"] + ["--cached"])
            first = run_once(cached, env, work, work.parent, f"{side.name}-cache-fill")
            if first["rc"] != 0:
                raise SystemExit(f"{name}/{side.name}: cache fill exited {first['rc']}")
            rec.series(f"{name}-cached", side.name, cached, env, work, args.warmup, args.runs)
        cmp = compare_build_trees(built["sam-rs"], built["python"])
        rec.summary["outputs"][name] = cmp
        print(f"  outputs {name}: {json.dumps(cmp)}", flush=True)
    rec.save()


def times_summary(path):
    """Per-case and per-pass statistics of a translator times.csv (pass,case,ns)."""
    per_case, per_pass = {}, {}
    with open(path) as f:
        for row in csv.DictReader(f):
            ns = int(row["ns"])
            per_case.setdefault(row["case"], []).append(ns / 1e6)
            per_pass[row["pass"]] = per_pass.get(row["pass"], 0) + ns
    medians = {c: statistics.median(v) for c, v in per_case.items()}
    totals_s = [t / 1e9 for t in per_pass.values()]
    total = summarize(totals_s)
    return {
        "cases": len(per_case),
        "passes": len(per_pass),
        "pass_total_s": total,
        "templates_per_s": len(per_case) / total["median"],
        "per_template_ms_of_case_medians": summarize(list(medians.values())),
        "slowest10": sorted(medians.items(), key=lambda kv: -kv[1])[:10],
    }


def translator_compare(rs, py, result, env, cwd):
    argv = [PY, str(HERE / "translator_py.py"), "compare", str(rs), str(py), str(result)]
    p = subprocess.run(argv, env=env, cwd=cwd, capture_output=True, text=True)
    if p.returncode != 0:
        raise SystemExit(f"compare failed: {p.stderr}")
    return json.loads(Path(result).read_text())


def e2_templates(n=10):
    """`n` success fixtures spread evenly by input size, with no AWS::Serverless::Application."""
    cands = []
    for p in sorted((TRANSLATOR_DIR / "input").glob("*.yaml")):
        if p.name.startswith(("error_", "translate_", "feature_toggle_")):
            continue
        text = p.read_text()
        if "AWS::Serverless::Application" in text:
            continue
        cands.append((p.stat().st_size, p.stem))
    cands.sort()
    idx = sorted({round(i * (len(cands) - 1) / (n - 1)) for i in range(n)})
    return [cands[i] for i in idx]


def section_translator(args):
    rec = Recorder(args.data, "translator")
    d = args.data
    home, tmp, work = fresh_dirs("translator")
    renv = rust_env(home, tmp)
    penv = py_env(home, tmp, TRANSLATOR_PY_PATH)
    e1 = {}
    if not args.skip_e1:
        rs_out, rs_times = d / "e1-sam-rs-outputs.jsonl", d / "e1-sam-rs-times.csv"
        py_out, py_times, py_import = d / "e1-python-outputs.jsonl", d / "e1-python-times.csv", d / "e1-python-import.json"
        loops = {
            "sam-rs": [str(TRANSLATE_BENCH), "loop", str(TRANSLATOR_DIR), str(rs_out), str(rs_times), str(args.e1_warmup), str(args.e1_runs)],
            "python": [PY, str(HERE / "translator_py.py"), "loop", str(py_out), str(py_times), str(args.e1_warmup), str(args.e1_runs), str(py_import)],
        }
        for side, argv in loops.items():
            s = run_once(argv, renv if side == "sam-rs" else penv, work, work.parent, f"e1-{side}")
            if s["rc"] != 0:
                raise SystemExit(f"E1 {side} exited {s['rc']}: {s['err'].read_text()[-2000:]}")
            e1[side] = {"process_wall_s": s["wall_ms"] / 1e3, "maxrss_kb": s["maxrss_kb"], "log": s["err"].read_text()[-3000:]}
            e1[side].update(times_summary(rs_times if side == "sam-rs" else py_times))
            print(f"E1 {side}: {json.dumps({k: v for k, v in e1[side].items() if k != 'log'})}", flush=True)
        e1["python_import"] = json.loads(py_import.read_text())
        e1["compare"] = translator_compare(rs_out, py_out, d / "e1-compare.json", penv, work)
        print(f"E1 compare: {json.dumps(e1['compare'])[:2000]}", flush=True)
        # Interpreter + samtranslator import, per process (excluded from E1's per-template numbers).
        imp = [PY, "-c", "import samtranslator.translator.transform, samtranslator.yaml_helper"]
        rec.series("python-import-samtranslator", "python", imp, penv, work, args.warmup, args.runs)
        rec.series("python-bare-interpreter", "python", [PY, "-c", "pass"], penv, work, args.warmup, args.runs)
    rec.summary["e1"] = e1
    # E2: one process per translate.
    e2 = []
    rs_one, py_one = d / "e2-sam-rs-outputs.jsonl", d / "e2-python-outputs.jsonl"
    with open(rs_one, "w") as fr, open(py_one, "w") as fp:
        for size, name in e2_templates():
            case = f"e2-{name}"
            r = rec.series(case, "sam-rs", [str(TRANSLATE_BENCH), "one", str(TRANSLATOR_DIR), name, "aws"], renv, work, args.warmup, args.runs)
            p = rec.series(case, "python", [PY, str(HERE / "translator_py.py"), "one", name, "aws"], penv, work, args.warmup, args.runs)
            fr.write(Path(r["stdout_path"]).read_text())
            fp.write(Path(p["stdout_path"]).read_text())
            e2.append({"name": name, "input_bytes": size})
    rec.summary["e2"] = {"templates": e2, "compare": translator_compare(rs_one, py_one, d / "e2-compare.json", penv, work)}
    print(f"E2 compare: {json.dumps(rec.summary['e2']['compare'])[:1000]}", flush=True)
    rec.save()


def evict(paths):
    """Drops the page cache of every file under `paths` (posix_fadvise DONTNEED; clean pages
    only, and pages another process has mapped stay)."""
    n = 0
    for root in paths:
        root = Path(root)
        files = [root] if root.is_file() else (Path(dp) / f for dp, _, fs in os.walk(root) for f in fs)
        for f in files:
            try:
                fd = os.open(f, os.O_RDONLY | os.O_NOFOLLOW)
            except OSError:
                continue
            try:
                os.posix_fadvise(fd, 0, 0, os.POSIX_FADV_DONTNEED)
                n += 1
            finally:
                os.close(fd)
    return n


def resident(path):
    p = subprocess.run(["fincore", "--bytes", "--noheadings", "--output", "RES,SIZE", str(path)], capture_output=True, text=True)
    return p.stdout.strip()


def python_tree():
    base = Path(sys.base_prefix)
    return [base, UPSTREAM / "aws-sam-cli" / "samcli", UPSTREAM / "serverless-application-model" / "samtranslator"]


def section_cold(args):
    rec = Recorder(args.data, "cold")
    probes = {
        "sam-rs": [SAM_RS],
        "python": [
            Path(sys.base_prefix) / "lib" / "libpython3.12.so.1.0",
            UPSTREAM / "aws-sam-cli" / "samcli" / "cli" / "main.py",
            next((Path(sys.base_prefix) / "lib" / "python3.12" / "site-packages" / "botocore" / "data" / "iam" / "2010-05-08").glob("service-2.json*"), Path("/nonexistent")),
        ],
    }
    cold = {}
    cases = [("version", ["--version"], None), ("validate-medium", ["validate", "-t", "template.yaml"], "validate")]
    cases.append(("build-python-pip-clean", BUILD_PROJECTS["python-pip"]["args"], "build"))
    for case, sam_args, kind in cases:
        for side in SIDES:
            home, tmp, work = fresh_dirs(f"cold-{case}-{side.name}")
            if kind == "validate":
                shutil.copy(TRANSLATOR_DIR / "input" / VALIDATE_TEMPLATES["validate-medium"], work / "template.yaml")
            elif kind == "build":
                stage(BUILD_PROJECTS["python-pip"], work)
            before = {str(p): resident(p) for p in probes[side.name]}
            n = evict([SAM_RS] if side.name == "sam-rs" else python_tree())
            after = {str(p): resident(p) for p in probes[side.name]}
            r = rec.series(case, side.name, side.argv(sam_args), side.env(home, tmp), work, 0, 1)
            cold.setdefault(case, {})[side.name] = {
                "wall_ms": r["wall_ms"]["min"],
                "maxrss_kb": r["maxrss_kb"]["min"],
                "rc": r["rc"],
                "files_evicted": n,
                "fincore_before (RES SIZE)": before,
                "fincore_after_evict (RES SIZE)": after,
            }
    rec.summary["cold"] = cold
    rec.save()


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("section", choices=["host", "startup", "build", "translator", "cold"])
    ap.add_argument("--data", type=Path, default=MEMBER / "analysis" / "r19-bench-data")
    ap.add_argument("--warmup", type=int, default=3)
    ap.add_argument("--runs", type=int, default=20)
    ap.add_argument("--e1-warmup", type=int, default=3)
    ap.add_argument("--e1-runs", type=int, default=20)
    ap.add_argument("--skip-e1", action="store_true")
    ap.add_argument("--only", nargs="*")
    args = ap.parse_args()
    require_netns()
    args.data.mkdir(parents=True, exist_ok=True)
    TMP_ROOT.mkdir(parents=True, exist_ok=True)
    before = real_aws_sam_state()
    try:
        {"host": section_host, "startup": section_startup, "build": section_build,
         "translator": section_translator, "cold": section_cold}[args.section](args)
    finally:
        after = real_aws_sam_state()
        changed = sorted(k for k in set(before) | set(after) if before.get(k) != after.get(k))
        guard = {"section": args.section, "real_aws_sam_entries": len(after), "changed": changed}
        (args.data / f"home-guard-{args.section}.json").write_text(json.dumps(guard, indent=2))
        if changed:
            sys.exit(f"real ~/.aws-sam changed: {changed[:20]}")
        print(f"home guard: real ~/.aws-sam unchanged ({len(after)} entries)")


if __name__ == "__main__":
    main()
