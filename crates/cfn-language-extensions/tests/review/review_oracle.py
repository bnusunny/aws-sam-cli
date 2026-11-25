"""Run upstream aws-sam-cli 1.174.1 over the reviewer's cases (gen_review_cases.py output).

    env -i PATH=/usr/bin:/bin HOME=<scratch> LANG=C.UTF-8 PYTHONPATH=<upstream>/aws-sam-cli \
      unshare -rn python3.12 review_oracle.py <cases_dir> <out.jsonl>

Reuses langext_oracle.run_case (which sets dummy credentials via os.environ before
botocore is imported, and asserts samcli 1.174.1). Each line matches langext.jsonl.
"""

import json
import os
import sys

sys.setrecursionlimit(1000)  # Python's default, stated explicitly
sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "oracle"))

import langext_oracle as lo  # noqa: E402


def main():
    cases_dir, out = sys.argv[1], sys.argv[2]
    recs = []
    for f in sorted(os.listdir(cases_dir)):
        spec = json.load(open(os.path.join(cases_dir, f), encoding="utf-8"))
        case = {
            "id": f[:-5], "corpus": "review", "source": f, "api": spec.get("api", "process"),
            "parameters": spec.get("parameters"), "pseudo": spec.get("pseudo"),
            "mode": spec.get("mode", "partial"), "placeholder": False, "expect": spec["expect"],
        }
        recs.append(lo.run_case(case, spec["template"]))
    with open(out, "w", encoding="utf-8") as fh:
        for r in recs:
            fh.write(json.dumps(r, ensure_ascii=False) + "\n")
    bad = [r["id"] for r in recs if r["expect"] != "unknown" and (r["expect"] == "ok") != r["ok"]]
    print(f"{len(recs)} cases, {sum(not r['ok'] for r in recs)} errors, expectation misses: {bad}")


if __name__ == "__main__":
    main()
