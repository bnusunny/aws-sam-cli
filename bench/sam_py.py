"""Python sam 1.174.1 for the r19 benchmark: the M2 oracle (crates/sam-cli/tests/m2/sam_oracle.py)
run as is, after a version check of the translator and builders it will import.

    PYTHONPATH=<upstream>/aws-sam-cli:<upstream>/serverless-application-model \
        python3 sam_py.py [--endpoint URL] -- <sam args>

The oracle clears AWS_*, sets dummy credentials, AWS_CONFIG_FILE and
AWS_SHARED_CREDENTIALS_FILE=/dev/null and IMDS off before botocore is imported, asserts
samcli 1.174.1, and turns off the post-command PyPI version check. The versions below are
read from the package sources without importing them, so nothing runs before the oracle's
environment setup. Run only from bench/run.py (clean environment, temp HOME, `unshare -rn`).
"""

import importlib.util
import os
import re
import runpy
import sys

ORACLE = os.path.join(
    os.path.dirname(os.path.abspath(__file__)), "..", "crates", "sam-cli", "tests", "m2", "sam_oracle.py"
)
WANT = {"samcli": "1.174.1", "samtranslator": "1.118.0", "aws_lambda_builders": "1.71.0"}

for name, want in WANT.items():
    spec = importlib.util.find_spec(name)
    assert spec and spec.origin, f"{name} not found"
    with open(spec.origin, encoding="utf-8") as f:
        m = re.search(r'^__version__ = "([^"]+)"', f.read(), re.M)
    got = m.group(1) if m else None
    assert got == want, f"{name} {got} from {spec.origin}, want {want}"

sys.argv = [ORACLE] + sys.argv[1:]
runpy.run_path(ORACLE, run_name="__main__")
