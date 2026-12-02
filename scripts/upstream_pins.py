"""Pins the Python reference every oracle and harness compares sam-rs against.

    import upstream_pins
    upstream_pins.pin()           # or pin(<upstream dir>)

`pin` puts the upstream checkouts (aws-sam-cli 1.174.1, serverless-application-model
1.118.0, aws-lambda-builders 1.71.0) at the front of `sys.path`, then checks that each
package resolves to its checkout with the pinned `__version__`, and exits with an error
naming the package, version and path otherwise. Call it before the first import of samcli,
samtranslator or aws_lambda_builders.

Why: `PYTHONPATH=<upstream>/aws-sam-cli` alone lets `samtranslator` resolve to the
interpreter's site-packages (aws-sam-translator 1.113.0 on this host), so the oracles ran
samcli 1.174.1 on top of the wrong translator without noticing. The versions are read from
the package sources without importing them, so nothing runs before the caller's own
environment setup (dummy credentials before botocore is imported).

The upstream dir is the argument, else `SAM_UPSTREAM_DIR`, else the nearest ancestor
`upstream/` of this repository holding the three checkouts.
"""

import importlib.util
import os
import re
import sys

# (import name, checkout dir under the upstream dir, version)
PINS = (
    ("samcli", "aws-sam-cli", "1.174.1"),
    ("samtranslator", "serverless-application-model", "1.118.0"),
    ("aws_lambda_builders", "aws-lambda-builders", "1.71.0"),
)


def upstream_dir(pins=PINS):
    """`SAM_UPSTREAM_DIR`, else the nearest ancestor `upstream/` holding every checkout."""
    env = os.environ.get("SAM_UPSTREAM_DIR")
    if env:
        return env
    d = os.path.dirname(os.path.abspath(__file__))
    while True:
        cand = os.path.join(d, "upstream")
        if all(os.path.isdir(os.path.join(cand, c)) for _, c, _ in pins):
            return cand
        parent = os.path.dirname(d)
        if parent == d:
            sys.exit("upstream_pins: no upstream dir (set SAM_UPSTREAM_DIR)")
        d = parent


def _version(origin):
    with open(origin, encoding="utf-8") as f:
        m = re.search(r"^__version__ = [\"']([^\"']+)[\"']", f.read(), re.M)
    return m.group(1) if m else None


def _origin(name):
    mod = sys.modules.get(name)
    if mod is not None:
        return getattr(mod, "__file__", None)
    spec = importlib.util.find_spec(name)
    return spec.origin if spec else None


def check(upstream, pins=PINS):
    """Errors for every package that does not resolve to its pinned checkout and version."""
    errors = []
    for name, checkout, want in pins:
        root = os.path.realpath(os.path.join(upstream, checkout))
        origin = _origin(name)
        got = _version(origin) if origin and os.path.isfile(origin) else None
        inside = origin is not None and os.path.realpath(origin).startswith(root + os.sep)
        if got != want or not inside:
            errors.append(f"{name} {got} from {origin}, want {want} from {root}")
    return errors


def pin(upstream=None, pins=PINS):
    """Put the checkouts first on `sys.path` and exit (status 1) unless every pin holds."""
    upstream = os.path.abspath(upstream or upstream_dir(pins))
    dirs = [os.path.join(upstream, c) for _, c, _ in pins]
    real = {os.path.realpath(d) for d in dirs}
    sys.path[:] = dirs + [p for p in sys.path if not p or os.path.realpath(p) not in real]
    importlib.invalidate_caches()
    errors = check(upstream, pins)
    if errors:
        sys.exit("upstream_pins: wrong Python reference:\n  " + "\n  ".join(errors))
    return upstream
