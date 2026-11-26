def lambda_handler(event, context):
    return {"fn": context.function_name, "mem": context.memory_limit_in_mb, "event": event}


def error_handler(event, context):
    raise ValueError("boom: " + str(event.get("why")))


def error_dict_handler(event, context):
    return {"errorType": "Handled", "errorMessage": "returned an error shape"}


def region_handler(event, context):
    import os

    return {"region": os.environ["AWS_REGION"], "default": os.environ["AWS_DEFAULT_REGION"]}
