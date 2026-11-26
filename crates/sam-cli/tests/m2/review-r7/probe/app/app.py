import json
import os
import time


def hello(event, context):
    return {"statusCode": 200, "body": json.dumps({"len": len(event.get("body") or "")})}


def slow(event, context):
    time.sleep(6)
    return {"statusCode": 200, "body": "slow"}


def inject(event, context):
    return {
        "statusCode": 200,
        "headers": {"X-A": "a\r\nSet-Cookie: evil=1", "X-B": "b"},
        "body": "x",
    }


def env(event, context):
    # Names of AWS_* variables and a fingerprint of each value (never the value).
    keys = sorted(k for k in os.environ if k.startswith("AWS_"))
    return {
        "statusCode": 200,
        "body": json.dumps({k: (len(os.environ[k]), os.environ[k][:6]) for k in keys}),
    }
