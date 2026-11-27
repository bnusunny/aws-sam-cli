import json
import os


def hello(event, context):
    return {"statusCode": 200, "body": json.dumps({"who": os.environ["WHO"]})}
