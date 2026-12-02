"""M4's Python sam: aws-sam-cli 1.174.1 run as its `sam` console script runs it, with
samtranslator 1.118.0 and aws_lambda_builders 1.71.0, all three from the upstream checkouts
(scripts/upstream_pins.py exits on any other version or location).

    <python with samcli's dependencies> sam_py.py <sam args>

Only run.sh runs it; run.sh sets the dummy credentials, the app dir and telemetry off.
"""

import os
import sys

sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "..", "..", "..", "scripts"))
import upstream_pins  # noqa: E402

upstream_pins.pin()

from samcli.cli.main import cli  # noqa: E402

sys.argv[0] = "sam"
sys.exit(cli())
