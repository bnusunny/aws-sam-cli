def lambda_handler(event, context):
    return {"msg": "bye", "fn": context.function_name, "event": event}
