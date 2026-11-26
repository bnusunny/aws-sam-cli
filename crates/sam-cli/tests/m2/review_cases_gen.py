"""Writes the reviewer's M2 probe cases (review r6/cli-wave1) into tests/m2/cases.

    python3 crates/sam-cli/tests/m2/review_cases_gen.py
    SAM_UPSTREAM_DIR=... crates/sam-cli/tests/m2/oracle.sh   # record from Python sam 1.174.1
    make m2                                                 # compare sam-rs

They are part of the M2 case set. The M2 markers in an existing case.json (`gap`, `help`,
`divergence`, `covers`, `hand_recorded`) are kept when a case is regenerated.
"""

import json
import os
import shutil

HERE = os.path.dirname(os.path.abspath(__file__))
OUT = os.path.join(HERE, "cases")
MARKERS = ("gap", "help", "divergence", "sam_rs_expect", "covers", "hand_recorded")
BASE = os.path.join(HERE, "cases", "build", "python-hello", "input")

HELLO_TEMPLATE = open(os.path.join(BASE, "template.yaml")).read()
APP = open(os.path.join(BASE, "hello", "app.py")).read()


def case(cmd, name, spec, files=None, hello=True):
    d = os.path.join(OUT, cmd, name)
    inp = os.path.join(d, "input")
    os.makedirs(inp, exist_ok=True)
    if hello:
        os.makedirs(os.path.join(inp, "hello"), exist_ok=True)
        with open(os.path.join(inp, "hello", "app.py"), "w") as f:
            f.write(APP)
        open(os.path.join(inp, "hello", "requirements.txt"), "w").close()
        files = {"template.yaml": HELLO_TEMPLATE, **(files or {})}
    for rel, text in (files or {}).items():
        p = os.path.join(inp, rel)
        os.makedirs(os.path.dirname(p), exist_ok=True)
        if text is None:
            continue
        with open(p, "w") as f:
            f.write(text)
    spec_path = os.path.join(d, "case.json")
    if os.path.exists(spec_path):
        with open(spec_path) as f:
            old = json.load(f)
        spec.update({k: old[k] for k in MARKERS if k in old})
    with open(spec_path, "w") as f:
        json.dump(spec, f, indent=2)
        f.write("\n")


SAMCONFIG_MULTI = """version = 0.1
[default.global.parameters]
region = "us-west-2"
[default.validate.parameters]
template_file = "other.yaml"
[staging.validate.parameters]
template_file = "staging.yaml"
"""

LAYER_TEMPLATE = HELLO_TEMPLATE.replace(
    "      Architectures: [x86_64]\n",
    "      Architectures: [x86_64]\n      Layers: [!Ref DepsLayer]\n"
    "  DepsLayer:\n    Type: AWS::Serverless::LayerVersion\n    Properties:\n"
    "      ContentUri: layer/\n      CompatibleRuntimes: [python3.12]\n"
    "    Metadata:\n      BuildMethod: python3.12\n",
)

API_TEMPLATE = HELLO_TEMPLATE.replace(
    "Outputs:",
    "  Api:\n    Type: AWS::Serverless::Api\n    Properties:\n      StageName: prod\n"
    "      DefinitionUri: api/openapi.yaml\n"
    "  Sm:\n    Type: AWS::Serverless::StateMachine\n    Properties:\n"
    "      DefinitionUri: sfn/def.json\n"
    "Outputs:",
)

TWO_FN_TEMPLATE = HELLO_TEMPLATE.replace(
    "Outputs:",
    "  SecondFunction:\n    Type: AWS::Serverless::Function\n    Properties:\n"
    "      CodeUri: hello/\n      Handler: app.lambda_handler\n      Runtime: python3.12\n"
    "      Architectures: [x86_64]\n"
    "  InlineFunction:\n    Type: AWS::Serverless::Function\n    Properties:\n"
    "      InlineCode: \"def h(e, c): return 1\"\n      Handler: index.h\n      Runtime: python3.12\n"
    "Outputs:",
)

MANAGED_POLICY_TEMPLATE = HELLO_TEMPLATE.replace(
    "      Architectures: [x86_64]\n",
    "      Architectures: [x86_64]\n      Policies:\n        - AWSLambdaBasicExecutionRole\n"
    "        - AmazonS3ReadOnlyAccess\n",
)

BAD_PROP_TEMPLATE = HELLO_TEMPLATE.replace("      MemorySize: 512\n", "").replace(
    "      Architectures: [x86_64]\n", "      Architectures: [x86_64]\n      MemorySize: [1]\n"
)

DUP_TEMPLATE = HELLO_TEMPLATE.replace(
    "      Architectures: [x86_64]\n",
    "      Architectures: [x86_64]\n      Events:\n        Api:\n          Type: Api\n"
    "          Properties: {Path: /, Method: get}\n"
    "  HelloFunctionRole:\n    Type: AWS::SNS::Topic\n",
)

ATTR_TEMPLATE = HELLO_TEMPLATE.replace(
    "    Type: AWS::Serverless::Function\n",
    "    Type: AWS::Serverless::Function\n    DeletionPolicy: [x]\n",
    1,
)

LINT_BAD_TEMPLATE = HELLO_TEMPLATE.replace("Runtime: python3.12", "Runtime: python2.7")

EXISTING_STACK = "Resources:\n  B:\n    Type: AWS::SNS::Topic\n"


def main():
    shutil.rmtree(OUT, ignore_errors=True)
    # --- samconfig precedence / global flags -------------------------------------------
    case("validate", "cfg-default-env", {"args": ["validate"]},
         {"samconfig.toml": SAMCONFIG_MULTI, "other.yaml": HELLO_TEMPLATE.replace("hello world", "other")})
    case("validate", "cfg-cli-beats-config", {"args": ["validate", "-t", "template.yaml"]},
         {"samconfig.toml": SAMCONFIG_MULTI, "other.yaml": "bad: [\n"})
    case("validate", "cfg-env-beats-config",
         {"args": ["validate"], "env": {"SAM_TEMPLATE_FILE": "envt.yaml"}},
         {"samconfig.toml": SAMCONFIG_MULTI, "other.yaml": "bad: [\n", "envt.yaml": HELLO_TEMPLATE})
    case("validate", "cfg-cli-beats-env",
         {"args": ["validate", "-t", "template.yaml"], "env": {"SAM_TEMPLATE_FILE": "missing.yaml"}})
    case("validate", "cfg-config-env-staging", {"args": ["validate", "--config-env", "staging"]},
         {"samconfig.toml": SAMCONFIG_MULTI, "staging.yaml": HELLO_TEMPLATE})
    case("validate", "cfg-config-env-missing", {"args": ["validate", "--config-env", "nope"]},
         {"samconfig.toml": SAMCONFIG_MULTI})
    case("validate", "cfg-config-file", {"args": ["validate", "--config-file", "conf/custom.toml"]},
         {"conf/custom.toml": 'version = 0.1\n[default.validate.parameters]\ntemplate_file = "other.yaml"\n',
          "other.yaml": HELLO_TEMPLATE})
    case("validate", "cfg-config-file-missing", {"args": ["validate", "--config-file", "nope.toml"]})
    case("validate", "cfg-bad-toml", {"args": ["validate"]}, {"samconfig.toml": "version = [\n"})
    case("validate", "cfg-yaml-config", {"args": ["validate"]},
         {"samconfig.yaml": "version: 0.1\ndefault:\n  validate:\n    parameters:\n      template_file: other.yaml\n",
          "other.yaml": HELLO_TEMPLATE})
    case("validate", "debug-env-var", {"args": ["validate"], "env": {"SAM_DEBUG": "1"}, "ignore_stderr": True})
    case("validate", "debug-leaf", {"args": ["validate", "--debug"], "ignore_stderr": True})
    case("validate", "profile-missing", {"args": ["validate", "--profile", "nope"]})
    case("validate", "region-bogus", {"args": ["validate", "--region", "xx-nowhere-9"]})
    # --- help / version / root ---------------------------------------------------------
    for cmd in ["validate", "build", "deploy", "package", "delete"]:
        case(cmd, "help", {"args": [cmd, "--help"]}, hello=False)
    case("local-invoke", "help", {"args": ["local", "invoke", "--help"]}, hello=False)
    case("validate", "short-help", {"args": ["validate", "-h"]}, hello=False)
    case("root", "version", {"args": ["--version"]}, hello=False)
    case("root", "help", {"args": ["--help"]}, hello=False)
    case("root", "unknown-command", {"args": ["frobnicate"]}, hello=False)
    case("root", "no-args", {"args": []}, hello=False)
    # --- error paths: template -----------------------------------------------------------
    case("validate", "no-template-default", {"args": ["validate"]}, hello=False)
    case("validate", "yaml-syntax", {"args": ["validate"]}, {"template.yaml": "Resources: [\n"}, hello=False)
    case("validate", "not-a-mapping", {"args": ["validate"]}, {"template.yaml": "- a\n- b\n"}, hello=False)
    case("validate", "empty-template", {"args": ["validate"]}, {"template.yaml": ""}, hello=False)
    case("validate", "no-resources", {"args": ["validate"]},
         {"template.yaml": "Transform: AWS::Serverless-2016-10-31\n"}, hello=False)
    case("validate", "property-type", {"args": ["validate"]}, {"template.yaml": BAD_PROP_TEMPLATE})
    case("validate", "duplicate-logical-id", {"args": ["validate"]}, {"template.yaml": DUP_TEMPLATE})
    case("validate", "attribute-type", {"args": ["validate"]}, {"template.yaml": ATTR_TEMPLATE})
    case("validate", "managed-policy", {"args": ["validate"]}, {"template.yaml": MANAGED_POLICY_TEMPLATE})
    case("validate", "lint-findings", {"args": ["validate", "--lint"], "requires": ["cfn-lint"]},
         {"template.yaml": LINT_BAD_TEMPLATE})
    case("build", "no-template", {"args": ["build"]}, hello=False)
    case("build", "yaml-syntax", {"args": ["build"]}, {"template.yaml": "Resources: [\n"}, hello=False)
    case("local-invoke", "no-template", {"args": ["local", "invoke", "-e", "ev.json"]},
         {"ev.json": "{}"}, hello=False)
    case("local-invoke", "bad-overrides", {"args": ["local", "invoke", "--parameter-overrides", "="]})
    case("package", "missing-template", {"args": ["package", "--s3-bucket", "b", "-t", "nope.yaml"], "aws": True})
    case("deploy", "missing-template", {"args": ["deploy", "--stack-name", "s", "-t", "nope.yaml"], "aws": True})
    # --- build behaviour -----------------------------------------------------------------
    case("build", "layer-buildmethod",
         {"args": ["build"], "requires": ["python3.12"], "files": [".aws-sam/build/template.yaml"]},
         {"template.yaml": LAYER_TEMPLATE, "layer/requirements.txt": ""})
    case("build", "relative-paths-rebased",
         {"args": ["build"], "requires": ["python3.12"], "files": [".aws-sam/build/template.yaml"]},
         {"template.yaml": API_TEMPLATE,
          "api/openapi.yaml": "openapi: 3.0.1\ninfo: {title: t, version: '1'}\npaths: {}\n",
          "sfn/def.json": '{"StartAt": "A", "States": {"A": {"Type": "Pass", "End": true}}}'})
    case("build", "shared-codeuri-and-inline",
         {"args": ["build"], "requires": ["python3.12"],
          "files": [".aws-sam/build/template.yaml", ".aws-sam/build/SecondFunction/app.py"]},
         {"template.yaml": TWO_FN_TEMPLATE})
    case("build", "exclude",
         {"args": ["build", "--exclude", "SecondFunction"], "requires": ["python3.12"],
          "files": [".aws-sam/build/template.yaml"]},
         {"template.yaml": TWO_FN_TEMPLATE})
    case("build", "samconfig-overrides",
         {"args": ["build"], "requires": ["python3.12"], "files": [".aws-sam/build/template.yaml"]},
         {"samconfig.toml": 'version = 0.1\n[default.build.parameters]\nparameter_overrides = "Suffix=cfg"\nbuild_dir = "cfgout"\n'})
    case("build", "use-container", {"args": ["build", "--use-container"]})
    case("build", "cached", {"args": ["build", "--cached"], "requires": ["python3.12"]})
    case("build", "parallel", {"args": ["build", "--parallel"], "requires": ["python3.12"]})
    # --- deploy / package / delete -------------------------------------------------------
    case("deploy", "update-existing",
         {"args": ["deploy", "--stack-name", "m2-stack", "--s3-bucket", "m2-bucket",
                   "--capabilities", "CAPABILITY_IAM", "--no-progressbar"],
          "aws": True, "stacks": {"m2-stack": "deployed.yaml"}},
         {"deployed.yaml": EXISTING_STACK})
    case("deploy", "output-json",
         {"args": ["deploy", "--stack-name", "m2-stack", "--s3-bucket", "m2-bucket",
                   "--capabilities", "CAPABILITY_IAM", "--no-progressbar", "--output", "json"],
          "aws": True})
    case("deploy", "guided", {"args": ["deploy", "--guided"], "aws": True, "stdin": "\n\n\n\n\n\n\n\n\n\n\n\n"})
    case("deploy", "config-env-file",
         {"args": ["deploy", "--config-file", "c.toml", "--config-env", "stg"], "aws": True},
         {"c.toml": 'version = 0.1\n[stg.deploy.parameters]\nstack_name = "m2-stg"\ns3_bucket = "m2-bucket"\ncapabilities = "CAPABILITY_IAM"\nno_progressbar = true\n'})
    case("deploy", "bad-capability",
         {"args": ["deploy", "--stack-name", "s", "--s3-bucket", "b", "--capabilities", "NOPE", "--no-progressbar"],
          "aws": True})
    case("package", "profile-missing",
         {"args": ["package", "--s3-bucket", "m2-bucket", "--profile", "nope"], "aws": True})
    case("package", "region-flag",
         {"args": ["package", "--s3-bucket", "m2-bucket", "--region", "eu-west-1"], "aws": True})
    case("delete", "config-env",
         {"args": ["delete", "--config-env", "x", "--no-prompts"], "aws": True, "stacks": {"m2-x": "deployed.yaml"}},
         {"deployed.yaml": EXISTING_STACK,
          "samconfig.toml": 'version = 0.1\n[x.delete.parameters]\nstack_name = "m2-x"\n'})
    case("delete", "prompt-eof", {"args": ["delete"], "aws": True})
    # --- Language Extensions call sites (logic lives in crates/cfn-language-extensions) ---
    case("validate", "langext-foreach", {"args": ["validate"]}, {"template.yaml": FOREACH_TEMPLATE})
    case("validate", "langext-foreach-flag", {"args": ["validate", "--language-extensions"]},
         {"template.yaml": FOREACH_TEMPLATE})
    case("build", "langext-foreach-flag",
         {"args": ["build", "--language-extensions"], "requires": ["python3.12"],
          "files": [".aws-sam/build/template.yaml"]},
         {"template.yaml": FOREACH_TEMPLATE})


FOREACH_TEMPLATE = """AWSTemplateFormatVersion: '2010-09-09'
Transform:
  - AWS::LanguageExtensions
  - AWS::Serverless-2016-10-31
Resources:
  Fn::ForEach::Fns:
    - Name
    - [A, B]
    - ${Name}Function:
        Type: AWS::Serverless::Function
        Properties:
          CodeUri: hello/
          Handler: app.lambda_handler
          Runtime: python3.12
"""


if __name__ == "__main__":
    main()
