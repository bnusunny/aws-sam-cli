"""Python cookiecutter 2.7.1 oracle: python3 -I oracle.py <templates dir> <work dir>

For every template <templates>/<t>, runs cookiecutter(<t>, output_dir=<work>/<t>/out/a/b, no_input=True)
and prints {"name", "ok", "exc", "tree"} where tree maps every path under <work>/<t> (relative) to
{"kind": file|dir|link, "b64": ..., "mode": ...}. Also reports the ABS_ESCAPE file next to the templates.
"""

import os
import sys

WORK = os.path.abspath(sys.argv[2])
os.makedirs(WORK, exist_ok=True)
os.environ["HOME"] = os.path.join(WORK, "home")  # replay file / ~/.cookiecutters stay in scratch
os.environ["AWS_ACCESS_KEY_ID"] = "testing"
os.environ["AWS_SECRET_ACCESS_KEY"] = "testing"
os.environ["AWS_SESSION_TOKEN"] = "testing"
os.environ["AWS_CONFIG_FILE"] = "/dev/null"
os.environ["AWS_SHARED_CREDENTIALS_FILE"] = "/dev/null"
os.environ["AWS_EC2_METADATA_DISABLED"] = "true"
os.environ.pop("COOKIECUTTER_CONFIG", None)

import base64  # noqa: E402
import json  # noqa: E402
import shutil  # noqa: E402

import cookiecutter  # noqa: E402
from cookiecutter.main import cookiecutter as cc  # noqa: E402

assert cookiecutter.__version__ == "2.7.1", cookiecutter.__version__

TEMPLATES = os.path.abspath(sys.argv[1])
ABS = os.path.join(TEMPLATES, "..", "ABS_ESCAPE.txt")


def tree(root):
    out = {}
    for dp, ds, fs in os.walk(root):
        for n in ds + fs:
            p = os.path.join(dp, n)
            rel = os.path.relpath(p, root)
            if rel.startswith("home"):
                continue
            if os.path.islink(p):
                out[rel] = {"kind": "link", "to": os.readlink(p)}
            elif os.path.isdir(p):
                out[rel] = {"kind": "dir"}
            else:
                with open(p, "rb") as f:
                    out[rel] = {"kind": "file", "b64": base64.b64encode(f.read()).decode(),
                                "mode": oct(os.stat(p).st_mode & 0o777)}
    return out


for t in sorted(os.listdir(TEMPLATES)):
    w = os.path.join(WORK, t)
    shutil.rmtree(w, ignore_errors=True)
    out_dir = os.path.join(w, "out", "a", "b")
    os.makedirs(out_dir)
    if os.path.exists(ABS):
        os.remove(ABS)
    rec = {"name": t}
    cwd = os.getcwd()
    try:
        cc(os.path.join(TEMPLATES, t), output_dir=out_dir, no_input=True)
        rec["ok"], rec["exc"] = True, None
    except BaseException as e:  # noqa: BLE001
        rec["ok"], rec["exc"] = False, f"{type(e).__name__}: {e}"[:400]
    os.chdir(cwd)
    rec["tree"] = tree(w)
    rec["abs_escape"] = os.path.exists(ABS)
    print(json.dumps(rec), flush=True)
