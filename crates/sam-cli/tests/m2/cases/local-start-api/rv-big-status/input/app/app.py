def newline_header(event, context):
    return {"statusCode": 200, "headers": {"X-A": "a\r\nSet-Cookie: evil=1"}, "body": "x"}


def list_headers(event, context):
    return {"statusCode": 200, "headers": ["x"], "body": "x"}


def str_status(event, context):
    return {"statusCode": "2_01", "body": "x"}


def big_status(event, context):
    return {"statusCode": 1000, "body": "x"}


def mv_string(event, context):
    return {"statusCode": 200, "multiValueHeaders": {"X": "abc"}, "headers": {"X": "b"}, "body": "x"}


def body_dict(event, context):
    return {"statusCode": 200, "body": {"a": 1}}


def crash(event, context):
    raise ValueError("boom")


def none_out(event, context):
    return None
