def lambda_handler(event, context):
    import shared_util
    return {"layer": shared_util.MESSAGE, "event": event}
