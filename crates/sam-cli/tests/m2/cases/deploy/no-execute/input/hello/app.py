import json
import os


def lambda_handler(event, context):
    return {
        "statusCode": 200,
        "body": json.dumps(
            {
                "message": os.environ["GREETING"],
                "name": event.get("name"),
                "local": os.environ.get("AWS_SAM_LOCAL"),
                "fn": context.function_name,
                "mem": context.memory_limit_in_mb,
            }
        ),
    }
