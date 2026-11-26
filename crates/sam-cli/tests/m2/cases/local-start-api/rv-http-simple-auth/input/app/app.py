import json


def echo(event, context):
    return {"statusCode": 200, "body": json.dumps(event, sort_keys=True)}


def simple_auth(event, context):
    ok = (event.get("headers") or {}).get("authorization") == "yes"
    return {"isAuthorized": ok, "context": {"user": "u1", "src": event.get("identitySource")}}


def bad_auth(event, context):
    return {"isAuthorized": "true"}
