"""r10 W3 cases: cookiecutter hooks, nested templates, Jinja extensions, _jinja2_env_vars,
Mercurial (a fake `hg` on PATH), http zip URLs (the fake's static server), Python json error
text, for `sam init` and `sam pipeline init`.

    python3 crates/sam-cli/tests/m2/r10_w3_cases_gen.py
    SAM_UPSTREAM_DIR=... crates/sam-cli/tests/m2/oracle.sh init/w3-
    SAM_UPSTREAM_DIR=... crates/sam-cli/tests/m2/oracle.sh pipeline-init/w3-

Markers (`divergence` + `sam_rs_expect`, `gap`) live in r10_w3_markers.json and are applied
here. Every case is offline; hooks only write inside the case work dir.
"""

import json
import os
import shutil
import zipfile

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.join(HERE, "cases")
MARKERS_FILE = os.path.join(HERE, "r10_w3_markers.json")
MARKERS = json.load(open(MARKERS_FILE)) if os.path.exists(MARKERS_FILE) else {}

PIPE_CONFIG = os.path.join(
    ROOT, "pipeline-init", "custom-confirm-question", "input", ".aws-sam", "pipeline", "pipelineconfig.toml"
)


def write(base, rel, text, mode=None):
    p = os.path.join(base, rel)
    os.makedirs(os.path.dirname(p), exist_ok=True)
    with open(p, "wb") as f:
        f.write(text if isinstance(text, bytes) else text.encode())
    if mode:
        os.chmod(p, mode)


def case(cmd, name, args, inputs, **kw):
    d = os.path.join(ROOT, cmd, name)
    # Keep the recording: regenerating a case does not re-record it (run oracle.sh for that).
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


def zip_dir(src, dst, top):
    with zipfile.ZipFile(dst, "w") as z:
        z.writestr(top + "/", "")
        for base, dirs, fs in sorted(os.walk(src)):
            dirs.sort()
            rel = os.path.relpath(base, src)
            for d in dirs:
                z.writestr(os.path.normpath(os.path.join(top, rel, d)) + "/", "")
            for f in sorted(fs):
                z.write(os.path.join(base, f), os.path.normpath(os.path.join(top, rel, f)))


CC = '{"project_name": "proj"}'
README = "Hello {{ cookiecutter.project_name }}\n"
INIT = ["init", "--location", "tmpl", "--no-input"]
X = 0o755

# ---- sam init: hooks ----------------------------------------------------------------------
case("init", "w3-hook-pre-gen-sh", INIT, {
    "tmpl/cookiecutter.json": CC,
    "tmpl/hooks/pre_gen_project.sh": ("#!/bin/sh\necho \"pre {{ cookiecutter.project_name }} in $(basename \"$PWD\")\" > pre.txt\n", X),
    "tmpl/{{cookiecutter.project_name}}/README.md": README,
}, covers=["mode:hooks"])
case("init", "w3-hook-post-gen-sh-stdout", INIT, {
    "tmpl/cookiecutter.json": CC,
    "tmpl/hooks/post_gen_project.sh": ("#!/bin/sh\necho hook says {{ cookiecutter.project_name }}\nls\n", X),
    "tmpl/{{cookiecutter.project_name}}/README.md": README,
}, covers=["mode:hooks"])
case("init", "w3-hook-not-executable", INIT, {
    "tmpl/cookiecutter.json": CC,
    "tmpl/hooks/post_gen_project.sh": "#!/bin/sh\ntouch made-by-hook\n",
    "tmpl/{{cookiecutter.project_name}}/README.md": README,
}, covers=["mode:hooks"])
case("init", "w3-hook-pre-prompt-sh", INIT, {
    "tmpl/cookiecutter.json": CC,
    "tmpl/hooks/pre_prompt.sh": ("#!/bin/sh\nprintf '{\"project_name\": \"from-pre-prompt\"}' > cookiecutter.json\n", X),
    "tmpl/{{cookiecutter.project_name}}/README.md": README,
}, covers=["mode:hooks"])
case("init", "w3-hook-fail-exit", INIT, {
    "tmpl/cookiecutter.json": CC,
    "tmpl/hooks/post_gen_project.sh": ("#!/bin/sh\necho failing >&2\nexit 3\n", X),
    "tmpl/{{cookiecutter.project_name}}/README.md": README,
}, covers=["mode:hooks", "error:hook-failed"], strip_tracebacks=True)
case("init", "w3-hook-pre-gen-fail", INIT, {
    "tmpl/cookiecutter.json": CC,
    "tmpl/hooks/pre_gen_project.sh": ("#!/bin/sh\nexit 1\n", X),
    "tmpl/{{cookiecutter.project_name}}/README.md": README,
}, covers=["mode:hooks", "error:hook-failed"], strip_tracebacks=True)
case("init", "w3-hook-no-shebang", INIT, {
    "tmpl/cookiecutter.json": CC,
    "tmpl/hooks/pre_gen_project.sh": ("echo no shebang\n", X),
    "tmpl/{{cookiecutter.project_name}}/README.md": README,
}, covers=["mode:hooks", "error:hook-failed"], strip_tracebacks=True,
    # The chained-traceback separator, which strip_tracebacks leaves.
    normalize=[["\n\nThe above exception was the direct cause of the following exception:\n\n", "\n"]])
case("init", "w3-hook-pre-prompt-fail", INIT, {
    "tmpl/cookiecutter.json": CC,
    "tmpl/hooks/pre_prompt.sh": ("#!/bin/sh\nexit 2\n", X),
    "tmpl/{{cookiecutter.project_name}}/README.md": README,
}, covers=["mode:hooks", "error:hook-failed"])
case("init", "w3-hook-backup-ignored", INIT, {
    "tmpl/cookiecutter.json": CC,
    "tmpl/hooks/post_gen_project.sh~": ("#!/bin/sh\ntouch should-not-exist\n", X),
    "tmpl/hooks/other.sh": ("#!/bin/sh\ntouch should-not-exist\n", X),
    "tmpl/{{cookiecutter.project_name}}/README.md": README,
}, covers=["mode:hooks"])
# .py hooks: Python sam from pip runs them; sam-rs refuses them as SAM CLI's bundle does.
case("init", "w3-hook-post-gen-py", INIT, {
    "tmpl/cookiecutter.json": CC,
    "tmpl/hooks/post_gen_project.py": "open('py-hook-ran.txt', 'w').write('ran')\n",
    "tmpl/{{cookiecutter.project_name}}/README.md": README,
})
case("init", "w3-hook-pre-prompt-py", INIT, {
    "tmpl/cookiecutter.json": CC,
    "tmpl/hooks/pre_prompt.py": "pass\n",
    "tmpl/{{cookiecutter.project_name}}/README.md": README,
})

# ---- sam init: nested templates -----------------------------------------------------------
NESTED = {
    "tmpl/cookiecutter.json": json.dumps({"templates": {
        "first": {"path": "./first", "title": "First one", "description": "the first"},
        "second": {"path": "./second", "title": "Second"},
    }}),
    "tmpl/first/cookiecutter.json": '{"project_name": "one"}',
    "tmpl/first/{{cookiecutter.project_name}}/a.txt": "first {{ cookiecutter.project_name }}\n",
    "tmpl/second/cookiecutter.json": '{"project_name": "two"}',
    "tmpl/second/{{cookiecutter.project_name}}/b.txt": "second {{ cookiecutter.project_name }}\n",
}
case("init", "w3-nested-templates", INIT, NESTED, covers=["mode:nested-template"])
case("init", "w3-nested-interactive", ["init", "--location", "tmpl"], NESTED,
     stdin="2\nmine\n", covers=["mode:nested-template"])
case("init", "w3-nested-old-style", INIT, {
    "tmpl/cookiecutter.json": json.dumps({"template": ["Alpha (alpha)", "Beta (beta)"]}),
    "tmpl/alpha/cookiecutter.json": '{"project_name": "al"}',
    "tmpl/alpha/{{cookiecutter.project_name}}/x.txt": "alpha\n",
    "tmpl/beta/cookiecutter.json": '{"project_name": "be"}',
    "tmpl/beta/{{cookiecutter.project_name}}/y.txt": "beta\n",
}, covers=["mode:nested-template"])
case("init", "w3-nested-outside", INIT, {
    "tmpl/cookiecutter.json": json.dumps({"templates": {"up": {"path": "../other"}}}),
    "other/cookiecutter.json": '{"project_name": "escaped"}',
    "other/{{cookiecutter.project_name}}/z.txt": "z\n",
})

# ---- sam init: Jinja extensions and environment ------------------------------------------
case("init", "w3-jinja-extensions", INIT, {
    "tmpl/cookiecutter.json": json.dumps({
        "project_name": "My Fancy Project!",
        "slug": "{{ cookiecutter.project_name|slugify }}",
        "data": {"b": [1, 2], "a": "x"},
    }),
    "tmpl/{{cookiecutter.slug}}/out.txt": (
        "{{ cookiecutter.data|jsonify }}\n"
        "{{ cookiecutter.data|jsonify(2) }}\n"
        "{{ 'Ünïcode & Straße'|slugify }} {{ 'a b c d'|slugify(separator='_') }}\n"
        "{{ random_ascii_string(12)|length }} {{ random_ascii_string(5, punctuation=True)|length }}\n"
        "{{ uuid4()|length }}\n"
        "year={% now 'utc', '%Y' %} local={% now 'local', '%d' %}\n"
        "shift={% now 'utc' + 'days=1', '%H' %} {% now 'utc' - 'hours=2, minutes=30', '%M' %}\n"
        "default={% now 'utc' %}\n"
    ),
}, covers=["mode:jinja-extensions"], files=["my-fancy-project/out.txt"],
    normalize=[["year=\\d{4} local=\\d{2}", "year=<Y> local=<D>"],
               ["shift=\\d{2} \\d{2}", "shift=<H> <M>"],
               ["default=\\d{4}-\\d{2}-\\d{2}", "default=<DATE>"]],
    tree=[])
case("init", "w3-extensions-builtin-names", INIT, {
    "tmpl/cookiecutter.json": json.dumps({
        "project_name": "p",
        "_extensions": ["cookiecutter.extensions.SlugifyExtension", "jinja2.ext.loopcontrols", "jinja2.ext.do"],
    }),
    "tmpl/{{cookiecutter.project_name}}/out.txt": "{% for i in [1, 2, 3] %}{% if i == 3 %}{% break %}{% endif %}{{ i }}{% endfor %}\n",
}, covers=["mode:jinja-extensions"])
case("init", "w3-extensions-unknown-module", INIT, {
    "tmpl/cookiecutter.json": json.dumps({"project_name": "p", "_extensions": ["jinja2_time.TimeExtension"]}),
    "tmpl/{{cookiecutter.project_name}}/out.txt": "x\n",
}, covers=["mode:jinja-extensions", "error:unknown-extension"])
case("init", "w3-extensions-local-module", INIT, {
    "tmpl/cookiecutter.json": json.dumps({"project_name": "p", "_extensions": ["local_ext.Upper"]}),
    "tmpl/local_ext.py": (
        "from jinja2.ext import Extension\n\n"
        "class Upper(Extension):\n"
        "    def __init__(self, environment):\n"
        "        super().__init__(environment)\n"
        "        environment.filters['upper2'] = lambda s: s.upper()\n"
    ),
    "tmpl/{{cookiecutter.project_name}}/out.txt": "{{ 'x'|upper2 }}\n",
})
case("init", "w3-env-vars", INIT, {
    "tmpl/cookiecutter.json": json.dumps({
        "project_name": "p",
        "_jinja2_env_vars": {"trim_blocks": True, "lstrip_blocks": True},
    }),
    "tmpl/{{cookiecutter.project_name}}/out.txt": "start\n    {% if true %}\nkept\n    {% endif %}\nend\n",
}, covers=["mode:jinja-env-vars"])
case("init", "w3-env-vars-delimiters", INIT, {
    "tmpl/cookiecutter.json": json.dumps({
        "project_name": "p",
        "_jinja2_env_vars": {"variable_start_string": "[[", "variable_end_string": "]]"},
    }),
    "tmpl/[[cookiecutter.project_name]]/out.txt": "[[ cookiecutter.project_name ]] {{ literal }}\n",
}, covers=["mode:jinja-env-vars"])

# ---- sam init: Mercurial --------------------------------------------------------------------
FAKE_HG = (
    "#!/bin/sh\n"
    "# m2 fake Mercurial: `hg clone <file://dir>` copies the dir into the working directory.\n"
    "[ \"$1\" = clone ] || exit 2\n"
    "src=\"${2#file://}\"\n"
    "cp -R \"$src\" \"./$(basename \"$src\")\"\n"
)
HGREPO = {
    "bin/hg": (FAKE_HG, X),
    "hgrepo/cookiecutter.json": '{"project_name": "from-hg"}',
    "hgrepo/{{cookiecutter.project_name}}/README.md": README,
}
case("init", "w3-location-hg", ["init", "--location", "hg+file://<CASE>/hgrepo", "--no-input"], HGREPO,
     env={"PATH": "<CASE>/bin:<PATH>"}, covers=["mode:location-hg"])
case("init", "w3-location-hg-missing", ["init", "--location", "hg+file://<CASE>/hgrepo", "--no-input"],
     {k: v for k, v in HGREPO.items() if not k.startswith("bin/")},
     covers=["mode:location-hg", "error:vcs-missing"])

# ---- sam init: http zip URLs ------------------------------------------------------------------
inp = case("init", "w3-location-http-zip", ["init", "--location", "<FAKE>/m2-static<CASE>/tmpl.zip", "--no-input"], {
    "src/cookiecutter.json": '{"project_name": "from-http"}',
    "src/{{cookiecutter.project_name}}/README.md": README,
}, aws=True, covers=["mode:location-http"])
zip_dir(os.path.join(inp, "src"), os.path.join(inp, "tmpl.zip"), "tmpl")
case("init", "w3-location-http-zip-404", ["init", "--location", "<FAKE>/m2-static<CASE>/missing.zip", "--no-input"], {},
     aws=True, covers=["mode:location-http", "error:invalid-zip"])
inp = case("init", "w3-location-http-zip-plain", ["init", "--location", "<FAKE>/m2-static<CASE>/plain.zip", "--name", "out", "--no-input"], {
    "src/README.md": "not a cookiecutter template\n",
}, aws=True, covers=["mode:location-http"])
zip_dir(os.path.join(inp, "src"), os.path.join(inp, "plain.zip"), "plain")

# ---- sam init: cookiecutter.json decode errors --------------------------------------------
for name, body in [
    ("w3-cc-json-trailing-comma", '{"project_name": "p",}'),
    ("w3-cc-json-control-char", '{"project_name": "a\tb"}'),
    ("w3-cc-json-multiline", '{\n  "project_name": "p"\n  "x": 1\n}\n'),
    ("w3-cc-json-extra-data", '{"project_name": "p"}\n{}\n'),
    ("w3-cc-json-bad-escape", '{"project_name": "\\q"}'),
    ("w3-cc-json-bom", '﻿{"project_name": "p"}'),
    ("w3-cc-json-not-utf8", b'{"project_name": "\xff"}'),
    ("w3-cc-json-empty", ""),
]:
    case("init", name, INIT, {"tmpl/cookiecutter.json": body, "tmpl/{{cookiecutter.project_name}}/a.txt": "a\n"},
         covers=["error:cc-json"])

# ---- sam init: SAM CLI's bundled templates -------------------------------------------------
# The app-templates clone fails (every https remote points at a missing path), so upstream
# falls back to samcli/lib/init/templates; or the manifest lacks the runtime.
NO_CLONE = {
    "GIT_CONFIG_COUNT": "1",
    "GIT_CONFIG_KEY_0": "url.file:///nonexistent-m2-offline/.insteadOf",
    "GIT_CONFIG_VALUE_0": "https://",
}
for rt, dm, short in [
    ("python3.12", "pip", "python"), ("nodejs22.x", "npm", "nodejs"), ("ruby3.3", "bundler", "ruby"),
    ("dotnet8", "cli-package", "dotnet"), ("go1.x", "mod", "go"), ("java21", "maven", "java-maven"),
    ("java17", "gradle", "java-gradle"),
]:
    case("init", f"w3-bundled-{short}", ["init", "--name", "app", "--runtime", rt, "--dependency-manager", dm,
         "--app-template", "hello-world", "--no-interactive"], {}, env=NO_CLONE, covers=["mode:bundled-templates"])
case("init", "w3-bundled-not-in-manifest", ["init", "--name", "old", "--runtime", "python3.8", "--dependency-manager",
     "pip", "--app-template", "hello-world", "--no-interactive"], {}, app_templates_cache=True,
     covers=["mode:bundled-templates"])
case("init", "w3-bundled-image", ["init", "--name", "img", "--package-type", "Image", "--base-image",
     "amazon/python3.12-base", "--no-interactive"], {}, env=NO_CLONE, covers=["mode:bundled-templates"])
case("init", "w3-bundled-interactive", ["init"], {}, env=NO_CLONE, stdin="1\n1\ny\nN\nN\nN\nbundled-app\n",
     covers=["mode:bundled-templates"])
case("init", "w3-bundled-output-json", ["init", "--name", "app", "--runtime", "python3.12", "--dependency-manager", "pip",
     "--app-template", "hello-world", "--output", "json"], {}, env=NO_CLONE, covers=["mode:bundled-templates"])

# ---- sam init: the EventBridge schema template (fake Schemas API) ------------------------
EB_ARGS = ["init", "-r", "python3.12", "--app-template", "eventBridge-schema-app", "-n", "eb",
           "--no-tracing", "--no-application-insights", "--no-structured-logging"]


def eb_content(source, detail_type, root):
    return {"openapi": "3.0.0", "info": {"version": "1.0.0", "title": root},
            "paths": {}, "components": {"schemas": {
                "AWSEvent": {"type": "object", "x-amazon-events-source": source,
                             "x-amazon-events-detail-type": detail_type,
                             "properties": {"detail": {"$ref": f"#/components/schemas/{root}"}}},
                root: {"type": "object"}}}}


EC2 = "aws.ec2@EC2InstanceStateChangeNotification"
EC2_SCHEMA = {"Type": "OpenApi3",
              "Versions": {"1": eb_content("aws.ec2", "EC2 Instance State-change Notification", "EC2InstanceStateChangeNotification"),
                           "2": eb_content("aws.ec2", "EC2 Instance State-change Notification", "EC2InstanceStateChangeNotification")},
              "CodeBindings": {"Python36": {
                  "schema/aws/ec2/ec2instancestatechangenotification/__init__.py": "from .marshaller import Marshaller\n",
                  "schema/aws/ec2/ec2instancestatechangenotification/marshaller.py": "class Marshaller:\n    pass\n"}}}
EB = dict(aws=True, app_templates_cache=True, requests=True, covers=["mode:interactive-eventbridge-schema"],
          # botocore writes nextToken before limit in the query; the Rust SDK the other way.
          normalize=[["\\?nextToken=([^& ]+)&limit=(\\d+)", "?limit=${2}&nextToken=${1}"]])
case("init", "w3-eb-single", EB_ARGS, {}, stdin="\n",
     seed={"schemas": {"registries": {"aws.events": {"schemas": {EC2: EC2_SCHEMA}}}}}, **EB)
case("init", "w3-eb-pick-generate", EB_ARGS, {}, stdin="\n1\n3\n",
     seed={"schemas": {"registries": {
         "zeta": {"schemas": {}},
         "discovered-schemas": {"schemas": {
             "a.one": {"Type": "OpenApi3", "Versions": {"1": eb_content("a", "One", "One")}},
             "b.two": {"Type": "OpenApi3", "Versions": {"1": eb_content("b", "Two", "Two")}},
             "My-Custom@Event": {"Type": "OpenApi3", "Versions": {"3": {"openapi": "3.0.0", "components": {"schemas": {"Plain-Root": {"type": "object"}}}}, "10": {"openapi": "3.0.0", "components": {"schemas": {"Plain-Root": {"type": "object"}}}}}},
         }}}}}, **EB)
case("init", "w3-eb-paginate", EB_ARGS, {}, stdin="\nN\nP\nN\n12\n",
     seed={"schemas": {"registries": dict(
         [(f"reg-{i:02d}", {"schemas": {}}) for i in range(1, 12)]
         + [("reg-12", {"schemas": {EC2: EC2_SCHEMA}})])}}, **EB)
case("init", "w3-eb-bad-choice", EB_ARGS, {}, stdin="\n7\nx\n1\n",
     seed={"schemas": {"registries": {"r1": {"schemas": {EC2: EC2_SCHEMA}}, "r2": {"schemas": {}}}}}, **EB)
case("init", "w3-eb-no-registries", EB_ARGS, {}, stdin="\n", seed={"schemas": {"registries": {}}}, **EB)
case("init", "w3-eb-no-schemas", EB_ARGS, {}, stdin="\n", seed={"schemas": {"registries": {"empty": {"schemas": {}}}}}, **EB)
case("init", "w3-eb-no-profile", EB_ARGS, {}, stdin="n\n", **EB)
case("init", "w3-eb-profile", EB_ARGS, {"aws-config": "[profile m2]\nregion = eu-west-1\naws_access_key_id = M2PROFILEKEY\naws_secret_access_key = m2-profile-secret\n"},
     stdin="n\n1\neu-west-1\n", aws_config="aws-config", aws_access_keys=True, request_headers=True,
     seed={"schemas": {"registries": {"aws.events": {"schemas": {EC2: EC2_SCHEMA}}}}}, **EB)

# ---- sam pipeline init: the same cookiecutter features ------------------------------------
PIPE_ARGS = ["pipeline", "init"]
PIPE_STDIN = "2\ntmpl\ny\n"
pipe_cfg = open(PIPE_CONFIG).read()


def pipe(name, extra, cc=None, **kw):
    files = {
        ".aws-sam/pipeline/pipelineconfig.toml": pipe_cfg,
        "tmpl/cookiecutter.json": cc or json.dumps({"outputDir": "o", "c": ""}),
        "tmpl/metadata.json": '{"number_of_stages": 2}',
        "tmpl/questions.json": '{"questions": [{"key": "c", "question": "Sure?", "kind": "confirm"}]}',
    }
    files.update(extra)
    case("pipeline-init", name, PIPE_ARGS, files, stdin=PIPE_STDIN, **kw)


pipe("w3-hook-post-gen-sh", {
    "tmpl/hooks/post_gen_project.sh": ("#!/bin/sh\necho \"c={{ cookiecutter.c }}\" > hook.txt\n", X),
    "tmpl/{{cookiecutter.outputDir}}/c.txt": "{{ cookiecutter.c }}\n",
}, covers=["mode:hooks"])
pipe("w3-hook-fail", {
    "tmpl/hooks/pre_gen_project.sh": ("#!/bin/sh\nexit 4\n", X),
    "tmpl/{{cookiecutter.outputDir}}/c.txt": "{{ cookiecutter.c }}\n",
}, strip_tracebacks=True)
pipe("w3-hook-py", {
    "tmpl/hooks/post_gen_project.py": "open('py.txt', 'w').write('x')\n",
    "tmpl/{{cookiecutter.outputDir}}/c.txt": "{{ cookiecutter.c }}\n",
})
pipe("w3-jinja-extensions", {
    "tmpl/{{cookiecutter.outputDir}}/c.txt": "{{ 'Hello World'|slugify }} {{ {'k': cookiecutter.c}|jsonify }}\n",
}, covers=["mode:jinja-extensions"])
pipe("w3-nested-templates", {
    "tmpl/inner/cookiecutter.json": json.dumps({"outputDir": "o", "c": ""}),
    "tmpl/inner/{{cookiecutter.outputDir}}/inner.txt": "inner {{ cookiecutter.c }}\n",
}, cc=json.dumps({"outputDir": "o", "c": "", "templates": {"inner": {"path": "inner"}}}),
    covers=["mode:nested-template"])

print("generated")
