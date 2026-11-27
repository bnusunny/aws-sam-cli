def lambda_handler(event, context):
    from lib.util import message
    return {"message": message(), "event": event}
