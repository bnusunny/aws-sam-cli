import os


def lambda_handler(event, context):
    return {"who": os.environ["WHO"], "fn": context.function_name}
