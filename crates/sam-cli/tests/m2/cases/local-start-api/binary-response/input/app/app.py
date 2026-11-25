import base64
import json


def hello(event, context):
    return {
        "statusCode": 200,
        "headers": {"X-Custom": "yes"},
        "multiValueHeaders": {"X-Multi": ["a", "b"]},
        "body": json.dumps({"message": "hello world"}),
    }


def echo(event, context):
    return {"statusCode": 200, "body": json.dumps(event, sort_keys=True)}


def created(event, context):
    return {
        "statusCode": 201,
        "headers": {"Content-Type": "text/plain"},
        "body": "got " + (event.get("body") or ""),
    }


def bad(event, context):
    return {"statusCode": 200, "body": "x", "unexpected": True}


def not_json(event, context):
    return "just a string"


def binary(event, context):
    return {
        "statusCode": 200,
        "headers": {"Content-Type": "image/png"},
        "body": base64.b64encode(b"PNGDATA-binary").decode(),
        "isBase64Encoded": True,
    }


def v2_plain(event, context):
    return {"hello": "v2", "path": event.get("rawPath")}


def authorizer(event, context):
    token = (event.get("headers") or {}).get("X-Token", "")
    effect = "Allow" if token == "allow" else "Deny"
    return {
        "principalId": "user-1",
        "context": {"who": "tester"},
        "policyDocument": {
            "Version": "2012-10-17",
            "Statement": [
                {"Action": "execute-api:Invoke", "Effect": effect, "Resource": event["methodArn"]}
            ],
        },
    }
