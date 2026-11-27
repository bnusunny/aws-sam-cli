def lambda_handler(event, context):
    return {"msg": "v1", "fn": context.function_name, "event": event}
