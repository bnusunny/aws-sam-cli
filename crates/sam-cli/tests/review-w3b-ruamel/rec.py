"""Reviewer oracle: records upstream samcli 1.174.1 + ruamel.yaml 0.19.1 on ./inputs.

    env -i PATH=... HOME=<tmp> unshare -rn python3 -I rec.py <upstream dir> <scratch dir> [<inputs dir> <out.jsonl>]

Writes ./expected.jsonl: {"name", <variant>: {"out", "file", "exc", "warn", "pywarn"}} where
`out` is the file's bytes after the modifier(s) on success and `file` the file's bytes in any
case (latin-1 decoded, so bytes survive JSON), `exc` is
"<Class>: <message>" with the scratch path replaced by <PATH>. Each variant starts from the
input bytes; "all" runs tracing, application insights, structured logging in that order (the
order `sam init` applies them).

No network and no AWS: dummy credentials and an empty AWS config are set here, before samcli
and botocore are imported; run under `unshare -rn` with a throwaway HOME.
"""

import os

os.environ.update(
    AWS_ACCESS_KEY_ID="testing",
    AWS_SECRET_ACCESS_KEY="testing",
    AWS_SESSION_TOKEN="testing",
    AWS_CONFIG_FILE="/dev/null",
    AWS_SHARED_CREDENTIALS_FILE="/dev/null",
    AWS_EC2_METADATA_DISABLED="true",
)

import json  # noqa: E402
import logging  # noqa: E402
import signal  # noqa: E402
import sys  # noqa: E402
import warnings  # noqa: E402

HERE = os.path.dirname(os.path.abspath(__file__))
UP, SCR = os.path.abspath(sys.argv[1]), os.path.abspath(sys.argv[2])
INPUTS = sys.argv[3] if len(sys.argv) > 3 else os.path.join(HERE, "inputs")
DEST = sys.argv[4] if len(sys.argv) > 4 else os.path.join(HERE, "expected.jsonl")
assert os.environ["HOME"].startswith(SCR) or os.environ["HOME"].startswith("/tmp"), "use a throwaway HOME"
# The pinned upstream checkouts first on sys.path, or exit (scripts/upstream_pins.py).
sys.path.insert(0, os.path.join(HERE, "..", "..", "..", "..", "scripts"))
import upstream_pins  # noqa: E402

upstream_pins.pin(UP)

import ruamel.yaml  # noqa: E402
import samcli  # noqa: E402
from samcli.lib.init.template_modifiers.application_insights_template_modifier import (  # noqa: E402
    ApplicationInsightsTemplateModifier as AI,
)
from samcli.lib.init.template_modifiers.structured_logging_template_modifier import (  # noqa: E402
    StructuredLoggingTemplateModifier as SL,
)
from samcli.lib.init.template_modifiers.xray_tracing_template_modifier import (  # noqa: E402
    XRayTracingTemplateModifier as XR,
)

assert samcli.__version__ == "1.174.1" and ruamel.yaml.__version__ == "0.19.1"
VARIANTS = {"tracing": [XR], "application_insights": [AI], "structured_logging": [SL], "all": [XR, AI, SL]}

logs = []


class H(logging.Handler):
    def emit(self, r):
        logs.append(r.getMessage())


lg = logging.getLogger("samcli")
lg.addHandler(H(logging.WARNING))
lg.setLevel(logging.WARNING)
lg.propagate = False
os.makedirs(SCR, exist_ok=True)
PATH = os.path.join(SCR, "template.yaml")


class Timeout(Exception):
    pass


def _alarm(*_):
    raise Timeout("took over 20 s")


signal.signal(signal.SIGALRM, _alarm)


def run(raw, mods):
    with open(PATH, "wb") as f:
        f.write(raw)
    logs.clear()
    exc = None
    with warnings.catch_warnings(record=True) as ws:
        warnings.simplefilter("always")
        signal.alarm(int(os.environ.get("REC_ALARM", "20")))
        try:
            for m in mods:
                m(PATH).modify_template()
        except BaseException as e:  # noqa: BLE001
            exc = f"{type(e).__name__}: {e}".replace(PATH, "<PATH>")
        finally:
            signal.alarm(0)
    with open(PATH, "rb") as f:
        out = f.read()
    return {
        "out": out.decode("latin-1") if exc is None else None,
        # the file sam init leaves, also when a modifier fails (it may have written first)
        "file": out.decode("latin-1"),
        "exc": exc,
        "warn": list(logs),
        "pywarn": [f"{w.category.__name__}: {w.message}".replace(PATH, "<PATH>") for w in ws],
    }


import time  # noqa: E402

with open(DEST, "w") as dst:
    for name in sorted(os.listdir(INPUTS)):
        with open(os.path.join(INPUTS, name), "rb") as f:
            raw = f.read()
        row = {"name": name}
        for k, mods in VARIANTS.items():
            t0 = time.monotonic()
            row[k] = run(raw, mods)
            if len(sys.argv) > 4:
                row[k]["secs"] = round(time.monotonic() - t0, 3)
        dst.write(json.dumps(row, ensure_ascii=True) + "\n")
