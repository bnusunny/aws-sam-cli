import os


def handler(event, context):
    return {"greeting": os.environ.get("GREETING"), "name": event.get("name")}
