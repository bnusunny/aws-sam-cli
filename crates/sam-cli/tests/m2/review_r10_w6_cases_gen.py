#!/usr/bin/env python3
"""Reviewer probe cases for r10/W6 (sam sync code flows / --watch).

Writes crates/sam-cli/tests/m2/review-r10-w6/sync/<case>/{case.json,input/} from the author's
code-flow inputs (cases/sync/code-alias/input). Record with
  M2_CASES_DIR=$PWD/crates/sam-cli/tests/m2/review-r10-w6 crates/sam-cli/tests/m2/oracle.sh
then compare with `m2 check` under the same M2_CASES_DIR.
"""
import json
import shutil
from pathlib import Path

HERE = Path(__file__).resolve().parent
SRC = HERE / "cases/sync/code-alias/input"
WEB = HERE / "cases/sync/gap-web-function/input"
OUT = HERE / "review-r10-w6/sync"

ADL_LAYER = "m2-syncd7fc9e34-HelloFunction65dbf3a1-DepLayer"
ARN = "arn:aws:lambda:us-east-1:123456789012:layer:"

PHYSICAL = {
    "HelloFunction": "hello-fn",
    "HelloLayer": ARN + "hello-layer:1",
    "MyApi": "api123",
    "MyHttpApi": "http123",
    "MyStateMachine": "arn:aws:states:us-east-1:123456789012:stateMachine:m2-sm",
    "SubstitutedStateMachine": "arn:aws:states:us-east-1:123456789012:stateMachine:m2-sub",
}


def seed(adl=False):
    layers = [ARN + "hello-layer:1"]
    lay = {"hello-layer": [{"Version": 1, "CodeSha256": "bTI="}]}
    if adl:
        layers.append(ARN + ADL_LAYER + ":1")
        lay[ADL_LAYER] = [{"Version": 1, "CodeSha256": "bTI="}]
    return {
        "cloudformation": {"physical": dict(PHYSICAL)},
        "lambda": {"functions": {"hello-fn": {"Layers": layers}}, "layers": lay},
        "apigateway": {"stages": {"api123": ["prod"], "http123": ["$default"]}},
        "states": {"stateMachines": {PHYSICAL["MyStateMachine"]: {}, PHYSICAL["SubstitutedStateMachine"]: {}}},
    }


def base(args, note, **kw):
    c = {
        "args": ["sync", *args, "--stack-name", "m2-sync", "--s3-bucket", "m2-bucket"],
        "aws": True,
        "stdin": "y\n",
        "cfn_requests": True,
        "requests": True,
        "stacks": {"m2-sync": "deployed.yaml"},
        "seed": seed(),
        "interrupt_after_ms": 60000,
        "requires": ["python3.12"],
        "note": "review-r10-w6 probe: " + note,
    }
    c.update(kw)
    return c


def write(name, case, src=SRC, extra=None):
    d = OUT / name
    if d.exists():
        shutil.rmtree(d)
    shutil.copytree(src, d / "input")
    if extra:
        extra(d / "input")
    (d / "case.json").write_text(json.dumps(case, indent=2) + "\n")


def add_topic(inp):
    for f in ("template.yaml", "deployed.yaml"):
        p = inp / f
        p.write_text(p.read_text() + "  MyTopic:\n    Type: AWS::SNS::Topic\n")


CASES = {
    # F1: the default auto dependency layer on a --code function sync.
    "code-adl-function": base(
        ["--code", "--resource-id", "HelloFunction"],
        "--code on a function with the auto dependency layer (the default): Python queues "
        "AutoDependencyLayerSyncFlow after the function (ListLayerVersions on the generated "
        "layer name, PublishLayerVersion, the layer reference update). stderr not compared "
        "(random .aws-sam/deps/<uuid>).",
        seed=seed(adl=True),
        ignore_stderr=True,
    ),
    # Unsupported resource type / unknown id: the factory's skip warning.
    "code-unsupported-type": base(
        ["--code", "--resource-id", "MyTopic", "--resource-id", "NoSuchResource"],
        "--code --resource-id of an AWS::SNS::Topic and of an id not in the template: no flow, "
        "'Cannot create SyncFlow ... Skipping.' for each, exit 0. stderr compared.",
    ),
    # --resource type filter, with one flow that needs an infra sync (partial failure).
    "code-resource-type": base(
        ["--code", "--resource", "AWS::Serverless::StateMachine"],
        "--code --resource AWS::Serverless::StateMachine: MyStateMachine is synced, "
        "SubstitutedStateMachine fails with InfraSyncRequired (logged, the run goes on). "
        "stderr compared.",
    ),
    # Dependency ordering: a layer and its function in one run.
    "code-layer-and-function": base(
        ["--code", "--resource-id", "HelloLayer", "--resource-id", "MyApi", "--no-dependency-layer"],
        "--code with a layer and a REST API: the layer's FunctionLayerReferenceSync is queued "
        "behind it. stderr compared.",
    ),
    # Partial failure: the function's physical id is not served by Lambda (404).
    "code-partial-failure": base(
        ["--code", "--resource-id", "HelloFunction", "--resource-id", "MyHttpApi", "--no-dependency-layer"],
        "--code where Lambda does not know hello-fn (ResourceNotFoundException -> 'Cannot "
        "find resource None in remote.') and the HTTP API still syncs. stderr not compared "
        "(build log).",
        seed={**seed(), "lambda": {"functions": {}, "layers": {}}},
        ignore_stderr=True,
    ),
    # --watch --code: no infra sync, the watch starts at once; Ctrl-C stops it.
    "watch-code": base(
        ["--watch", "--code", "--no-dependency-layer"],
        "--watch --code: the --code note, the code triggers (ListStackResources), 'Sync watch "
        "started.', then Ctrl-C 4 s after ListStackResources; exit 0. stderr compared.",
        interrupt_on="ListStackResources",
        interrupt_after_ms=4000,
        requests=False,
    ),
    # --watch-exclude conversion error.
    "watch-exclude-invalid": base(
        ["--watch", "--watch-exclude", "nokeyvalue"],
        "--watch-exclude without Key=Value: click's conversion error, exit 2.",
        requests=False,
        interrupt_after_ms=20000,
    ),
}


def main():
    for name, case in CASES.items():
        write(name, case, extra=add_topic if name == "code-unsupported-type" else None)
    # Web Function + --watch --code: upstream's 'Web Function code isn't watched' note.
    web = base(
        ["--watch", "--code", "--no-dependency-layer"],
        "--watch --code with a local-code AWS::Serverless::WebFunction: upstream logs "
        "WEB_FUNCTION_WATCH_NOTE before the prompt. Ctrl-C 4 s after ListStackResources. "
        "stderr compared.",
        interrupt_on="ListStackResources",
        interrupt_after_ms=4000,
        requests=False,
        seed={"cloudformation": {"physical": {"MyWebFunction": "web-fn"}}},
    )

    def deployed(inp):
        shutil.copy(inp / "template.yaml", inp / "deployed.yaml")

    write("watch-web-function-note", web, src=WEB, extra=deployed)


if __name__ == "__main__":
    main()
