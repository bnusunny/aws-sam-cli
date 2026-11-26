"""Oracle for `sam init --tracing/--application-insights/--structured-logging`.

Renders every `template.yaml` in the aws-sam-cli-app-templates snapshot with its cookiecutter
defaults, runs samcli 1.174.1's template modifiers (ruamel round-trip) on it, and prints one JSON
object per line: {"name", "input", "tracing", "application_insights", "structured_logging", "all"}.
`all` applies the three in samcli's order (tracing, insights, logging). An output is null when the
modifier raised (samcli would crash too).

    python3 ruamel_modifiers_oracle.py <upstream dir> <scratch dir>

Touches no network and no AWS: it only reads files and writes one scratch file.
"""

import json
import os
import sys

UPSTREAM = sys.argv[1]
sys.path.insert(0, os.path.join(UPSTREAM, "aws-sam-cli"))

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


def apply(text, mods, scratch):
    with open(scratch, "w") as f:
        f.write(text)
    try:
        for m in mods:
            m(scratch).modify_template()
    except Exception:  # noqa: BLE001
        return None
    with open(scratch) as f:
        return f.read()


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
