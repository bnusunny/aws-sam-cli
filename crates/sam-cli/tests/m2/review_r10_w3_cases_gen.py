"""Reviewer probes for r10/w3 (cookiecutter path safety and parity), recorded from Python sam.

    python3 crates/sam-cli/tests/m2/review_r10_w3_cases_gen.py
    SAM_UPSTREAM_DIR=... crates/sam-cli/tests/m2/oracle.sh init/review-w3-

Every case is offline and writes only inside the case work dir. An existing expected.json is
kept (re-record with oracle.sh). Markers (`gap`, `divergence` + `sam_rs_expect`) live in
review_r10_w3_markers.json.
"""

import json
import os
import shutil
import stat
import zipfile

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.join(HERE, "cases")
MARKERS_FILE = os.path.join(HERE, "review_r10_w3_markers.json")
MARKERS = json.load(open(MARKERS_FILE)) if os.path.exists(MARKERS_FILE) else {}


def write(base, rel, text, mode=None):
    p = os.path.join(base, rel)
    os.makedirs(os.path.dirname(p), exist_ok=True)
    with open(p, "wb") as f:
        f.write(text if isinstance(text, bytes) else text.encode())
    if mode:
        os.chmod(p, mode)


def case(cmd, name, args, inputs, links=None, **kw):
    d = os.path.join(ROOT, cmd, name)
    expected = os.path.join(d, "expected.json")
    kept = open(expected).read() if os.path.exists(expected) else None
    if os.path.isdir(d):
        shutil.rmtree(d)
    inp = os.path.join(d, "input")
    os.makedirs(inp)
    write(inp, ".keep", "")
    for rel, body in inputs.items():
        if isinstance(body, tuple):
            write(inp, rel, body[0], body[1])
        else:
            write(inp, rel, body)
    for rel, target in (links or {}).items():
        p = os.path.join(inp, rel)
        os.makedirs(os.path.dirname(p), exist_ok=True)
        os.symlink(target, p)
    spec = {"args": args, "tree": ["."]}
    spec.update(kw)
    spec.update(MARKERS.get(f"{cmd}/{name}", {}))
    with open(os.path.join(d, "case.json"), "w") as f:
        json.dump(spec, f, indent=2)
        f.write("\n")
    if kept is not None:
        with open(expected, "w") as f:
            f.write(kept)
    return inp


def zip_entries(dst, entries):
    """entries: (name, data, unix_mode or None) in archive order."""
    with zipfile.ZipFile(dst, "w") as z:
        for name, data, mode in entries:
            zi = zipfile.ZipInfo(name, date_time=(2020, 1, 1, 0, 0, 0))
            if mode is not None:
                zi.external_attr = mode << 16
            z.writestr(zi, data)


CC = '{"project_name": "proj"}'
README = "Hello {{ cookiecutter.project_name }}\n"
X = 0o755
HTTP = ["init", "--location", "<FAKE>/m2-static<CASE>/tmpl.zip", "--no-input"]

# 1. A project name with `..` and a failing hook: upstream normpaths the project dir (it is
#    the work dir, which exists); sam-rs must never delete the work dir.
case("init", "review-w3-project-dotdot-hook-fail",
     ["init", "--location", "tmpl", "--no-input", "--name", "x/.."], {
         "keep.txt": "user file\n",
         "tmpl/cookiecutter.json": CC,
         "tmpl/hooks/pre_gen_project.sh": ("#!/bin/sh\nexit 1\n", X),
         "tmpl/{{cookiecutter.project_name}}/README.md": README,
     }, covers=["error:hook-failed"], strip_tracebacks=True)
# 1b. The same name with a template render error (no hook): main's code path.
case("init", "review-w3-project-dotdot-render-error",
     ["init", "--location", "tmpl", "--no-input", "--name", "x/.."], {
         "keep.txt": "user file\n",
         "tmpl/cookiecutter.json": CC,
         "tmpl/{{cookiecutter.project_name}}/README.md": "{{ cookiecutter.nope }}\n",
     }, strip_tracebacks=True)

# 2. `{% include %}` of a path outside the template: Jinja2's FileSystemLoader refuses `..`.
case("init", "review-w3-include-dotdot", ["init", "--location", "tmpl", "--no-input"], {
    "secret.txt": "host secret\n",
    "tmpl/cookiecutter.json": CC,
    "tmpl/{{cookiecutter.project_name}}/README.md": "{% include '../../secret.txt' %}",
}, covers=["mode:jinja-extensions"], strip_tracebacks=True)

# 3. A hook that is a symlink to a script outside the template.
case("init", "review-w3-hook-symlink-outside", ["init", "--location", "tmpl", "--no-input"], {
    "outside.sh": ("#!/bin/sh\ntouch outside-hook-ran\n", X),
    "tmpl/cookiecutter.json": CC,
    "tmpl/{{cookiecutter.project_name}}/README.md": README,
}, links={"tmpl/hooks/pre_gen_project.sh": "../../outside.sh"}, covers=["mode:hooks"])

# 4. Adversarial zips served by the fake's static server.
TOP_FILES = [
    ("cookiecutter.json", CC.encode(), None),
    ("{{cookiecutter.project_name}}/README.md", README.encode(), None),
]


def http_zip_case(name, entries, **kw):
    d = case("init", name, HTTP, {}, aws=True, covers=["mode:location-http"], **kw)
    zip_entries(os.path.join(d, "tmpl.zip"), entries)


http_zip_case("review-w3-zip-slip-entry", [("top/", b"", None)]
              + [("top/" + n, b, m) for n, b, m in TOP_FILES]
              + [("top/../../evil.txt", b"slip\n", None),
                 ("../../../../evil2.txt", b"slip\n", None)])
http_zip_case("review-w3-zip-abs-entry", [("top/", b"", None)]
              + [("top/" + n, b, m) for n, b, m in TOP_FILES]
              + [("/top/{{cookiecutter.project_name}}/abs.txt", b"abs\n", None)])
http_zip_case("review-w3-zip-symlink-entry", [("top/", b"", None)]
              + [("top/" + n, b, m) for n, b, m in TOP_FILES]
              + [("top/{{cookiecutter.project_name}}/link", b"../../../../../etc/hostname",
                  stat.S_IFLNK | 0o777)])
http_zip_case("review-w3-zip-dotdot-top", [("../top/", b"", None)]
              + [("../top/" + n, b, m) for n, b, m in TOP_FILES])
http_zip_case("review-w3-zip-dot-top", [("./", b"", None)]
              + [("./" + n, b, m) for n, b, m in TOP_FILES])

# 4b. CPython's json accepts NaN / Infinity (a documented sam-rs shortcut).
case("init", "review-w3-cc-json-nan", ["init", "--location", "tmpl", "--no-input"], {
    "tmpl/cookiecutter.json": '{"project_name": "proj", "n": NaN}',
    "tmpl/{{cookiecutter.project_name}}/README.md": "n={{ cookiecutter.n }}\n",
}, covers=["error:cc-json"])

# 5. EventBridge code binding with a `../` entry (upstream zip.unzip sanitises it).
src = json.load(open(os.path.join(ROOT, "init", "w3-eb-single", "case.json")))
seed = src["seed"]
for reg in seed["schemas"]["registries"].values():
    for sc in reg["schemas"].values():
        sc["CodeBindings"] = {"Python36": {
            "../escaped.py": "x = 1\n",
            "schema/aws/ec2/ok.py": "y = 2\n",
        }}
case("init", "review-w3-eb-binding-slip", src["args"], {}, stdin=src["stdin"], seed=seed,
     **{k: v for k, v in src.items()
        if k not in ("args", "stdin", "seed", "tree", "divergence", "sam_rs_expect", "gap")})

# 6. A user --location that happens to start with sam-rs's internal bundled-template prefix.
case("init", "review-w3-bundled-prefix-location",
     ["init", "--location", "sam-rs-bundled-template:cookiecutter-aws-sam-hello-python", "--no-input"],
     {}, covers=["mode:location-dir"])
