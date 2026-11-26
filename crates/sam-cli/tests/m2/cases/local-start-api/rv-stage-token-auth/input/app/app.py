import json


def echo(event, context):
    return {"statusCode": 200, "body": json.dumps(event, sort_keys=True)}


def token_auth(event, context):
    token = event.get("authorizationToken")
    effect = "Allow" if token == "allow" else "Deny"
    return {
        "principalId": "user-1",
        "context": {"who": "tester", "n": 3},
        "policyDocument": {
            "Version": "2012-10-17",
            "Statement": [
                {"Action": "execute-api:Invoke", "Effect": effect, "Resource": event["methodArn"]}
            ],
        },
    }
