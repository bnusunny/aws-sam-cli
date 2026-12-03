"""Oracle for `sam init --tracing/--application-insights/--structured-logging`.

Renders every `template.yaml` in the aws-sam-cli-app-templates snapshot with its cookiecutter
defaults, runs samcli 1.174.1's template modifiers (ruamel round-trip) on it, and prints one JSON
object per line: {"name", "input", "tracing", "application_insights", "structured_logging", "all"}.
`all` applies the three in samcli's order (tracing, insights, logging). Each result is
{"out": text or null, "err": "<Exception class>: <message>" or null, "warn": [warning lines]}.

    unshare -rn python3 -I ruamel_modifiers_oracle.py <upstream dir> <scratch dir>

Touches no network and no AWS: it only reads files and writes one scratch file. Dummy
credentials and an empty AWS config are set below, before samcli (and botocore) is imported,
so nothing it imports can pick up the caller's AWS setup.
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

UPSTREAM = sys.argv[1]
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


def render(path, ctx):
    with open(path) as f:
        src = f.read()
    env = jinja2.Environment(keep_trailing_newline=True)
    return env.from_string(src).render(cookiecutter=ctx)


class Capture(logging.Handler):
    """The modifiers' LOG.warning lines (the PyYAML sanity-check warning)."""

    def __init__(self):
        super().__init__(logging.WARNING)
        self.lines = []

    def emit(self, record):
        self.lines.append(record.getMessage())


CAP = Capture()
logging.getLogger("samcli").addHandler(CAP)
logging.getLogger("samcli").setLevel(logging.WARNING)


def apply(text, mods, scratch):
    with open(scratch, "w") as f:
        f.write(text)
    CAP.lines = []
    try:
        for m in mods:
            m(scratch).modify_template()
    except Exception as e:  # noqa: BLE001
        return {"out": None, "err": f"{type(e).__name__}: {e}", "warn": CAP.lines}
    with open(scratch) as f:
        return {"out": f.read(), "err": None, "warn": CAP.lines}


root = os.path.join(UPSTREAM, "aws-sam-cli-app-templates")
os.makedirs(sys.argv[2], exist_ok=True)
scratch = os.path.join(sys.argv[2], "template.yaml")
for dp, ds, fs in sorted(os.walk(root)):
    ds.sort()
    if ".git" in dp.split(os.sep) or "template.yaml" not in fs or "{{" not in os.path.basename(dp):
        continue
    cc_json = os.path.join(os.path.dirname(dp), "cookiecutter.json")
    if not os.path.isfile(cc_json):
        continue
    try:
        text = render(os.path.join(dp, "template.yaml"), context(cc_json))
    except Exception:  # noqa: BLE001
        continue
    rec = {"name": os.path.relpath(dp, root), "input": text}
    for k, mods in MODS.items():
        rec[k] = apply(text, mods, scratch)
    print(json.dumps(rec))
