"""F7: `sam package --language-extensions --parameter-overrides Names=beta` (upstream
1.174.1) over tests/fixtures/review-langext/pkg-param-coll.yaml, goldens in
tests/golden/review-langext-overrides.

    env -i PATH=/usr/bin:/bin HOME=<scratch> LANG=C.UTF-8 PYTHONPATH=<upstream>/aws-sam-cli \
      unshare -rn python3.12 review_package_overrides_oracle.py <fixtures> <out>

Reuses package_oracle.export_all (dummy credentials via os.environ, stubbed S3/ECR).
"""

import os
import sys

sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "oracle"))

import package_oracle as po  # noqa: E402

# What `--parameter-overrides Names=beta` parses to (CfnParameterOverridesType).
OVERRIDES = {"Names": "beta"}

if __name__ == "__main__":
    fixtures, out = os.path.abspath(sys.argv[1]), os.path.abspath(sys.argv[2])
    po.export_all(
        fixtures, out, names=["pkg-param-coll.yaml"], language_extensions=True,
        parameter_overrides=OVERRIDES,
    )
