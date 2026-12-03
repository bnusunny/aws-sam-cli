"""Review oracle: samcli 1.174.1 template modifiers (ruamel round trip) on arbitrary inputs.

    python3 -I oracle.py <upstream dir> <scratch dir> inputs <inputs dir>
    python3 -I oracle.py <upstream dir> <scratch dir> corpus

Prints one JSON object per line: {"name", "input_b64", <variant>: {"ok": bool, "out": str|None,
"exc": "Class: msg"|None, "warn": [log lines]}}.  Inputs are written to the scratch file as raw
bytes (CRLF/BOM preserved) so samcli's own open() decides how to read them.
"""

import os

# Dummy credentials before any samcli/botocore import (review safety rule).
os.environ["AWS_ACCESS_KEY_ID"] = "testing"
os.environ["AWS_SECRET_ACCESS_KEY"] = "testing"
os.environ["AWS_SESSION_TOKEN"] = "testing"
os.environ["AWS_CONFIG_FILE"] = "/dev/null"
os.environ["AWS_SHARED_CREDENTIALS_FILE"] = "/dev/null"
os.environ["AWS_EC2_METADATA_DISABLED"] = "true"

import base64  # noqa: E402
import json  # noqa: E402
import logging  # noqa: E402
import sys  # noqa: E402

UPSTREAM = sys.argv[1]
SCRATCH_DIR = sys.argv[2]
MODE = sys.argv[3]
# The pinned upstream checkouts first on sys.path, or exit (scripts/upstream_pins.py).
sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "..", "..", "..", "scripts"))
import upstream_pins  # noqa: E402

upstream_pins.pin(UPSTREAM)

import samcli  # noqa: E402

assert samcli.__version__ == "1.174.1", samcli.__version__

import jinja2  # noqa: E402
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
        super().__init__(logging.DEBUG)
        self.lines = []

    def emit(self, record):
        self.lines.append(record.getMessage())


CAP = Capture()
logging.getLogger("samcli").addHandler(CAP)
logging.getLogger("samcli").setLevel(logging.WARNING)
logging.getLogger("samcli").propagate = False

os.makedirs(SCRATCH_DIR, exist_ok=True)
SCRATCH = os.path.join(SCRATCH_DIR, "template.yaml")


def apply(raw: bytes, mods):
    with open(SCRATCH, "wb") as f:
        f.write(raw)
    CAP.lines = []
    try:
        for m in mods:
            m(SCRATCH).modify_template()
    except BaseException as e:  # noqa: BLE001
        return {"ok": False, "out": None, "exc": f"{type(e).__name__}: {e}"[:300], "warn": CAP.lines}
    with open(SCRATCH, "rb") as f:
        out = f.read()
    return {"ok": True, "out_b64": base64.b64encode(out).decode(), "exc": None, "warn": CAP.lines}


def emit(name, raw: bytes):
    rec = {"name": name, "input_b64": base64.b64encode(raw).decode()}
    for k, mods in MODS.items():
        rec[k] = apply(raw, mods)
    print(json.dumps(rec), flush=True)


def context(cc_json):
    with open(cc_json) as f:
        raw = json.load(f)
    env = jinja2.Environment()
    ctx = {}
    for k, v in raw.items():
        if isinstance(v, list):
            v = v[0] if v else ""
        if isinstance(v, str):
            v = env.from_string(v).render(cookiecutter=ctx)
        ctx[k] = v
    return ctx


if MODE == "inputs":
    d = sys.argv[4]
    for n in sorted(os.listdir(d)):
        with open(os.path.join(d, n), "rb") as f:
            emit(n, f.read())
elif MODE == "corpus":
    root = os.path.join(UPSTREAM, "aws-sam-cli-app-templates")
    for dp, ds, fs in sorted(os.walk(root)):
        ds.sort()
        if ".git" in dp.split(os.sep) or "template.yaml" not in fs or "{{" not in os.path.basename(dp):
            continue
        cc_json = os.path.join(os.path.dirname(dp), "cookiecutter.json")
        if not os.path.isfile(cc_json):
            continue
        try:
            with open(os.path.join(dp, "template.yaml")) as f:
                src = f.read()
            text = jinja2.Environment(keep_trailing_newline=True).from_string(src).render(cookiecutter=context(cc_json))
        except Exception as e:  # noqa: BLE001
            print(json.dumps({"skipped": os.path.relpath(dp, root), "why": str(e)}), file=sys.stderr)
            continue
        emit(os.path.relpath(dp, root), text.encode())
else:
    raise SystemExit("mode?")
