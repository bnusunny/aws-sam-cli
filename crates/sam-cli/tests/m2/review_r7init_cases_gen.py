"""Review probes for r7/cli-init (sam init / docs / pipeline init / pipeline bootstrap).

    python3 crates/sam-cli/tests/m2/review_r7init_cases_gen.py
    SAM_UPSTREAM_DIR=... crates/sam-cli/tests/m2/oracle.sh [FILTER]
    SAM_UPSTREAM_DIR=... target/debug/examples/m2 check [FILTER]

The cases live with the others in tests/m2/cases (fix r7/cli-init moved them there); the
M2 markers (gap / divergence / help) of the ones that still differ are in
review_r7init_markers.json and are applied here.

Every case is offline: app templates from the local snapshot, AWS only via the 127.0.0.1 fake.
"""

import json
import os
import shutil
import zipfile

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.join(HERE, "cases")
with open(os.path.join(HERE, "review_r7init_markers.json")) as _f:
    MARKERS = json.load(_f)
C = {"app_templates_cache": True}
N3 = "N\nN\nN\n"
QS = "1\n1\ny\n"  # quick start, Hello World, most popular runtime


def case(cmd, name, args, inputs=None, **kw):
    d = os.path.join(ROOT, cmd, name)
    if os.path.isdir(d):
        shutil.rmtree(d)
    inp = os.path.join(d, "input")
    os.makedirs(inp)
    open(os.path.join(inp, ".keep"), "w").close()
    for rel, body in (inputs or {}).items():
        p = os.path.join(inp, rel)
        os.makedirs(os.path.dirname(p), exist_ok=True)
        mode = "wb" if isinstance(body, bytes) else "w"
        with open(p, mode, newline="" if mode == "w" else None) as f:
            f.write(body)
    spec = {"args": args}
    spec.update(kw)
    spec.update(MARKERS.get(f"{cmd}/{name}", {}))
    with open(os.path.join(d, "case.json"), "w") as f:
        json.dump(spec, f, indent=2)
        f.write("\n")
    return inp


def init(name, args, inputs=None, **kw):
    return case("init", name, ["init"] + args, inputs, **kw)


def cc_template(prefix, extra_files=None, ctx=None):
    files = {
        f"{prefix}/cookiecutter.json": json.dumps(ctx or {"project_name": "proj"}) + "\n",
        f"{prefix}/{{{{cookiecutter.project_name}}}}/README.md": "Hello {{ cookiecutter.project_name }}\n",
    }
    files.update(extra_files or {})
    return files


def make_zip(path, entries):
    """entries: list of (arcname, bytes-or-None-for-dir)."""
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with zipfile.ZipFile(path, "w") as z:
        for name, body in entries:
            zi = zipfile.ZipInfo(name)
            if body is None:
                zi.external_attr = 0o40755 << 16
                z.writestr(zi, b"")
            else:
                zi.external_attr = 0o100644 << 16
                z.writestr(zi, body)


# ------------------------------------------------------------------ 1. interactive init
init("i-eof-source", [], stdin="", **C)
init("i-eof-usecase", [], stdin="1\n", **C)
init("i-eof-runtime", [], stdin="1\n1\nN\n", **C)
init("i-eof-pkgtype", [], stdin="1\n1\nN\n9\n", **C)
init("i-eof-depmgr", [], stdin="1\n1\nN\n9\n1\n", **C)
init("i-eof-starter", ["-r", "dotnet8", "--package-type", "Zip"], stdin="1\n", **C)
init("i-eof-xray", [], stdin=QS, **C)
init("i-eof-insights", [], stdin=QS + "N\n", **C)
init("i-eof-logging", [], stdin=QS + "N\nN\n", **C)
init("i-eof-name", [], stdin=QS + N3, **C)
init("i-invalid-runtime", [], stdin="1\n1\nN\n0\n999\nabc\n\n 9 \n9\n1\n2\n" + N3 + "jv\n", tree=["jv"], **C)
init("i-invalid-source", [], stdin="0\n3\nx\n\n1\n1\ny\n" + N3 + "a\n", tree=["a"], **C)
init("i-yn-garbage", [], stdin=QS + "maybe\n\nYES\nnO\nproj\n", files=["proj/template.yaml"], **C)
init("i-popular-default-no", [], stdin="1\n1\n\n", **C)
init("i-name-default", [], stdin=QS + N3 + "\n", tree=["sam-app"], **C)
init("i-name-spaces", [], stdin=QS + N3 + "  my app  \n", tree=["."], **C)
init("i-pkg-image-only", ["--package-type", "Image"], stdin="1\n5\n1\n" + N3 + "img\n", tree=["."], **C)
init("i-depmgr-only", ["-d", "npm"], stdin="1\n1\n1\n" + N3 + "nd\n", tree=["."], **C)
init("i-apptemplate-only", ["--app-template", "hello-world"], stdin="1\ny\n" + N3 + "hw\n", tree=["."], **C)
init("i-name-only", ["-n", "given"], stdin=QS + N3, tree=["given"], **C)
init("i-arch-arm64", ["-a", "arm64"], stdin=QS + N3 + "arm\n", files=["arm/template.yaml"], **C)
init("i-tracing-flag", ["--tracing"], stdin=QS + "N\nN\ntr\n", files=["tr/template.yaml"], **C)
init("i-no-tracing-insights", ["--no-tracing", "--application-insights"], stdin=QS + "y\nai\n",
     files=["ai/template.yaml"], **C)
init("i-image-choice", [], stdin="1\n1\nN\n5\n2\n" + N3 + "img\n", tree=["img"], **C)
init("i-starter-invalid", ["-r", "dotnet8", "--package-type", "Zip"], stdin="1\n9\n0\nz\n1\n" + N3 + "dn\n",
     tree=["dn"], **C)
init("i-custom-zip", [], cc_template("t") and None, stdin="2\ntmpl.zip\nzz\n", tree=["."])
init("i-custom-missing", [], stdin="2\nnope-dir\n")
init("i-runtime-incompatible-depmgr", ["-r", "python3.12", "-d", "npm"], stdin="1\n", **C)
init("i-unknown-runtime", ["-r", "cobol1"], stdin="1\n", **C)

# ------------------------------------------------------------------ 2. non-interactive errors
PY = ["--no-interactive", "-r", "python3.12", "-d", "pip", "--app-template", "hello-world"]
init("ni-missing-runtime", ["--no-interactive", "-d", "pip", "--app-template", "hello-world", "-n", "x"], **C)
init("ni-missing-name", ["--no-interactive", "-r", "python3.12", "-d", "pip", "--app-template", "hello-world"], **C)
init("ni-missing-apptemplate", ["--no-interactive", "-r", "python3.12", "-d", "pip", "-n", "x"], **C)
init("ni-incompatible-depmgr", ["--no-interactive", "-r", "python3.12", "-d", "npm", "--app-template", "hello-world",
                                "-n", "x"], **C)
init("ni-base-image-zip", ["--no-interactive", "--package-type", "Zip", "--base-image", "amazon/python3.12-base",
                           "-d", "pip", "--app-template", "hello-world", "-n", "x"], **C)
init("ni-image-no-base", ["--no-interactive", "--package-type", "Image", "-n", "x"], **C)
init("ni-output-dir-file", PY + ["-n", "x", "-o", "afile"], {"afile": "f\n"}, tree=["."], **C)
init("ni-name-dotdot", PY + ["-n", "../x", "-o", "out/sub"], tree=["out"], **C)
init("ni-name-slash", PY + ["-n", "a/b"], tree=["a"], **C)
init("ni-name-abs", PY + ["-n", "/m2-review-abs-name"], **C)
for i, ec in enumerate(['[]', '"str"', '{"project_name": 1}', '', 'null', '{"a": {"b": [1, 2]}}', "{'a': 1}"]):
    init(f"ni-extra-context-{i}", PY + ["-n", "x", "--extra-context", ec], tree=["x"], **C)

# --location (zip / hooks)
init("loc-zip-missing", ["--location", "nope.zip", "--no-input"])
init("loc-zip-corrupt", ["--location", "bad.zip", "--no-input"], {"bad.zip": b"PK\x03\x04garbage-not-a-zip"})
init("loc-zip-empty-file", ["--location", "empty.zip", "--no-input"], {"empty.zip": b""})
zt = init("loc-zip-traversal", ["--location", "../evil.zip", "--no-input", "-o", "out/a/b"], tree=["."],
          files=["../home/evil.txt", "../home/.cookiecutters/evil.txt", "../evil.txt", "out/evil.txt", "out/a/evil.txt"])
# zip placed in the case dir; referenced as ../evil.zip? No: the case cwd is <ROOT>/case, keep it local.
os.remove(os.path.join(zt, ".keep"))
with open(os.path.join(ROOT, "init", "loc-zip-traversal", "case.json")) as f:
    spec = json.load(f)
spec["args"] = ["init", "--location", "evil.zip", "--no-input", "-o", "out/a/b"]
with open(os.path.join(ROOT, "init", "loc-zip-traversal", "case.json"), "w") as f:
    json.dump(spec, f, indent=2)
    f.write("\n")
make_zip(os.path.join(zt, "evil.zip"), [
    ("ztmpl/", None),
    ("ztmpl/cookiecutter.json", b'{"project_name": "proj"}\n'),
    ("ztmpl/{{cookiecutter.project_name}}/", None),
    ("ztmpl/{{cookiecutter.project_name}}/README.md", b"hi\n"),
    ("ztmpl/../../evil.txt", b"evil-dotdot\n"),
    ("ztmpl/../../../../evil.txt", b"evil-deep\n"),
])
za = init("loc-zip-absolute", ["--location", "abs.zip", "--no-input", "-o", "out"], tree=["."])
make_zip(os.path.join(za, "abs.zip"), [
    ("ztmpl/", None),
    ("ztmpl/cookiecutter.json", b'{"project_name": "proj"}\n'),
    ("ztmpl/{{cookiecutter.project_name}}/", None),
    ("ztmpl/{{cookiecutter.project_name}}/README.md", b"hi\n"),
    ("/m2-review-abs-evil.txt", b"evil-abs\n"),
])
zr = init("loc-zip-no-topdir", ["--location", "flat.zip", "--no-input"], tree=["."])
make_zip(os.path.join(zr, "flat.zip"), [("cookiecutter.json", b'{"project_name": "p"}\n'), ("x.txt", b"x\n")])
zp = init("loc-zip-plain-name", ["--location", "plain.zip", "--no-input", "-n", "pz"], tree=["."])
make_zip(os.path.join(zp, "plain.zip"), [("top/", None), ("top/a.txt", b"a {{ x }}\n")])
HOOK = ("import os\nopen(os.path.join(os.environ.get('M2_HOOK_DIR', '.'), 'hook-ran.txt'), 'w')"
        ".write('ran in ' + os.path.basename(os.getcwd()))\n")
init("loc-hook-pre-gen", ["--location", "tmpl", "--no-input"],
     cc_template("tmpl", {"tmpl/hooks/pre_gen_project.py": HOOK}), env={"M2_HOOK_DIR": "<CASE>"}, tree=["."])
init("loc-hook-post-gen-sh", ["--location", "tmpl", "--no-input"],
     cc_template("tmpl", {"tmpl/hooks/post_gen_project.sh": "#!/bin/sh\necho hook > \"$M2_HOOK_DIR/sh-hook-ran.txt\"\n"}),
     env={"M2_HOOK_DIR": "<CASE>"}, tree=["."])
init("loc-cc-bad-json", ["--location", "tmpl", "--no-input"], {"tmpl/cookiecutter.json": "{bad", "tmpl/{{cookiecutter.x}}/a": "a"})
init("loc-cc-name-traversal", ["--location", "tmpl", "--no-input", "-o", "out/sub"],
     cc_template("tmpl", ctx={"project_name": "../escaped"}), tree=["out"])
init("loc-cc-file-traversal", ["--location", "tmpl", "--no-input", "-o", "out/sub"],
     cc_template("tmpl", {"tmpl/{{cookiecutter.project_name}}/{{cookiecutter.f}}": "esc\n"},
                 ctx={"project_name": "proj", "f": "../../esc.txt"}), tree=["out"])

# ------------------------------------------------------------------ 3. toggles on user templates
T = {
    "comments": "# head comment\nAWSTemplateFormatVersion: '2010-09-09'  # inline\nTransform: AWS::Serverless-2016-10-31\n"
                "# before resources\nResources:\n  # before fn\n  Fn:  # fn comment\n    Type: AWS::Serverless::Function\n"
                "    Properties:\n      # props\n      Runtime: python3.12  # rt\n      Handler: app.handler\n"
                "      CodeUri: src/\n# trailing comment\n",
    "flow": "Transform: AWS::Serverless-2016-10-31\nResources: {Fn: {Type: AWS::Serverless::Function, "
            "Properties: {Runtime: python3.12, Handler: a.h, CodeUri: ./, Events: {E: {Type: Api, Properties: {Path: /, Method: get}}}}}}\n",
    "quoted-keys": "\"Transform\": 'AWS::Serverless-2016-10-31'\n\"Resources\":\n  'Fn':\n    \"Type\": \"AWS::Serverless::Function\"\n"
                   "    Properties: {\"Runtime\": 'python3.12', Handler: \"a.h\"}\n",
    "globals-function-empty": "Transform: AWS::Serverless-2016-10-31\nGlobals:\n  Function: {}\nResources:\n  Fn:\n"
                              "    Type: AWS::Serverless::Function\n    Properties:\n      Runtime: python3.12\n      Handler: a.h\n",
    "globals-tracing-set": "Transform: AWS::Serverless-2016-10-31\nGlobals:\n  Function:\n    Tracing: PassThrough\n"
                           "    Timeout: 3\n    LoggingConfig:\n      LogFormat: Text\n  Api:\n    TracingEnabled: false\n"
                           "Resources:\n  Fn:\n    Type: AWS::Serverless::Function\n    Properties:\n      Runtime: python3.12\n      Handler: a.h\n",
    "globals-null": "Transform: AWS::Serverless-2016-10-31\nGlobals:\nResources:\n  Fn:\n    Type: AWS::Serverless::Function\n"
                    "    Properties:\n      Runtime: python3.12\n      Handler: a.h\n",
    "multi-functions": "Transform: AWS::Serverless-2016-10-31\nResources:\n" + "".join(
        f"  F{i}:\n    Type: AWS::Serverless::Function\n    Properties:\n      Runtime: nodejs22.x\n      Handler: i.h\n"
        for i in range(3)) + "  B:\n    Type: AWS::S3::Bucket\nOutputs:\n  O:\n    Value: !Ref F0\n",
    "crlf": "Transform: AWS::Serverless-2016-10-31\r\nResources:\r\n  Fn:\r\n    Type: AWS::Serverless::Function\r\n"
            "    Properties:\r\n      Runtime: python3.12\r\n      Handler: a.h\r\n",
    "tabs": "Transform: AWS::Serverless-2016-10-31\nDescription: \"a\\tb\"\nResources:\n  Fn:\t# tab comment\n"
            "    Type: AWS::Serverless::Function\n    Properties:\n      Runtime: python3.12\n      Handler: a.h\n",
    "unicode": "Transform: AWS::Serverless-2016-10-31\nDescription: Ünïcödé — 日本語 🚀\nResources:\n  Fn:\n"
               "    Type: AWS::Serverless::Function\n    Properties:\n      Description: \"caf\\u00e9\"\n      Runtime: python3.12\n      Handler: a.h\n",
    "no-resources": "AWSTemplateFormatVersion: '2010-09-09'\nDescription: nothing\n",
    "empty": "",
    "invalid": "Resources:\n  Fn: [unclosed\n    Type: x\n",
    "block-scalars": "Transform: AWS::Serverless-2016-10-31\nDescription: |\n  line one\n  line two\nMetadata:\n  K: >-\n"
                     "    folded\n    text\nResources:\n  Fn:\n    Type: AWS::Serverless::Function\n    Properties:\n"
                     "      InlineCode: |\n        def h(e, c):\n            return 1\n      Runtime: python3.12\n      Handler: index.h\n",
    "doc-markers": "---\nTransform: AWS::Serverless-2016-10-31\nResources:\n  Fn:\n    Type: AWS::Serverless::Function\n"
                   "    Properties:\n      Runtime: python3.12\n      Handler: a.h\n...\n",
    "long-lines": "Transform: AWS::Serverless-2016-10-31\nDescription: " + " ".join(["word"] * 40) + "\nResources:\n  Fn:\n"
                  "    Type: AWS::Serverless::Function\n    Properties:\n      Runtime: python3.12\n      Handler: a.h\n"
                  "      Policies:\n      - Statement:\n        - Effect: Allow\n          Action: '*'\n          Resource: "
                  "arn:aws:s3:::" + "x" * 120 + "\n",
    "intrinsics": "Transform: AWS::Serverless-2016-10-31\nParameters:\n  P: {Type: String, Default: ''}\nConditions:\n"
                  "  C: !Equals [!Ref P, '']\nResources:\n  Fn:\n    Type: AWS::Serverless::Function\n    Condition: C\n"
                  "    Properties:\n      Runtime: python3.12\n      Handler: a.h\n      Environment:\n        Variables:\n"
                  "          A: !Sub '${AWS::Region}-x'\n          B: !GetAtt Q.Arn\n          N: 012\n          Y: yes\n"
                  "          E: ''\n          T: ~\n",
    "sequence-indent": "Transform: AWS::Serverless-2016-10-31\nResources:\n  Fn:\n    Type: AWS::Serverless::Function\n"
                       "    Properties:\n      Runtime: python3.12\n      Handler: a.h\n      Layers:\n        - arn:a\n        - arn:b\n"
                       "      Architectures:\n      - x86_64\n",
    "list-top": "- a\n- b\n",
    "scalar-top": "just a string\n",
    "globals-list": "Transform: AWS::Serverless-2016-10-31\nGlobals: [1, 2]\nResources:\n  Fn:\n    Type: AWS::Serverless::Function\n"
                    "    Properties:\n      Runtime: python3.12\n      Handler: a.h\n",
}
ALL3 = ["--tracing", "--application-insights", "--structured-logging"]
# A non-cookiecutter zip is copied verbatim to <name>/ (a plain dir is refused upstream).
def tzip(inp, body):
    make_zip(os.path.join(inp, "t.zip"), [("top/", None), ("top/template.yaml", body.encode())])


for tname, body in T.items():
    tzip(init(f"tg-{tname}", ["--location", "t.zip", "--no-input", "-n", "app"] + ALL3,
              files=["app/template.yaml"], tree=["app"]), body)
for tname in ["comments", "globals-function-empty", "globals-tracing-set", "crlf", "no-resources", "flow",
              "unicode", "long-lines", "intrinsics"]:
    for tog in ALL3:
        tzip(init(f"tg1-{tname}{tog}", ["--location", "t.zip", "--no-input", "-n", "app", tog],
                  files=["app/template.yaml"]), T[tname])

# ------------------------------------------------------------------ 4. pipeline init
ACCOUNT = "123456789012"
TWO = f'''version = 0.1

[default.pipeline_bootstrap.parameters]
pipeline_user = "arn:aws:iam::{ACCOUNT}:user/my-user"
permissions_provider = "AWS IAM"

[dev.pipeline_bootstrap.parameters]
pipeline_execution_role = "arn:aws:iam::{ACCOUNT}:role/e"
cloudformation_execution_role = "arn:aws:iam::{ACCOUNT}:role/c"
artifacts_bucket = "b1"
image_repository = ""
region = "us-east-1"

[prod.pipeline_bootstrap.parameters]
pipeline_execution_role = "arn:aws:iam::{ACCOUNT}:role/pe"
cloudformation_execution_role = "arn:aws:iam::{ACCOUNT}:role/pc"
artifacts_bucket = "b2"
image_repository = ""
region = "eu-west-1"
'''
CFG = {".aws-sam/pipeline/pipelineconfig.toml": TWO}
JENKINS = "cred-id\n\n\n1\n\nprod\nprod-app\n"


def pinit(name, stdin, inputs=None, **kw):
    kw.setdefault("tree", ["."])
    return case("pipeline-init", name, ["pipeline", "init"], {**CFG, **(inputs or {})}, stdin=stdin, **kw)


pinit("bad-choice-nonnum", "x\n0\n\n1\n9\nfoo\n1\n" + JENKINS)
pinit("eof-at-stage", "1\n1\ncred-id\n\n\n")
pinit("eof-at-second-stage", "1\n1\ncred-id\n\n\n1\n\n")
pinit("eof-at-provider", "1\n")
pinit("stage-by-bad-name", "1\n1\ncred-id\n\n\nnope\n\nprod\nprod-app\n")
pinit("required-empty-reprompt", "1\n1\n\n\ncred-id\n\n\n1\n\nprod\nprod-app\n")
pinit("override-garbage-eof", "1\n1\n" + JENKINS + "maybe\n", {"Jenkinsfile": "old\n"})
CT = {
    "tmpl/cookiecutter.json": '{"outputDir": "out", "fname": "f.txt", "dname": "d"}\n',
    "tmpl/metadata.json": '{"number_of_stages": 2}\n',
    "tmpl/questions.json": json.dumps({"questions": [
        {"key": "fname", "question": "File name?", "default": "f.txt"},
        {"key": "dname", "question": "Dir name?", "default": "d"},
    ]}) + "\n",
    "tmpl/{{cookiecutter.outputDir}}/{{cookiecutter.dname}}/{{cookiecutter.fname}}": "x {{ cookiecutter.fname }}\n",
    "tmp/.keep": "",
}
pinit("custom-traversal-file", "2\ntmpl\n../../../escaped.txt\n\n", CT, env={"TMPDIR": "<CASE>/tmp"})
pinit("custom-traversal-dir", "2\ntmpl\n\n../../../escdir\n", CT, env={"TMPDIR": "<CASE>/tmp"})
pinit("custom-abs-file", "2\ntmpl\n/m2-review-abs-pipeline.txt\n\n", CT, env={"TMPDIR": "<CASE>/tmp"})
pinit("custom-no-questions", "2\ntmpl\n", {"tmpl/cookiecutter.json": "{}\n", "tmpl/a.txt": "a\n"})
pinit("custom-bad-questions", "2\ntmpl\n", {"tmpl/cookiecutter.json": "{}\n", "tmpl/questions.json": "{bad\n"})
pinit("custom-questions-no-key", "2\ntmpl\n", {"tmpl/cookiecutter.json": "{}\n",
                                               "tmpl/questions.json": '{"questions": [{"question": "q?"}]}\n'})
pinit("custom-choice-question", "2\ntmpl\n5\nx\n2\n", {"tmpl/metadata.json": '{"number_of_stages": 2}\n',
    "tmpl/cookiecutter.json": '{"outputDir": "o", "c": ""}\n',
    "tmpl/questions.json": json.dumps({"questions": [
        {"key": "c", "question": "Pick", "kind": "choice", "options": ["a", "b"]}]}) + "\n",
    "tmpl/{{cookiecutter.outputDir}}/c.txt": "{{ cookiecutter.c }}\n"})
pinit("custom-confirm-question", "2\ntmpl\nmaybe\ny\n", {"tmpl/metadata.json": '{"number_of_stages": 2}\n',
    "tmpl/cookiecutter.json": '{"outputDir": "o", "c": ""}\n',
    "tmpl/questions.json": json.dumps({"questions": [
        {"key": "c", "question": "Sure?", "kind": "confirm"}]}) + "\n",
    "tmpl/{{cookiecutter.outputDir}}/c.txt": "{{ cookiecutter.c }}\n"})

# ------------------------------------------------------------------ 5. pipeline bootstrap
AWS_CONFIG = "[profile m2]\nregion = eu-west-1\naws_access_key_id = M2PROFILEKEY\naws_secret_access_key = m2-profile-secret\n"
PB = ".aws-sam/pipeline/pipelineconfig.toml"


def boot(name, args, **kw):
    kw.setdefault("files", [PB])
    inputs = kw.pop("inputs", None)
    return case("pipeline-bootstrap", name, ["pipeline", "bootstrap"] + args, inputs, aws=True, **kw)


NI = ["--no-interactive"]
boot("debug-create", NI + ["--stage", "dev", "--no-confirm-changeset", "--debug"])
boot("create-summary", NI + ["--stage", "dev", "--no-confirm-changeset"])
IAM = "dev\n1\n\n1\n\n\n\n\nn\n\ny\n"
for i, cut in enumerate([1, 2, 3, 4, 5, 9, 10, 11]):
    boot(f"i-eof-{i}", [], stdin="".join(l + "\n" for l in IAM.split("\n")[:cut]))
boot("i-invalid-choices", [], stdin="dev\n7\nx\n1\n\n9\n1\n\n\n\n\nmaybe\nn\n\ny\n")
boot("oidc-bad-url", NI + ["--stage", "dev", "--permissions-provider", "oidc", "--cicd-provider", "github-actions",
                           "--oidc-provider-url", "not-a-url", "--oidc-client-id", "c", "--github-org", "o",
                           "--github-repo", "r", "--deployment-branch", "main", "--no-confirm-changeset"])
boot("oidc-http-url", NI + ["--stage", "dev", "--permissions-provider", "oidc", "--cicd-provider", "github-actions",
                            "--oidc-provider-url", "http://127.0.0.1:9/x", "--oidc-client-id", "c", "--github-org", "o",
                            "--github-repo", "r", "--deployment-branch", "main", "--no-confirm-changeset"])
boot("profile-missing-with-config", NI + ["--stage", "dev", "--profile", "nope"], inputs={"aws-config": AWS_CONFIG},
     aws_config="aws-config")
boot("profile-missing-interactive", ["--profile", "nope"], stdin="dev\n", inputs={"aws-config": AWS_CONFIG},
     aws_config="aws-config")
boot("region-samconfig", [], inputs={"samconfig.toml": 'version = 0.1\n[default.pipeline_bootstrap.parameters]\n'
                                     'interactive = false\nstage = "s"\nconfirm_changeset = false\nregion = "ap-south-1"\n'})
boot("region-global-samconfig", NI + ["--stage", "g", "--no-confirm-changeset"],
     inputs={"samconfig.toml": 'version = 0.1\n[default.global.parameters]\nregion = "eu-north-1"\n'})
boot("empty-stage", NI + ["--stage", "", "--no-confirm-changeset"])
boot("stage-weird", NI + ["--stage", "a b/c", "--no-confirm-changeset"])

# ------------------------------------------------------------------ 6. docs
BR = {"browser.sh": "#!/bin/sh\necho \"BROWSER $*\"\n"}
for name, a in [("three-levels", ["local", "invoke", "extra"]), ("sub-help", ["build", "--help"]),
                ("pipeline-init", ["pipeline", "init"]), ("empty-arg", [""]), ("double-dash", ["--", "build"])]:
    inp = case("docs", name, ["docs"] + a, BR, env={"BROWSER": "<CASE>/browser.sh"})
    os.chmod(os.path.join(inp, "browser.sh"), 0o755)

# fixups: the interactive custom zip case needs its zip
zi = os.path.join(ROOT, "init", "i-custom-zip", "input")
make_zip(os.path.join(zi, "tmpl.zip"), [
    ("ztmpl/", None),
    ("ztmpl/cookiecutter.json", b'{"project_name": "proj"}\n'),
    ("ztmpl/{{cookiecutter.project_name}}/", None),
    ("ztmpl/{{cookiecutter.project_name}}/README.md", b"Hello {{ cookiecutter.project_name }}\n"),
])
# The plain-dir hook case needs an exec bit on the sh hook.
p = os.path.join(ROOT, "init", "loc-hook-post-gen-sh", "input", "tmpl", "hooks", "post_gen_project.sh")
os.chmod(p, 0o755)
print("written under", ROOT)
