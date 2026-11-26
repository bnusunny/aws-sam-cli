"""Writes the r7/cli-cloud review probes into tests/m2/review-cloud-cases.

Each probe copies an author case (its case.json and input/) and changes the args or the
compared fields: --profile (missing / selected, with the signing access key and region),
--region, samconfig, and the request headers the `requests` lines leave out.

    python3 crates/sam-cli/tests/m2/review_cloud_cases_gen.py
    M2_CASES_DIR=crates/sam-cli/tests/m2/review-cloud-cases SAM_UPSTREAM_DIR=... \
        crates/sam-cli/tests/m2/oracle.sh          # record from Python sam 1.174.1
    M2_CASES_DIR=crates/sam-cli/tests/m2/review-cloud-cases target/debug/examples/m2 check

The profile is a static dummy in the case's own aws-config file; every call goes to the
127.0.0.1 fake. `request_headers` adds the JSON services' x-amz-* headers and SigV4
signing region per request.
"""

import json
import os
import shutil

HERE = os.path.dirname(os.path.abspath(__file__))
SRC = os.path.join(HERE, "cases")
DST = os.path.join(HERE, "review-cloud-cases")
MARKERS = ("gap", "help", "divergence", "covers", "hand_recorded")

# Dummy, static, test-only profile (never real credentials).
AWS_CONFIG = """[profile m2]
region = eu-west-1
aws_access_key_id = M2PROFILEKEY
aws_secret_access_key = m2-profile-secret
"""

# (base case, probe group) for the profile / region probes; one per command family.
BASES = [
    ("logs/stack-name", "logs"),
    ("traces/trace-id", "traces"),
    ("publish/create", "publish"),
    ("list-stack-outputs/outputs", "list-stack-outputs"),
    ("list-endpoints/stack", "list-endpoints"),
    ("list-resources/stack", "list-resources"),
    ("remote-invoke/arn-text", "remote-invoke"),
    ("remote-invoke/stream-text", "remote-invoke"),
    ("remote-execution-get/summary", "remote-execution-get"),
    ("remote-callback-succeed/basic", "remote-callback-succeed"),
    ("remote-test-event-list/basic", "remote-test-event-list"),
    ("sync/existing-stack", "sync"),
]


def load(base):
    with open(os.path.join(SRC, base, "case.json")) as f:
        return json.load(f)


def write(group, name, base, spec, extra_files=None):
    d = os.path.join(DST, group, name)
    if os.path.isdir(d):
        shutil.rmtree(d)
    os.makedirs(d)
    src_in = os.path.join(SRC, base, "input")
    if os.path.isdir(src_in):
        shutil.copytree(src_in, os.path.join(d, "input"))
    else:
        os.makedirs(os.path.join(d, "input"))
    for rel, text in (extra_files or {}).items():
        with open(os.path.join(d, "input", rel), "w") as f:
            f.write(text)
    for m in MARKERS:
        spec.pop(m, None)
    spec["note"] = f"review probe from cases/{base}"
    with open(os.path.join(d, "case.json"), "w") as f:
        json.dump(spec, f, indent=2, ensure_ascii=False)
        f.write("\n")


def main():
    for base, group in BASES:
        leaf = base.split("/")[1]
        s = load(base)
        s["args"] = s["args"] + ["--profile", "nope"]
        s["aws_config"] = "aws-config"
        write(group, f"profile-missing-{leaf}", base, s, {"aws-config": AWS_CONFIG})

        s = load(base)
        s["args"] = s["args"] + ["--profile", "m2"]
        s["aws_config"] = "aws-config"
        s["aws_access_keys"] = True
        s["request_headers"] = True
        write(group, f"profile-selected-{leaf}", base, s, {"aws-config": AWS_CONFIG})

        s = load(base)
        s["args"] = s["args"] + ["--region", "eu-west-2"]
        s["request_headers"] = True
        write(group, f"region-{leaf}", base, s)

    # Headers the `requests` lines do not show (restJson Lambda parameters).
    s = load("remote-invoke/parameters")
    s["request_headers"] = True
    write("remote-invoke", "headers-parameters", "remote-invoke/parameters", s)
    s = load("remote-invoke/arn-text")
    s["args"] += ["--parameter", "ClientContext=eyJjdXN0b20iOiB7ImEiOiAxfX0=",
                  "--parameter", "LogType=None"]
    s["request_headers"] = True
    write("remote-invoke", "headers-client-context", "remote-invoke/arn-text", s)
    s = load("remote-invoke/arn-text")
    s["args"] += ["--tenant-id", "tenant-1"]
    s["request_headers"] = True
    write("remote-invoke", "headers-tenant-id", "remote-invoke/arn-text", s)
    s = load("remote-invoke/stream-text")
    s["request_headers"] = True
    write("remote-invoke", "headers-stream", "remote-invoke/stream-text", s)

    # A Kinesis stream given by ARN (`stream/<name>` resource part).
    s = load("remote-invoke/kinesis-text")
    s["args"] = ["remote", "invoke", "arn:aws:kinesis:us-east-1:123456789012:stream/MyStream",
                 "--event", '{"a": 1}', "--parameter", "PartitionKey=pk"]
    write("remote-invoke", "kinesis-by-arn", "remote-invoke/kinesis-text", s)
    # sync re-serializes overrides for its child build: a value with a space, an empty one.
    s = load("sync/overrides")
    i = s["args"].index("--parameter-overrides")
    s["args"][i + 1] = 'Suffix="a b"'
    write("sync", "overrides-space", "sync/overrides", s)
    s = load("sync/overrides")
    s["args"][i + 1] = 'Suffix=""'
    write("sync", "overrides-empty", "sync/overrides", s)

    # samconfig for commands whose author cases have none.
    for base, group, section, args, toml in [
        ("logs/stack-name", "logs", "logs", ["logs", "-n", "HelloFunction",
         "-s", "2024-01-01 00:00:00", "-e", "2024-01-01 01:00:00"],
         'stack_name = "m2-stack"\n'),
        ("remote-invoke/stack-logical-json", "remote-invoke", "remote_invoke", None,
         'output = "text"\n'),
        ("list-stack-outputs/outputs", "list-stack-outputs", "list_stack_outputs",
         ["list", "stack-outputs"], 'stack_name = "m2-stack"\noutput = "json"\n'),
        ("remote-execution-get/summary", "remote-execution-get", "remote_execution_get",
         None, 'format = "json"\n'),
        ("traces/trace-id", "traces", "traces", None, 'output = "json"\n'),
    ]:
        s = load(base)
        if args is not None:
            s["args"] = args
        cfg = f'version = 0.1\n[default.{section}.parameters]\n{toml}'
        write(group, f"samconfig-{base.split('/')[1]}", base, s, {"samconfig.toml": cfg})


if __name__ == "__main__":
    main()
