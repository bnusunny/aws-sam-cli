"""Review r10/w2: extra Docker M2 cases for DurableConfig invoke through the per-case durable
emulator (failed execution, handler error, function timeout, execution timeout) and for
start-lambda's durable endpoints on an execution that exists (get, history, stop of a finished
execution, a durable Event invoke).

    python3 -I review_r10w2_cases_gen.py crates/sam-cli/tests/m2/cases

Then record expected.json with `oracle_docker.sh rv-durable-` and check with
`m2 check --docker rv-durable-`."""
import json, os, shutil, sys

cases = sys.argv[1]

APP = '''import json
import os
import time


def handler(event, context):
    # The emulator's DurableExecutionInvocationInput, answered by hand (the Lambda images
    # carry no durable SDK). MODE picks the outcome.
    mode = os.environ.get("MODE", "ok")
    if isinstance(event, dict) and "DurableExecutionArn" in event:
        if mode == "fail":
            return {"Status": "FAILED", "Error": {"ErrorType": "OrderError", "ErrorMessage": "order rejected"}}
        if mode == "raise":
            raise ValueError("boom")
        if mode == "sleep":
            time.sleep(5)
        if mode == "pending":
            return {"Status": "PENDING"}
        ops = (event.get("InitialExecutionState") or {}).get("Operations") or []
        payload = ((ops[0].get("ExecutionDetails") or {}).get("InputPayload")) if ops else None
        given = json.loads(payload) if payload else None
        order = given.get("order") if isinstance(given, dict) else None
        return {"Status": "SUCCEEDED", "Result": json.dumps({"durable": True, "order": order})}
    return {"plain": True}
'''

TEMPLATE = """AWSTemplateFormatVersion: '2010-09-09'
Transform: AWS::Serverless-2016-10-31
Resources:
  DurableFunction:
    Type: AWS::Serverless::Function
    Properties:
      CodeUri: app/
      Handler: app.handler
      Runtime: python3.13
      Timeout: %(timeout)d
      Environment:
        Variables:
          MODE: %(mode)s
      DurableConfig:
        ExecutionTimeout: %(exec_timeout)d
      Events:
        Api:
          Type: Api
          Properties:
            Path: /d
            Method: get
"""

IMAGES = [
    "public.ecr.aws/durable-functions/aws-durable-execution-emulator:latest",
    "public.ecr.aws/lambda/python:3.13-x86_64",
]

NORMALIZE = [
    ["[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}", "<UUID>"],
    ["\\d{4}-\\d{2}-\\d{2}[ T]\\d{2}:\\d{2}:\\d{2}(\\.\\d+)?(Z|[+-]\\d{2}:?\\d{2})?", "<TS>"],
    ["\\[\\d{2}/[A-Z][a-z]{2}/\\d{4} \\d{2}:\\d{2}:\\d{2}\\]", "[<DATE>]"],
    ["SAM_CONTAINER_ID: [0-9a-f]{64}", "SAM_CONTAINER_ID: <ID>"],
    ["Duration: [0-9.]+ ms", "Duration: <N> ms"],
    ["Max Memory Used: \\d+ MB", "Max Memory Used: <N> MB"],
    ["Duration: \\d+(\\.\\d+)?s", "Duration: <N>s"],
    # start-lambda's DateTimeEncoder dumps timestamps as epoch floats; the emulator's own
    # response headers (date, content-length) vary per run.
    ["\\b1\\d{9}(\\.\\d+)?\\b", "<EPOCH>"],
    ["[A-Z][a-z]{2}, \\d{2} [A-Z][a-z]{2} \\d{4} \\d{2}:\\d{2}:\\d{2} GMT", "<HTTPDATE>"],
    # RIE's own log lines ("26 Nov 2026 23:17:16,745 [ERROR] (rapid) ...").
    ["\\d{2} [A-Z][a-z]{2} \\d{4} \\d{2}:\\d{2}:\\d{2},\\d{3}", "<RIETIME>"],
]

NOTE = ("review r10/w2, DOCKER ONLY: a DurableConfig function through the per-case durable "
        "emulator (harness CaseEmulator); %s")


def case(cmd, name, mode, spec, note, timeout=3, exec_timeout=60, event='{"order": 3}'):
    c = os.path.join(cases, cmd, name)
    shutil.rmtree(c, ignore_errors=True)
    os.makedirs(os.path.join(c, "input", "app"))
    with open(os.path.join(c, "input", "template.yaml"), "w") as f:
        f.write(TEMPLATE % {"timeout": timeout, "mode": mode, "exec_timeout": exec_timeout})
    with open(os.path.join(c, "input", "app", "app.py"), "w") as f:
        f.write(APP)
    with open(os.path.join(c, "input", "event.json"), "w") as f:
        f.write(event)
    full = {"docker": True, "images": IMAGES, "normalize": NORMALIZE, "covers": ["mode:durable"],
            "note": NOTE % note}
    full.update(spec)
    with open(os.path.join(c, "case.json"), "w") as f:
        json.dump(full, f, indent=2, ensure_ascii=False)
        f.write("\n")


INVOKE = ["local", "invoke", "DurableFunction", "--event", "event.json", "--skip-pull-image"]

case("local-invoke", "rv-durable-failed", "fail", {"args": INVOKE},
     "the handler answers Status FAILED with an Error: the summary shows the failed execution.")
case("local-invoke", "rv-durable-raises", "raise", {"args": INVOKE},
     "the handler raises: an unhandled Lambda error inside a durable execution.")
case("local-invoke", "rv-durable-fn-timeout", "sleep", {"args": INVOKE},
     "Timeout 1 and the handler sleeps 5 s: the function times out inside the execution.",
     timeout=1)
case("local-invoke", "rv-durable-exec-timeout", "pending", {"args": INVOKE},
     "the handler answers PENDING with no operations and ExecutionTimeout is 3 s.",
     exec_timeout=3)

START_LAMBDA = ["local", "start-lambda", "--port", "<PORT>", "--skip-pull-image"]
FN = "/2015-03-31/functions/DurableFunction/invocations"
EXE = "/2025-12-01/durable-executions/<DURABLE_ARN>"

case("local-start-lambda", "rv-durable-failed", "fail", {
    "args": START_LAMBDA,
    "server": {"requests": [{"method": "POST", "path": FN, "body": "{\"order\": 4}"}],
               "ready_timeout": 60},
}, "start-lambda RequestResponse invoke of an execution that ends FAILED.")

case("local-start-lambda", "rv-durable-endpoints-ok", "ok", {
    "args": START_LAMBDA,
    "covers": ["mode:durable", "mode:durable-endpoints"],
    "strip_tracebacks": True,
    "server": {"requests": [
        {"method": "POST", "path": FN, "headers": {"X-Amz-Durable-Execution-Name": "order-5"},
         "body": "{\"order\": 5}"},
        {"method": "GET", "path": EXE},
        {"method": "GET", "path": EXE + "/history?IncludeExecutionData=true"},
        {"method": "GET", "path": EXE + "/history"},
        {"method": "POST", "path": EXE + "/stop", "body": "{\"Error\": {\"ErrorMessage\": \"late\"}}"},
    ], "ready_timeout": 60, "ignore_headers": ["content-length"]},
}, "start-lambda: a durable invoke, then GetDurableExecution / history (with and without data) "
   "and StopDurableExecution of that finished execution, by the ARN of the invoke's "
   "X-Amz-Durable-Execution-Arn header (harness <DURABLE_ARN>). content-length is ignored: the epoch floats' digit count varies per run.")

case("local-start-api", "rv-durable-failed", "fail", {
    "args": ["local", "start-api", "--port", "<PORT>", "--skip-pull-image"],
    "server": {"requests": [{"method": "GET", "path": "/d"}], "ready_timeout": 60,
               "ignore_headers": ["connection"]},
}, "start-api request to a durable function whose execution ends FAILED (no result on stdout).")
