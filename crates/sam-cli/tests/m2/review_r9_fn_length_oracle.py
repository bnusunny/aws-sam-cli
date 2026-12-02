"""Review r9/langext-build: where does `Fn::Length: !Ref <CommaDelimitedList>` become 1 in
upstream aws-sam-cli 1.174.1? Calls upstream's own expansion (no sam CLI, no AWS) with the
parameter shapes the local-invoke path can hand it.

    PYTHONPATH=<upstream>/aws-sam-cli unshare -rn python3 review_r9_fn_length_oracle.py
"""
import os

for _v in list(os.environ):
    if _v.startswith("AWS_"):
        os.environ.pop(_v)
os.environ["AWS_CONFIG_FILE"] = os.devnull
os.environ["AWS_SHARED_CREDENTIALS_FILE"] = os.devnull
os.environ["AWS_EC2_METADATA_DISABLED"] = "true"
os.environ["AWS_ACCESS_KEY_ID"] = "testing"
os.environ["AWS_SECRET_ACCESS_KEY"] = "testing"
os.environ["AWS_DEFAULT_REGION"] = "us-east-1"

# The pinned upstream checkouts first on sys.path, or exit (scripts/upstream_pins.py).
import sys  # noqa: E402

sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "..", "..", "..", "scripts"))
import upstream_pins  # noqa: E402

upstream_pins.pin()

import copy  # noqa: E402

from samcli.lib.cfn_language_extensions.sam_integration import expand_language_extensions  # noqa: E402

T = {
    "Transform": ["AWS::LanguageExtensions", "AWS::Serverless-2016-10-31"],
    "Parameters": {"Names": {"Type": "CommaDelimitedList", "Default": "Alpha,Beta"}},
    "Resources": {
        "Fn::ForEach::W": ["Name", {"Ref": "Names"}, {"${Name}F": {
            "Type": "AWS::Serverless::Function",
            "Properties": {"Environment": {"Variables": {"COUNT": {"Fn::Length": {"Ref": "Names"}}}}}}}],
        "Direct": {"Type": "AWS::Serverless::Function",
                   "Properties": {"Environment": {"Variables": {"N": {"Fn::Length": ["a", "b"]}}}}},
    },
}
for label, params in [
    ("no parameter values (Default used)", {}),
    ("string value 'Alpha,Beta' (as sam passes Defaults)", {"Names": "Alpha,Beta"}),
    ("list value ['Alpha','Beta']", {"Names": ["Alpha", "Beta"]}),
]:
    r = expand_language_extensions(copy.deepcopy(T), params, enabled=True)
    res = r.expanded_template["Resources"]
    print(f"{label}: AlphaF COUNT = {res['AlphaF']['Properties']['Environment']['Variables']['COUNT']!r}; "
          f"literal list = {res['Direct']['Properties']['Environment']['Variables']['N']!r}")

# The path `sam local invoke --language-extensions` takes: SamLocalStackProvider.get_stacks
# on the M2 Docker case's template, then the function's Environment as the provider holds it,
# then the env vars sam local hands the container (EnvironmentVariables.resolve()).
import sys  # noqa: E402

from samcli.lib.providers.sam_function_provider import SamFunctionProvider  # noqa: E402
from samcli.lib.providers.sam_stack_provider import SamLocalStackProvider  # noqa: E402
from samcli.local.lambdafn.env_vars import EnvironmentVariables  # noqa: E402

if len(sys.argv) > 1:
    stacks, _ = SamLocalStackProvider.get_stacks(sys.argv[1], language_extensions_enabled=True)
    print("expanded Environment:", stacks[0].template_dict["Resources"]["BetaFunction"]["Properties"]["Environment"])
    fn = SamFunctionProvider(stacks).get("BetaFunction")
    print("provider environment:", fn.environment)
    ev = EnvironmentVariables(variables=fn.environment["Variables"])
    print("container env:", {k: v for k, v in ev.resolve().items() if k in ("WORKER", "COUNT")})

# Bisect: the same expansion with the pseudo parameters get_stacks adds, and with the template
# loaded from YAML.
from samcli.lib.intrinsic_resolver.intrinsics_symbol_table import IntrinsicsSymbolTable  # noqa: E402

pseudo = dict(IntrinsicsSymbolTable.DEFAULT_PSEUDO_PARAM_VALUES)
r = expand_language_extensions(copy.deepcopy(T), pseudo, enabled=True)
print("dict template + pseudo params: COUNT =",
      r.expanded_template["Resources"]["AlphaF"]["Properties"]["Environment"]["Variables"]["COUNT"])
if len(sys.argv) > 1:
    from samcli.commands._utils.template import get_template_data  # noqa: E402

    t = get_template_data(sys.argv[1])
    print("YAML Parameters:", dict(t["Parameters"]["Names"]))
    for label, p in [("YAML template, no params", {}), ("YAML template + pseudo params", pseudo)]:
        r = expand_language_extensions(copy.deepcopy(t), p, enabled=True)
        print(f"{label}: COUNT =",
              r.expanded_template["Resources"]["BetaFunction"]["Properties"]["Environment"]["Variables"]["COUNT"])
