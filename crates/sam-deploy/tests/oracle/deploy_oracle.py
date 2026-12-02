"""Golden generator for sam-deploy's change-set/deploy tests.

Runs upstream aws-sam-cli's `Deployer` (`samcli/lib/deploy/deployer.py`) against a
scripted in-process CloudFormation client: botocore's real waiter machinery and
upstream's own table printing, no network. Each scenario's responses are written the way
the CloudFormation API returns them (API reference shapes, as upstream's unit tests mock
them). The client records every call; the recording plus the captured stdout and the
final error become `<scenario>.json`, which the Rust test replays.

    PYTHONPATH=<upstream>/aws-sam-cli python3 deploy_oracle.py <out-dir>

Do not run it with `python3 -I`: isolated mode ignores PYTHONPATH and imports whatever
samcli is installed; the script refuses anything but 1.174.1.
"""

import contextlib
import io
import json
import os
import sys
import types
from datetime import datetime, timezone

# Isolation that does not depend on the caller: botocore must never open ~/.aws or see
# the caller's credentials or profile. Set before anything imports botocore.
for _var in (
    "AWS_PROFILE",
    "AWS_DEFAULT_PROFILE",
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "AWS_SECURITY_TOKEN",
):
    os.environ.pop(_var, None)
os.environ["AWS_CONFIG_FILE"] = os.devnull
os.environ["AWS_SHARED_CREDENTIALS_FILE"] = os.devnull
os.environ["AWS_EC2_METADATA_DISABLED"] = "true"
os.environ["AWS_ACCESS_KEY_ID"] = "testing"
os.environ["AWS_SECRET_ACCESS_KEY"] = "testing"
os.environ["AWS_DEFAULT_REGION"] = "us-east-1"

# The pinned upstream checkouts first on sys.path, or exit (scripts/upstream_pins.py).
sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "..", "..", "..", "scripts"))
import upstream_pins  # noqa: E402

upstream_pins.pin()

import samcli  # noqa: E402

assert samcli.__version__ == "1.174.1", (
    f"samcli {samcli.__version__} from {samcli.__file__}: put the 1.174.1 checkout on "
    "PYTHONPATH and run without -I"
)

import botocore.exceptions  # noqa: E402
import botocore.hooks  # noqa: E402
import botocore.session  # noqa: E402
from botocore.waiter import create_waiter_with_client  # noqa: E402

os.environ.pop("COLUMNS", None)

import samcli.lib.deploy.deployer as deployer_mod  # noqa: E402
from samcli.lib.deploy.deployer import Deployer  # noqa: E402
from samcli.lib.deploy.utils import FailureMode  # noqa: E402

FIXED = datetime(2024, 5, 6, 7, 8, 9, tzinfo=timezone.utc)
STACK = "sam-app"
STACK_ID = "arn:aws:cloudformation:us-east-1:123456789012:stack/sam-app/1a2b3c4d"
CS_ID = "arn:aws:cloudformation:us-east-1:123456789012:changeSet/samcli-deploy1714979289/5e6f7a8b"


class FixedDatetime(datetime):
    @classmethod
    def now(cls, tz=None):
        return FIXED if tz else FIXED.replace(tzinfo=None)


deployer_mod.datetime = FixedDatetime
deployer_mod.time.time = lambda: FIXED.timestamp()
deployer_mod.time.sleep = lambda s: None
import time as _time  # noqa: E402

_time.sleep = lambda s: None


def micros(dt):
    return int(dt.timestamp() * 1_000_000)


def ts(sec):
    return datetime.fromtimestamp(FIXED.timestamp() + sec, tz=timezone.utc)


def event(n, sec, logical, rtype, status, reason=None, physical=None):
    e = {
        "StackId": STACK_ID,
        "EventId": f"event-{n}",
        "StackName": STACK,
        "LogicalResourceId": logical,
        "PhysicalResourceId": physical if physical is not None else (STACK_ID if logical == STACK else f"{logical}-xyz"),
        "ResourceType": rtype,
        "Timestamp": ts(sec),
        "ResourceStatus": status,
    }
    if reason:
        e["ResourceStatusReason"] = reason
    return e


def client_error(code, message, op):
    return botocore.exceptions.ClientError({"Error": {"Code": code, "Message": message}}, op)


class Paginator:
    def __init__(self, client, op):
        self.client, self.op = client, op

    def paginate(self, **kwargs):
        token = None
        while True:
            args = dict(kwargs)
            if token:
                args["NextToken"] = token
            page = getattr(self.client, self.op)(**args)
            yield page
            token = page.get("NextToken")
            if not token:
                return


class ScriptedCfn:
    """Answers each operation from its queue, records (op, request, response|error)."""

    OPS = {
        "describe_stacks": "DescribeStacks",
        "get_template_summary": "GetTemplateSummary",
        "create_change_set": "CreateChangeSet",
        "describe_change_set": "DescribeChangeSet",
        "execute_change_set": "ExecuteChangeSet",
        "describe_stack_events": "DescribeStackEvents",
        "delete_stack": "DeleteStack",
    }

    def __init__(self, script):
        self.script = {k: list(v) for k, v in script.items()}
        self.log = []
        session = botocore.session.get_session()
        self._waiter_model = session.get_waiter_model("cloudformation")
        self.meta = types.SimpleNamespace(
            events=botocore.hooks.HierarchicalEmitter(),
            service_model=session.get_service_model("cloudformation"),
        )

    def __getattr__(self, name):
        if name not in self.OPS:
            raise AttributeError(name)
        op = self.OPS[name]

        def call(**kwargs):
            queue = self.script.get(op)
            if not queue:
                raise AssertionError(f"unscripted call {op} {kwargs}")
            resp = queue.pop(0)
            if isinstance(resp, botocore.exceptions.ClientError):
                self.log.append({"operation": op, "request": kwargs, "error": resp.response["Error"]})
                raise resp
            self.log.append({"operation": op, "request": kwargs, "response": resp})
            return resp

        return call

    def get_paginator(self, name):
        return Paginator(self, name)

    def get_waiter(self, name):
        return create_waiter_with_client(
            {"change_set_create_complete": "ChangeSetCreateComplete",
             "stack_create_complete": "StackCreateComplete",
             "stack_update_complete": "StackUpdateComplete",
             "stack_delete_complete": "StackDeleteComplete"}[name],
            self._waiter_model, self)


def jsonable(v):
    if isinstance(v, datetime):
        return micros(v)
    if isinstance(v, dict):
        out = {}
        for k, x in v.items():
            if k == "Timestamp":
                out["TimestampMicros"] = micros(x)
            elif k == "Changes":
                out[k] = [jsonable(c["ResourceChange"]) for c in x]
            elif k == "Parameters" and x and isinstance(x[0], dict) and "ParameterKey" in x[0] and "ParameterType" in x[0]:
                out[k] = [{"ParameterKey": p["ParameterKey"]} for p in x]
            else:
                out[k] = jsonable(x)
        return out
    if isinstance(v, list):
        return [jsonable(x) for x in v]
    return v


TEMPLATE = "Resources:\n  Bucket:\n    Type: AWS::S3::Bucket\n"
CHANGES = {"Changes": [
    {"ResourceChange": {"Action": "Add", "LogicalResourceId": "HelloWorldFunction", "ResourceType": "AWS::Lambda::Function"}},
    {"ResourceChange": {"Action": "Add", "LogicalResourceId": "HelloWorldFunctionRole", "ResourceType": "AWS::IAM::Role"}},
    {"ResourceChange": {"Action": "Modify", "LogicalResourceId": "ServerlessRestApiProdStage", "ResourceType": "AWS::ApiGateway::Stage", "Replacement": "True"}},
    {"ResourceChange": {"Action": "Remove", "LogicalResourceId": "OldBucketWithAVeryLongLogicalResourceIdName", "ResourceType": "AWS::S3::Bucket"}},
], "Status": "CREATE_COMPLETE"}


def scenarios():
    no_stack = client_error("ValidationError", f"Stack with id {STACK} does not exist", "DescribeStacks")
    create_events = [
        event(9, 9, "HelloWorldFunctionRole", "AWS::IAM::Role", "CREATE_COMPLETE"),
        event(8, 8, "HelloWorldFunction", "AWS::Lambda::Function", "CREATE_IN_PROGRESS", "Resource creation Initiated"),
        event(7, 7, "HelloWorldFunctionRole", "AWS::IAM::Role", "CREATE_IN_PROGRESS"),
        event(6, 6, STACK, "AWS::CloudFormation::Stack", "CREATE_IN_PROGRESS", "User Initiated"),
        event(1, 0, STACK, "AWS::CloudFormation::Stack", "REVIEW_IN_PROGRESS", "User Initiated"),
    ]
    page2 = [
        event(11, 11, STACK, "AWS::CloudFormation::Stack", "CREATE_COMPLETE"),
        event(10, 10, "HelloWorldFunction", "AWS::Lambda::Function", "CREATE_COMPLETE"),
    ]
    yield "create", {
        "DescribeStacks": [
            no_stack,
            {"Stacks": [{"StackName": STACK, "StackId": STACK_ID, "StackStatus": "CREATE_COMPLETE"}]},
            {"Stacks": [{"StackName": STACK, "StackId": STACK_ID, "StackStatus": "CREATE_COMPLETE", "Outputs": [
                {"OutputKey": "HelloWorldApi", "OutputValue": "https://abc.execute-api.us-east-1.amazonaws.com/Prod/hello/", "Description": "API Gateway endpoint URL for Prod stage for Hello World function"},
                {"OutputKey": "HelloWorldFunctionIamRole", "OutputValue": "arn:aws:iam::123456789012:role/sam-app-HelloWorldFunctionRole-ABCDEFGHIJKL", "Description": "Implicit IAM Role created for Hello World function"},
            ]}]},
        ],
        "CreateChangeSet": [{"Id": CS_ID, "StackId": STACK_ID}],
        "DescribeChangeSet": [{"Status": "CREATE_PENDING", "Changes": []}, CHANGES, CHANGES],
        "DescribeStackEvents": [
            {"StackEvents": [create_events[-1]]},
            {"StackEvents": [create_events[-1]]},
            {"StackEvents": create_events},
            {"StackEvents": page2 + create_events},
        ],
        "ExecuteChangeSet": [{}],
    }, {"params": [{"ParameterKey": "Stage", "ParameterValue": "Prod"}, {"ParameterKey": "Old", "UsePreviousValue": True}],
        "capabilities": ["CAPABILITY_IAM"], "tags": [{"Key": "team", "Value": "sam"}], "execute": True}

    yield "empty-update", {
        "DescribeStacks": [{"Stacks": [{"StackName": STACK, "StackId": STACK_ID, "StackStatus": "UPDATE_COMPLETE"}]}],
        "GetTemplateSummary": [{"Parameters": [{"ParameterKey": "Stage", "ParameterType": "String"}]}],
        "CreateChangeSet": [{"Id": CS_ID, "StackId": STACK_ID}],
        "DescribeChangeSet": [{"Status": "FAILED", "StatusReason": "The submitted information didn't contain changes. Submit different information to create a change set.", "Changes": []}],
    }, {"params": [{"ParameterKey": "Stage", "UsePreviousValue": True}, {"ParameterKey": "Gone", "UsePreviousValue": True}],
        "capabilities": None, "tags": [], "execute": False}

    fail_events = [
        event(24, 24, STACK, "AWS::CloudFormation::Stack", "ROLLBACK_COMPLETE"),
        event(23, 23, "HelloWorldFunction", "AWS::Lambda::Function", "DELETE_COMPLETE"),
        event(22, 22, STACK, "AWS::CloudFormation::Stack", "ROLLBACK_IN_PROGRESS", "The following resource(s) failed to create: [HelloWorldFunction]. Rollback requested by user."),
        event(21, 21, "HelloWorldFunction", "AWS::Lambda::Function", "CREATE_FAILED", "Resource handler returned message: \"Invalid request provided: AWS::Lambda::Function\""),
        event(20, 20, STACK, "AWS::CloudFormation::Stack", "CREATE_IN_PROGRESS", "User Initiated"),
        event(1, 0, STACK, "AWS::CloudFormation::Stack", "REVIEW_IN_PROGRESS", "User Initiated"),
    ]
    yield "create-fails", {
        "DescribeStacks": [no_stack, {"Stacks": [{"StackName": STACK, "StackId": STACK_ID, "StackStatus": "ROLLBACK_COMPLETE"}]}],
        "CreateChangeSet": [{"Id": CS_ID, "StackId": STACK_ID}],
        "DescribeChangeSet": [CHANGES, CHANGES],
        "DescribeStackEvents": [{"StackEvents": [fail_events[-1]]}, {"StackEvents": fail_events}],
        "ExecuteChangeSet": [{}],
    }, {"params": [], "capabilities": ["CAPABILITY_IAM", "CAPABILITY_AUTO_EXPAND"], "tags": [], "execute": True}


REPL = {"Changes": [
    {"ResourceChange": {"Action": "Modify", "LogicalResourceId": "HelloWorldFunction", "PhysicalResourceId": "sam-app-HelloWorldFunction-abc", "ResourceType": "AWS::Lambda::Function", "Replacement": "False", "Scope": ["Properties"]}},
    {"ResourceChange": {"Action": "Modify", "LogicalResourceId": "Table", "PhysicalResourceId": "sam-app-Table-xyz", "ResourceType": "AWS::DynamoDB::Table", "Replacement": "True", "Scope": ["Properties"]}},
    {"ResourceChange": {"Action": "Modify", "LogicalResourceId": "Queue", "PhysicalResourceId": "q", "ResourceType": "AWS::SQS::Queue", "Replacement": "Conditional"}},
], "Status": "CREATE_COMPLETE", "NextToken": "tok1"}
REPL2 = {"Changes": [
    {"ResourceChange": {"Action": "Remove", "LogicalResourceId": "Gone", "ResourceType": "AWS::SNS::Topic", "Replacement": "True"}},
], "Status": "CREATE_COMPLETE"}


def extra_scenarios():
    upd = {"Stacks": [{"StackName": STACK, "StackId": STACK_ID, "StackStatus": "UPDATE_COMPLETE"}]}
    # 1. Deploy onto a stack that is still rolling back: CreateChangeSet is refused.
    yield "rollback-in-progress", {
        "DescribeStacks": [{"Stacks": [{"StackName": STACK, "StackId": STACK_ID, "StackStatus": "ROLLBACK_IN_PROGRESS"}]}],
        "GetTemplateSummary": [{"Parameters": []}],
        "CreateChangeSet": [client_error("ValidationError", f"Stack:{STACK_ID} is in ROLLBACK_IN_PROGRESS state and can not be updated.", "CreateChangeSet")],
    }, {"params": [], "capabilities": ["CAPABILITY_IAM"], "tags": [], "execute": True}

    # 2. Update whose execution rolls back.
    rb_events = [
        event(38, 38, STACK, "AWS::CloudFormation::Stack", "UPDATE_ROLLBACK_COMPLETE"),
        event(37, 37, STACK, "AWS::CloudFormation::Stack", "UPDATE_ROLLBACK_COMPLETE_CLEANUP_IN_PROGRESS"),
        event(36, 36, "Table", "AWS::DynamoDB::Table", "UPDATE_COMPLETE"),
        event(35, 35, STACK, "AWS::CloudFormation::Stack", "UPDATE_ROLLBACK_IN_PROGRESS", "The following resource(s) failed to update: [Table]. "),
        event(34, 34, "Table", "AWS::DynamoDB::Table", "UPDATE_FAILED", "Resource handler returned message: \"1 validation error detected: Value 'x' at 'tableName' failed to satisfy constraint: Member must have length greater than or equal to 3 (Service: DynamoDb, Status Code: 400, Request ID: ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789)\""),
        event(33, 33, STACK, "AWS::CloudFormation::Stack", "UPDATE_IN_PROGRESS", "User Initiated"),
    ]
    old = event(30, -100, STACK, "AWS::CloudFormation::Stack", "UPDATE_COMPLETE")
    yield "update-rolls-back", {
        "DescribeStacks": [upd, {"Stacks": [{"StackName": STACK, "StackId": STACK_ID, "StackStatus": "UPDATE_ROLLBACK_COMPLETE"}]}],
        "GetTemplateSummary": [{"Parameters": [{"ParameterKey": "Stage", "ParameterType": "String"}]}],
        "CreateChangeSet": [{"Id": CS_ID, "StackId": STACK_ID}],
        "DescribeChangeSet": [REPL, REPL, REPL2],
        "DescribeStackEvents": [{"StackEvents": [old]}, {"StackEvents": [old]}, {"StackEvents": rb_events + [old]}],
        "ExecuteChangeSet": [{}],
    }, {"params": [{"ParameterKey": "Stage", "ParameterValue": "Beta"}], "capabilities": ["CAPABILITY_IAM"], "tags": [], "execute": True}

    # 3. Change set with replacements (paginated), executed successfully.
    ok_events = [
        event(45, 45, STACK, "AWS::CloudFormation::Stack", "UPDATE_COMPLETE"),
        event(44, 44, "Table", "AWS::DynamoDB::Table", "DELETE_COMPLETE", physical="sam-app-Table-old"),
        event(43, 43, STACK, "AWS::CloudFormation::Stack", "UPDATE_COMPLETE_CLEANUP_IN_PROGRESS"),
        event(42, 42, "Table", "AWS::DynamoDB::Table", "UPDATE_COMPLETE", physical="sam-app-Table-new"),
        event(41, 41, "Table", "AWS::DynamoDB::Table", "UPDATE_IN_PROGRESS", "Requested update requires the creation of a new physical resource; hence creating one.", physical="sam-app-Table-new"),
        event(40, 40, STACK, "AWS::CloudFormation::Stack", "UPDATE_IN_PROGRESS", "User Initiated"),
    ]
    yield "replacements", {
        "DescribeStacks": [upd, upd, upd],
        "GetTemplateSummary": [{"Parameters": []}],
        "CreateChangeSet": [{"Id": CS_ID, "StackId": STACK_ID}],
        "DescribeChangeSet": [{"Status": "CREATE_IN_PROGRESS", "Changes": []}, REPL, REPL, REPL2],
        "DescribeStackEvents": [{"StackEvents": [old]}, {"StackEvents": [old]}, {"StackEvents": ok_events + [old]}],
        "ExecuteChangeSet": [{}],
    }, {"params": [], "capabilities": ["CAPABILITY_IAM", "CAPABILITY_NAMED_IAM"], "tags": [{"Key": "k", "Value": "v w"}], "execute": True}


    # 4. Change set containing an Import action (upstream: KeyError).
    yield "import-action", {
        "DescribeStacks": [upd],
        "GetTemplateSummary": [{"Parameters": []}],
        "CreateChangeSet": [{"Id": CS_ID, "StackId": STACK_ID}],
        "DescribeChangeSet": [{"Changes": [{"ResourceChange": {"Action": "Import", "LogicalResourceId": "Imported", "ResourceType": "AWS::S3::Bucket"}}], "Status": "CREATE_COMPLETE"}] * 2,
    }, {"params": [], "capabilities": None, "tags": [], "execute": False}


def json_scenarios():
    """`create` and `replacements` again with `Deployer(output_mode="json")`."""
    import copy

    for name, script, args in list(scenarios()) + list(extra_scenarios()):
        if name in ("create", "replacements"):
            a = dict(args)
            a["output"] = "json"
            yield name + "-json", copy.deepcopy(script), a


def run(name, script, args, out_dir):
    client = ScriptedCfn(script)
    d = Deployer(client, client_sleep=5, output_mode=args.get("output", "text"))
    out = io.StringIO()
    error = None
    with contextlib.redirect_stdout(out):
        try:
            result, cs_type = d.create_and_wait_for_changeset(
                STACK, TEMPLATE, args["params"], args["capabilities"], None, None, None, args["tags"])
            if args["execute"]:
                marker = d.get_last_event_time(STACK, 0)
                d.execute_changeset(result["Id"], STACK, False)
                d.wait_for_execute(STACK, cs_type, False, FailureMode.ROLLBACK, marker, 60)
        except Exception as ex:  # noqa: BLE001 - the error is part of the golden
            error = str(ex)
    left = {k: len(v) for k, v in client.script.items() if v}
    ops = [e["operation"] for e in client.log]
    assert not left, f"{name}: unused script entries {left} error={error} log={ops}"
    golden = {
        "description": f"upstream Deployer, scenario {name}",
        "args": args,
        "exchanges": jsonable(client.log),
        "stdout": out.getvalue(),
        "error": error,
    }
    with open(os.path.join(out_dir, f"{name}.json"), "w") as f:
        json.dump(golden, f, indent=1, sort_keys=True)
        f.write("\n")


def main():
    out_dir = sys.argv[1]
    os.makedirs(out_dir, exist_ok=True)
    for name, script, args in list(scenarios()) + list(extra_scenarios()) + list(json_scenarios()):
        run(name, script, args, out_dir)


if __name__ == "__main__":
    main()
