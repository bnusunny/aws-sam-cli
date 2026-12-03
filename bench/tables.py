#!/usr/bin/env python3
"""Prints the r19 report's tables (markdown) from the JSON that bench/run.py wrote.

    python3 bench/tables.py <data dir>

Reads only the data files; runs nothing.
"""

import json
import sys
from pathlib import Path


def load(d, name):
    p = d / f"{name}.json"
    return json.loads(p.read_text()) if p.exists() else None


def ms(x):
    return f"{x:,.1f}" if x >= 100 else f"{x:.2f}"


def ratio(py, rs):
    return f"{py / rs:,.0f}x" if py / rs >= 10 else f"{py / rs:.1f}x"


def series_table(sec, title, cases=None):
    print(f"\n### {title}\n")
    print("| Case | sam-rs median / p90 / min (ms) | Python median / p90 / min (ms) | Python / sam-rs (median) | Max RSS sam-rs / Python (MiB) |")
    print("|---|---|---|---|---|")
    for case, sides in sec["series"].items():
        if cases and case not in cases:
            continue
        if "sam-rs" not in sides or "python" not in sides:
            continue
        r, p = sides["sam-rs"]["wall_ms"], sides["python"]["wall_ms"]
        rr, pr = sides["sam-rs"]["maxrss_kb"]["max"] / 1024, sides["python"]["maxrss_kb"]["max"] / 1024
        print(
            f"| `{case}` | {ms(r['median'])} / {ms(r['p90'])} / {ms(r['min'])} | "
            f"{ms(p['median'])} / {ms(p['p90'])} / {ms(p['min'])} | {ratio(p['median'], r['median'])} | "
            f"{rr:.1f} / {pr:.1f} |"
        )


def main():
    d = Path(sys.argv[1])
    st = load(d, "startup")
    if st:
        series_table(st, "A. Startup and validate (warm)")
        print("\nValidate verdicts: " + ", ".join(
            f"{c}: {v['verdict']['sam-rs']} vs {v['verdict']['python']}"
            for c, v in st["series"].items() if "verdict" in v))
    b = load(d, "build")
    if b:
        series_table(b, "B. sam build (warm)")
        print("\nBuild outputs:\n")
        for n, c in b["outputs"].items():
            print(f"- `{n}`: match={c['match']}, files {c['files_sam_rs']}/{c['files_python']}, "
                  f"template bytes identical={c['template_bytes_identical']}, differ={c['bytes_differ']}")
    t = load(d, "translator")
    if t:
        e1 = t.get("e1") or {}
        if e1:
            print("\n### E1. In-process translator loop (2,064 cases)\n")
            print("| | sam-rs | Python | Python / sam-rs |")
            print("|---|---|---|---|")
            r, p = e1["sam-rs"], e1["python"]
            rows = [
                ("pass total, median (s)", r["pass_total_s"]["median"], p["pass_total_s"]["median"]),
                ("pass total, p90 (s)", r["pass_total_s"]["p90"], p["pass_total_s"]["p90"]),
                ("pass total, min (s)", r["pass_total_s"]["min"], p["pass_total_s"]["min"]),
                ("per template, median of case medians (ms)", r["per_template_ms_of_case_medians"]["median"], p["per_template_ms_of_case_medians"]["median"]),
                ("per template, p90 of case medians (ms)", r["per_template_ms_of_case_medians"]["p90"], p["per_template_ms_of_case_medians"]["p90"]),
                ("per template, max of case medians (ms)", r["per_template_ms_of_case_medians"]["max"], p["per_template_ms_of_case_medians"]["max"]),
            ]
            for label, a, c in rows:
                print(f"| {label} | {a:.3f} | {c:.3f} | {ratio(c, a)} |")
            print(f"| templates per second | {r['templates_per_s']:,.0f} | {p['templates_per_s']:,.1f} | {ratio(r['templates_per_s'], p['templates_per_s'])} |")
            print(f"| process wall, {r['passes']} measured + warm-up passes (s) | {r['process_wall_s']:.1f} | {p['process_wall_s']:.1f} | |")
            print(f"| process max RSS (MiB) | {r['maxrss_kb'] / 1024:.1f} | {p['maxrss_kb'] / 1024:.1f} | |")
            print("\nSlowest 10 (median ms) sam-rs: " + ", ".join(f"`{c}` {v:.2f}" for c, v in r["slowest10"]))
            print("\nSlowest 10 (median ms) Python: " + ", ".join(f"`{c}` {v:.1f}" for c, v in p["slowest10"]))
            print(f"\nPython import (in-process, one run): {json.dumps(e1['python_import'])}")
            print(f"\nE1 compare: {json.dumps(e1['compare'])}")
            print("\nPython one-time cost, one process each:\n")
            for c in ["python-import-samtranslator", "python-bare-interpreter"]:
                w = t["series"][c]["python"]["wall_ms"]
                print(f"- `{c}`: median {ms(w['median'])} / p90 {ms(w['p90'])} / min {ms(w['min'])} ms")
        e2 = t.get("e2")
        if e2:
            sizes = {x["name"]: x["input_bytes"] for x in e2["templates"]}
            print("\n### E2. One process per translate\n")
            print("| Template (input bytes) | sam-rs median / p90 / min (ms) | Python median / p90 / min (ms) | Python / sam-rs |")
            print("|---|---|---|---|")
            for case, sides in t["series"].items():
                if not case.startswith("e2-"):
                    continue
                n = case[3:]
                r, p = sides["sam-rs"]["wall_ms"], sides["python"]["wall_ms"]
                print(f"| `{n}` ({sizes[n]:,}) | {ms(r['median'])} / {ms(r['p90'])} / {ms(r['min'])} | "
                      f"{ms(p['median'])} / {ms(p['p90'])} / {ms(p['min'])} | {ratio(p['median'], r['median'])} |")
            print(f"\nE2 compare: {json.dumps(e2['compare'])}")
    c = load(d, "cold")
    if c:
        print("\n### Cold first run\n")
        print("| Case | sam-rs (ms) | Python (ms) | Python / sam-rs | files evicted sam-rs / Python |")
        print("|---|---|---|---|---|")
        for case, sides in c["cold"].items():
            r, p = sides["sam-rs"], sides["python"]
            print(f"| `{case}` | {ms(r['wall_ms'])} | {ms(p['wall_ms'])} | {ratio(p['wall_ms'], r['wall_ms'])} | {r['files_evicted']} / {p['files_evicted']} |")
        for case, sides in c["cold"].items():
            for s, v in sides.items():
                print(f"- {case} {s}: before {v['fincore_before (RES SIZE)']}, after evict {v['fincore_after_evict (RES SIZE)']}")


if __name__ == "__main__":
    main()
