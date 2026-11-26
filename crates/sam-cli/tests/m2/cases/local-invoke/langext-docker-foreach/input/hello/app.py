import json
import os


def lambda_handler(event, context):
    return {
        "worker": os.environ["WORKER"],
        "count": os.environ["COUNT"],
        "fn": context.function_name,
        "mem": context.memory_limit_in_mb,
        "event": event,
    }
