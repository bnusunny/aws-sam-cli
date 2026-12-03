"""Records the W3b corpus expectations from upstream samcli 1.174.1 + ruamel.yaml 0.19.1.

    unshare -rn python3 -I record.py <upstream dir> <scratch dir>

Runs samcli's three template modifiers (and all three in samcli's order) on every file in
./inputs and writes ./recorded.jsonl, one object per input:
{"name", <variant>: {"ok", "out", "file", "exc", "warn", "pywarn"}}. `exc` is "<Class>: <message>"
with the scratch file path replaced by <PATH>; `warn` are samcli's LOG.warning lines;
`pywarn` are Python `warnings` raised (category and message), which sam init prints to stderr.

Touches no network and no AWS: dummy credentials and an empty AWS config are set before samcli
(and botocore) is imported, and it is meant to run under `unshare -rn`.
"""

import os

os.environ["AWS_ACCESS_KEY_ID"] = "testing"
os.environ["AWS_SECRET_ACCESS_KEY"] = "testing"
os.environ["AWS_SESSION_TOKEN"] = "testing"
os.environ["AWS_CONFIG_FILE"] = "/dev/null"
os.environ["AWS_SHARED_CREDENTIALS_FILE"] = "/dev/null"
os.environ["AWS_EC2_METADATA_DISABLED"] = "true"
for _k in ("AWS_PROFILE", "AWS_DEFAULT_PROFILE", "AWS_ROLE_ARN", "AWS_WEB_IDENTITY_TOKEN_FILE"):
    os.environ.pop(_k, None)

import json  # noqa: E402
import logging  # noqa: E402
import sys  # noqa: E402
import warnings  # noqa: E402

HERE = os.path.dirname(os.path.abspath(__file__))
UPSTREAM, SCRATCH_DIR = os.path.abspath(sys.argv[1]), os.path.abspath(sys.argv[2])
# The pinned upstream checkouts first on sys.path, or exit (scripts/upstream_pins.py).
sys.path.insert(0, os.path.join(HERE, "..", "..", "..", "..", "scripts"))
import upstream_pins  # noqa: E402

upstream_pins.pin(UPSTREAM)

import ruamel.yaml  # noqa: E402
import samcli  # noqa: E402

assert samcli.__version__ == "1.174.1", samcli.__version__
assert ruamel.yaml.__version__ == "0.19.1", ruamel.yaml.__version__

from samcli.lib.init.template_modifiers.application_insights_template_modifier import (  # noqa: E402
    ApplicationInsightsTemplateModifier,
)
from samcli.lib.init.template_modifiers.structured_logging_template_modifier import (  # noqa: E402
    StructuredLoggingTemplateModifier,
)
from samcli.lib.init.template_modifiers.xray_tracing_template_modifier import (  # noqa: E402
    XRayTracingTemplateModifier,
)

MODS = {
    "tracing": [XRayTracingTemplateModifier],
    "application_insights": [ApplicationInsightsTemplateModifier],
    "structured_logging": [StructuredLoggingTemplateModifier],
    "all": [XRayTracingTemplateModifier, ApplicationInsightsTemplateModifier, StructuredLoggingTemplateModifier],
}


class Capture(logging.Handler):
    def __init__(self):
        super().__init__(logging.WARNING)
        self.lines = []

    def emit(self, record):
        self.lines.append(record.getMessage())


CAP = Capture()
logging.getLogger("samcli").addHandler(CAP)
logging.getLogger("samcli").setLevel(logging.WARNING)
logging.getLogger("samcli").propagate = False

os.makedirs(SCRATCH_DIR, exist_ok=True)
SCRATCH = os.path.join(SCRATCH_DIR, "template.yaml")


def apply(raw, mods):
    with open(SCRATCH, "wb") as f:
        f.write(raw)
    CAP.lines = []
    with warnings.catch_warnings(record=True) as ws:
        warnings.simplefilter("always")
        try:
            for m in mods:
                m(SCRATCH).modify_template()
            ok, exc = True, None
        except Exception as e:  # noqa: BLE001
            ok, exc = False, f"{type(e).__name__}: {e}".replace(SCRATCH, "<PATH>")
    pyw = [f"{w.category.__name__}: {w.message}".replace(SCRATCH, "<PATH>") for w in ws]
    with open(SCRATCH, "rb") as f:
        left = f.read()
    out = left.decode() if ok else None
    # `file`: the bytes sam init leaves, also when a modifier fails after writing (latin-1
    # decoded, so any bytes survive JSON)
    return {"ok": ok, "out": out, "file": left.decode("latin-1"), "exc": exc, "warn": CAP.lines, "pywarn": pyw}


with open(os.path.join(HERE, "recorded.jsonl"), "w") as dst:
    for name in sorted(os.listdir(os.path.join(HERE, "inputs"))):
        with open(os.path.join(HERE, "inputs", name), "rb") as f:
            raw = f.read()
        row = {"name": name}
        for k, mods in MODS.items():
            row[k] = apply(raw, mods)
        dst.write(json.dumps(row, ensure_ascii=False) + "\n")
