"""Runs upstream aws-sam-cli 1.174.1's `sam` in-process, isolated from the caller's AWS setup.

    SAM_UPSTREAM_DIR=<upstream> unshare -rn python3 sam_oracle.py [--endpoint URL] -- <sam args>

`scripts/upstream_pins.py` puts the aws-sam-cli, serverless-application-model and
aws-lambda-builders checkouts first on sys.path and refuses any other version.

The M2 oracle (`crates/sam-cli/tests/m2/oracle.sh`) records each case's stdout, stderr and
exit code with it. Dummy credentials and region are set here, before botocore is imported,
so botocore never reads ~/.aws or the caller's credentials. `--endpoint` points every
client at the local AWS fake (127.0.0.1). Do not run with `python3 -I` (PYTHONPATH would be
ignored); the script refuses any samcli but 1.174.1.
"""

import os
import sys

for _var in list(os.environ):
    if _var.startswith("AWS_"):
        os.environ.pop(_var)
os.environ["AWS_CONFIG_FILE"] = os.devnull
os.environ["AWS_SHARED_CREDENTIALS_FILE"] = os.devnull
os.environ["AWS_EC2_METADATA_DISABLED"] = "true"
os.environ["AWS_ACCESS_KEY_ID"] = "testing"
os.environ["AWS_SECRET_ACCESS_KEY"] = "testing"
os.environ["AWS_DEFAULT_REGION"] = "us-east-1"
os.environ["SAM_CLI_TELEMETRY"] = "0"
# COLUMNS is kept: every caller clears the environment (the harness's `env_clear`, `env -i`),
# so it is set only by a case's own `env` (a `--help` case at another terminal width), which
# sam-rs gets too.

args = sys.argv[1:]
if args[:1] == ["--endpoint"]:
    os.environ["AWS_ENDPOINT_URL"] = args[1]
    args = args[2:]
# A case's own AWS config file (profiles for --profile cases), inside the case work dir.
if args[:1] == ["--aws-config"]:
    os.environ["AWS_CONFIG_FILE"] = args[1]
    args = args[2:]
# A case that checks the no-region path (botocore's NoRegionError): no default region.
if args[:1] == ["--no-region"]:
    os.environ.pop("AWS_DEFAULT_REGION")
    args = args[1:]
if args[:1] == ["--"]:
    args = args[1:]
# As the real `sam` entry point sees it (`sam docs` reads its sub-commands from sys.argv[2:]).
sys.argv = ["sam"] + args

# samcli 1.174.1, samtranslator 1.118.0 and aws_lambda_builders 1.71.0 from the upstream
# checkouts (SAM_UPSTREAM_DIR, which the harness sets), or exit: PYTHONPATH alone let
# samtranslator resolve to site-packages 1.113.0.
sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "..", "..", "..", "scripts"))
import upstream_pins  # noqa: E402

upstream_pins.pin()

import samcli  # noqa: E402

assert samcli.__version__ == "1.174.1", f"samcli {samcli.__version__} from {samcli.__file__}"

from samcli.cli.main import cli  # noqa: E402
import samcli.lib.utils.version_checker as _version_checker  # noqa: E402

# Upstream's check_newer_version runs after each command and GETs pypi.org (the per-case
# HOME has no ~/.aws-sam/metadata.json, so the check is always due). Turn it off so the
# oracle makes no non-loopback request, also outside the netns (oracle_docker.sh).
_version_checker._inform_newer_version = lambda *a, **k: None

import samcli.local.docker.durable_functions_emulator_container as _durable_emulator  # noqa: E402

# The durable emulator's `_pull_image_if_needed` asks the registry for the image digest
# (`is_image_current`, a Docker daemon call to public.ecr.aws) and pulls when it differs, even
# with --skip-pull-image. Tests never pull: treat the local image as current (sam-rs keeps an
# existing local image too). Cases list the image in `images`, so the harness checks it exists.
_durable_emulator.is_image_current = lambda *a, **k: True

from samcli.local.docker import platform_config as _platform_config  # noqa: E402

# Container runtime seams shared with sam-rs (sam_local::engine): the harness points the Finch
# socket at a path of its own (never the host's /var/run/finch.sock), and a case may set an
# administrator container preference, which upstream reads only from a macOS plist.
_finch_socket = os.environ.get("__SAM_RS_FINCH_SOCKET")
if _finch_socket is not None:
    for _handler in (_platform_config.LinuxHandler, _platform_config.MacOSHandler):
        _handler.get_finch_socket_path = lambda self, _s=_finch_socket: _s
_admin_preference = os.environ.get("__SAM_RS_ADMIN_CONTAINER_PREFERENCE")
if _admin_preference is not None:
    for _handler in (_platform_config.LinuxHandler, _platform_config.MacOSHandler):
        _handler._read_config = lambda self, _v=_admin_preference: _v

cli(args=args, prog_name="sam")
