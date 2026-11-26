import os


def region(event, context):
    return {
        "statusCode": 200,
        "headers": {"Content-Type": "text/plain"},
        "body": os.environ["AWS_REGION"] + " " + str(event["requestContext"]["stage"]),
    }
