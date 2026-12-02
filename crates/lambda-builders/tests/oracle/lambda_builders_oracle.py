"""M3's Python reference: aws-lambda-builders 1.71.0's JSON-RPC entry point (what the
`lambda-builders` console script runs), from the upstream checkout.

    python3 lambda_builders_oracle.py <upstream dir>   < request.json

`lambda-builders-parity` runs it with the interpreter it found on PATH at startup. The
checkout goes first on sys.path and any other aws_lambda_builders (site-packages) is refused
(scripts/upstream_pins.py). The request comes on stdin, as the parity harness sends it.
"""

import os
import sys

sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "..", "..", "..", "scripts"))
import upstream_pins  # noqa: E402

upstream_pins.pin(sys.argv[1], [p for p in upstream_pins.PINS if p[0] == "aws_lambda_builders"])
# upstream's main() takes the request from argv[1] when there is one, so drop ours.
sys.argv = ["lambda-builders"]

from aws_lambda_builders.__main__ import main  # noqa: E402

sys.exit(main())
