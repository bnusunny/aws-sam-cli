import time


def hello(event, context):
    return {"fn": context.function_name}


def slow(event, context):
    time.sleep(20)
    return {"late": True}
