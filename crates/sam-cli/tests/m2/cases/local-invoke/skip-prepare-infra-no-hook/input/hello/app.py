def lambda_handler(event, context):
    return {"msg": "x", "fn": context.function_name, "event": event}
