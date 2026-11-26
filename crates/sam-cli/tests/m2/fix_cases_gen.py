"""Writes the M2 cases added by the r6/cli-wave1 review fixes into tests/m2/cases:
--profile (missing and selected), --region, samconfig and STS AccountId cases for the six
ported commands.

    python3 crates/sam-cli/tests/m2/fix_cases_gen.py
    SAM_UPSTREAM_DIR=... crates/sam-cli/tests/m2/oracle.sh   # record from Python sam 1.174.1

Profiles come only from the case's own `aws-config` file: the harness points
AWS_CONFIG_FILE at it (in-process, for the child only) on both sides. Its keys are static
dummies; every AWS call of an `aws` case goes to the 127.0.0.1 fake, which records the
access key id that signed each request (`aws_access_keys`), so a case shows whose
credentials were used. M2 markers already in a case.json are kept.
"""

import json
import os
import shutil

HERE = os.path.dirname(os.path.abspath(__file__))
CASES = os.path.join(HERE, "cases")
HELLO = os.path.join(CASES, "build", "python-hello", "input")
DEPLOYED = os.path.join(CASES, "delete", "no-prompts", "input", "deployed.yaml")
MARKERS = ("gap", "help", "divergence", "sam_rs_expect", "covers", "hand_recorded")

# Dummy, static, test-only profile (never real credentials).
AWS_CONFIG = """[profile m2]
region = eu-west-1
aws_access_key_id = M2PROFILEKEY
aws_secret_access_key = m2-profile-secret
"""


def case(cmd, name, spec, files=None, hello=True, deployed=False):
    d = os.path.join(CASES, cmd, name)
    inp = os.path.join(d, "input")
    if os.path.isdir(inp):
        shutil.rmtree(inp)
    os.makedirs(inp)
    if hello:
        shutil.copytree(HELLO, inp, dirs_exist_ok=True)
    if deployed:
        shutil.copy(DEPLOYED, os.path.join(inp, "deployed.yaml"))
    for rel, text in (files or {}).items():
        p = os.path.join(inp, rel)
        os.makedirs(os.path.dirname(p), exist_ok=True)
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


def profile_selected(cmd, args, **kw):
    spec = {"args": args, "aws": True, "aws_config": "aws-config", "aws_access_keys": True}
    spec.update(kw.pop("spec", {}))
    files = {"aws-config": AWS_CONFIG}
    files.update(kw.pop("files", {}))
    case(cmd, "profile-selected", spec, files=files, **kw)


def main():
    py = ["python3.12"]
    # build
    case("build", "region-flag", {"args": ["build", "--region", "eu-west-1"], "requires": py,
                                  "files": [".aws-sam/build/template.yaml"]})
    case("build", "profile-missing", {"args": ["build", "--profile", "nope"]})
    # local invoke: STS through the fake (resolved / failing), samconfig, profile, region
    li = ["local", "invoke", "Nope", "--skip-pull-image"]
    case("local-invoke", "sts-resolved", {"args": li, "aws": True})
    case("local-invoke", "sts-failed", {"args": li, "aws": True, "sts_fails": True})
    case("local-invoke", "profile-missing", {"args": li + ["--profile", "nope"]})
    case("local-invoke", "region-flag", {"args": li + ["--region", "eu-west-1"], "aws": True})
    case("local-invoke", "samconfig", {"args": ["local", "invoke", "HelloFunction"]},
         files={"samconfig.toml": 'version = 0.1\n[default.local_invoke.parameters]\nevent = "nope.json"\n'})
    profile_selected("local-invoke", li + ["--profile", "m2"])
    # package
    profile_selected("package", ["package", "--s3-bucket", "m2-bucket", "--profile", "m2"])
    case("package", "samconfig", {"args": ["package"], "aws": True},
         files={"samconfig.toml": 'version = 0.1\n[default.package.parameters]\ns3_bucket = "m2-bucket"\ns3_prefix = "cfg"\n'})
    # deploy
    dep = ["deploy", "--stack-name", "m2-stack", "--s3-bucket", "m2-bucket",
           "--capabilities", "CAPABILITY_IAM", "--no-progressbar"]
    case("deploy", "profile-missing", {"args": dep + ["--profile", "nope"], "aws": True})
    profile_selected("deploy", dep + ["--profile", "m2"])
    case("deploy", "region-flag", {"args": dep + ["--region", "eu-west-1"], "aws": True})
    # delete
    case("delete", "deploy-section", {"args": ["delete", "--no-prompts"], "aws": True,
                                      "stacks": {"m2-stack": "deployed.yaml"}},
         hello=False, deployed=True,
         files={"samconfig.toml": 'version = 0.1\n[default.deploy.parameters]\nstack_name = "m2-stack"\n'})
    dl = ["delete", "--stack-name", "m2-stack", "--no-prompts"]
    case("delete", "profile-missing", {"args": dl + ["--profile", "nope"], "aws": True,
                                       "stacks": {"m2-stack": "deployed.yaml"}},
         hello=False, deployed=True)
    profile_selected("delete", dl + ["--profile", "m2"], hello=False, deployed=True,
                     spec={"stacks": {"m2-stack": "deployed.yaml"}})
    case("delete", "region-flag", {"args": dl + ["--region", "eu-west-1"], "aws": True,
                                   "stacks": {"m2-stack": "deployed.yaml"}},
         hello=False, deployed=True)


if __name__ == "__main__":
    main()
