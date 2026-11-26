"""Copies the r7 cases whose output carries seeded (deterministic) timestamps into
tests/m2/review-time-cases, each twice: as is, and with TZ=Asia/Tokyo on both sides.
Record and check them with M2_NO_TIME_NORM=1 so `<TIME>` does not hide the timestamps:

    python3 crates/sam-cli/tests/m2/review_time_cases_gen.py
    M2_NO_TIME_NORM=1 M2_CASES_DIR=crates/sam-cli/tests/m2/review-time-cases \
        SAM_UPSTREAM_DIR=... crates/sam-cli/tests/m2/oracle.sh
    M2_NO_TIME_NORM=1 M2_CASES_DIR=... target/debug/examples/m2 check

sync is left out: its deploy event times come from the fake's real clock.
"""

import glob
import json
import os
import shutil

HERE = os.path.dirname(os.path.abspath(__file__))
SRC = os.path.join(HERE, "cases")
DST = os.path.join(HERE, "review-time-cases")
GROUPS = ("logs", "traces", "remote-execution-get", "remote-execution-history", "remote-invoke")


def main():
    for exp in sorted(glob.glob(os.path.join(SRC, "*", "*", "expected.json"))):
        d = os.path.dirname(exp)
        group, name = d.split(os.sep)[-2:]
        if group not in GROUPS or "<TIME>" not in open(exp).read():
            continue
        for suffix, env in (("", None), ("-tokyo", {"TZ": "Asia/Tokyo"})):
            out = os.path.join(DST, group, name + suffix)
            if os.path.isdir(out):
                shutil.rmtree(out)
            shutil.copytree(d, out, ignore=shutil.ignore_patterns("expected.json"))
            spec = json.load(open(os.path.join(out, "case.json")))
            if env:
                spec.setdefault("env", {}).update(env)
            spec["note"] = f"review probe: cases/{group}/{name}, timestamps kept"
            with open(os.path.join(out, "case.json"), "w") as f:
                json.dump(spec, f, indent=2, ensure_ascii=False)
                f.write("\n")


if __name__ == "__main__":
    main()
