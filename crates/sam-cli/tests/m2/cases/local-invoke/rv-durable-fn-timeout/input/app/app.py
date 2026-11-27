import json
import os
import time


def handler(event, context):
    # The emulator's DurableExecutionInvocationInput, answered by hand (the Lambda images
    # carry no durable SDK). MODE picks the outcome.
    mode = os.environ.get("MODE", "ok")
    if isinstance(event, dict) and "DurableExecutionArn" in event:
        if mode == "fail":
            return {"Status": "FAILED", "Error": {"ErrorType": "OrderError", "ErrorMessage": "order rejected"}}
        if mode == "raise":
            raise ValueError("boom")
        if mode == "sleep":
            time.sleep(5)
        if mode == "pending":
            return {"Status": "PENDING"}
        ops = (event.get("InitialExecutionState") or {}).get("Operations") or []
        payload = ((ops[0].get("ExecutionDetails") or {}).get("InputPayload")) if ops else None
        given = json.loads(payload) if payload else None
        order = given.get("order") if isinstance(given, dict) else None
        return {"Status": "SUCCEEDED", "Result": json.dumps({"durable": True, "order": order})}
    return {"plain": True}
