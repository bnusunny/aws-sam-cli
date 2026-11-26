import json


def handler(event, context):
    # A durable invocation (the emulator's DurableExecutionInvocationInput) answers with a
    # DurableExecutionInvocationOutput by hand: the Lambda images carry no durable SDK.
    if isinstance(event, dict) and "DurableExecutionArn" in event:
        ops = (event.get("InitialExecutionState") or {}).get("Operations") or []
        payload = ((ops[0].get("ExecutionDetails") or {}).get("InputPayload")) if ops else None
        given = json.loads(payload) if payload else None
        order = given.get("order") if isinstance(given, dict) else None
        body = json.dumps({"durable": True, "order": order})
        return {"Status": "SUCCEEDED", "Result": json.dumps({"statusCode": 200, "body": body})}
    return {"plain": True}
