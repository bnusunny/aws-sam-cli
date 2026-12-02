"""pytest plugin: record every library call upstream's own unit tests make.

Runs aws-sam-cli 1.174.1's `tests/unit/lib/cfn_language_extensions` unchanged, with the
library's entry points wrapped. Each outermost call (a call made by the test itself, not
by the library) whose arguments and result are plain JSON values is written as one line
of `tests/fixtures/unit_calls.jsonl`:

    {"test": <pytest node id>, "fn": <entry point>, "args": {...},
     "ok": true, "result": ..., "after": {...}}   or   "ok": false, "error": "<Class>: <str(e)>"

`unit_replay.rs` replays every line through the Rust API: the same inputs the upstream
test used, the same outputs / error text upstream produced (and asserted). Calls whose
inputs are not JSON (mocks, custom resolver classes, tuples, sets) are not recorded.

Run through `mini_pytest.py` (see its docstring for the command): the Python env with
samcli's dependencies has a pytest that cannot start (no `pluggy`). Under real pytest it
also works as a plugin (`-p record_unit_calls`, `LANGEXT_RECORD_OUT=<file>`).
"""

import copy
import dataclasses
import functools
import json
import os

for _var in ("AWS_PROFILE", "AWS_DEFAULT_PROFILE", "AWS_SESSION_TOKEN", "AWS_SECURITY_TOKEN"):
    os.environ.pop(_var, None)
os.environ["AWS_CONFIG_FILE"] = os.devnull
os.environ["AWS_SHARED_CREDENTIALS_FILE"] = os.devnull
os.environ["AWS_EC2_METADATA_DISABLED"] = "true"
os.environ["AWS_ACCESS_KEY_ID"] = "testing"
os.environ["AWS_SECRET_ACCESS_KEY"] = "testing"
os.environ["AWS_DEFAULT_REGION"] = "us-east-1"
os.environ["SAM_CLI_TELEMETRY"] = "0"

# The pinned upstream checkouts first on sys.path, or exit (scripts/upstream_pins.py);
# mini_pytest.py imports this module before any upstream test module.
import sys  # noqa: E402

sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "..", "..", "..", "scripts"))
import upstream_pins  # noqa: E402

upstream_pins.pin()

_DEPTH = [0]
_OUT = []
_SEEN = set()


class NotJson(Exception):
    pass


def plain(v):
    """A deep copy of v if it is a plain JSON value, else NotJson."""
    if v is None or isinstance(v, (bool, str)):
        return v
    if isinstance(v, int):
        return int(v)
    if isinstance(v, float):
        if v != v or v in (float("inf"), float("-inf")):
            raise NotJson
        return v
    if type(v) is list:
        return [plain(x) for x in v]
    if type(v) is dict:
        out = {}
        for k, x in v.items():
            if type(k) is not str:
                raise NotJson
            out[k] = plain(x)
        return out
    raise NotJson


def ctx_state(ctx):
    from samcli.lib.cfn_language_extensions.models import TemplateProcessingContext

    if type(ctx) is not TemplateProcessingContext:
        raise NotJson
    p = ctx.parsed_template
    pseudo = ctx.pseudo_parameters
    return {
        "fragment": plain(ctx.fragment),
        "parameter_values": plain(ctx.parameter_values),
        "pseudo": None if pseudo is None else plain(dataclasses.asdict(pseudo)),
        "mode": ctx.resolution_mode.value,
        "parsed": None if p is None else plain(dataclasses.asdict(p)),
        "resolved_conditions": plain(ctx.resolved_conditions),
        "evaluating": sorted(plain(list(ctx._evaluating_conditions))),
    }


def resolver_state(r):
    from samcli.lib.cfn_language_extensions import resolvers as R

    known = {c.__name__ for c in [
        R.ConditionResolver, R.FnIfResolver, R.FnRefResolver, R.FnBase64Resolver, R.FnJoinResolver,
        R.FnSplitResolver, R.FnSubResolver, R.FnSelectResolver, R.FnLengthResolver, R.FnFindInMapResolver,
        R.FnToJsonStringResolver]}
    if type(r) is not R.IntrinsicResolver:
        raise NotJson
    names = []
    for x in r._resolvers:
        if type(x).__name__ not in known or x.context is not r.context:
            raise NotJson
        names.append(type(x).__name__)
    return {"resolvers": names, "preserve": sorted(r._preserve_functions)}


def emit(rec):
    key = json.dumps(rec, sort_keys=True)
    if key in _SEEN:
        return
    _SEEN.add(key)
    _OUT.append(rec)


def record(fn_name, describe, after=None):
    """Wrap a callable; `describe(*a, **k)` returns the JSON args or raises NotJson."""

    def deco(f):
        @functools.wraps(f)
        def wrapper(*a, **k):
            if _DEPTH[0] > 0:
                return f(*a, **k)
            try:
                args = describe(*a, **k)
            except NotJson:
                args = None
            except Exception:  # noqa: BLE001 - odd arguments: just don't record
                args = None
            _DEPTH[0] += 1
            try:
                result = f(*a, **k)
            except Exception as e:
                _DEPTH[0] -= 1
                if args is not None:
                    emit({"test": os.environ.get("PYTEST_CURRENT_TEST", "").split(" ")[0], "fn": fn_name,
                          "args": args, "ok": False, "error": f"{type(e).__name__}: {e}"})
                raise
            _DEPTH[0] -= 1
            if args is not None:
                try:
                    rec = {"test": os.environ.get("PYTEST_CURRENT_TEST", "").split(" ")[0], "fn": fn_name,
                           "args": args, "ok": True, "result": plain(result)}
                    if after is not None:
                        rec["after"] = after(*a, **k)
                    emit(rec)
                except NotJson:
                    pass
            return result

        return wrapper

    return deco


def install():
    from samcli.lib.cfn_language_extensions import api, sam_integration, utils, serialization
    from samcli.lib.cfn_language_extensions import resolvers as R
    from samcli.lib.cfn_language_extensions.resolvers import base
    from samcli.lib.cfn_language_extensions.processors import foreach, parsing, resource_policy
    from samcli.lib.cfn_language_extensions.models import PseudoParameterValues, ResolutionMode

    def pseudo_json(p):
        if p is None:
            return None
        if type(p) is not PseudoParameterValues:
            raise NotJson
        return plain(dataclasses.asdict(p))

    def mode_json(m):
        if not isinstance(m, ResolutionMode):
            raise NotJson
        return m.value

    # api.process_template(template, parameter_values=None, pseudo_parameters=None, resolution_mode=PARTIAL)
    def d_process(template, parameter_values=None, pseudo_parameters=None, resolution_mode=ResolutionMode.PARTIAL):
        return {"template": plain(template), "parameters": plain(parameter_values),
                "pseudo": pseudo_json(pseudo_parameters), "mode": mode_json(resolution_mode)}

    api.process_template = record("process_template", d_process)(api.process_template)

    def d_sam(template, parameter_values=None, pseudo_parameters=None):
        return {"template": plain(template), "parameters": plain(parameter_values), "pseudo": pseudo_json(pseudo_parameters)}

    sam_integration.process_template_for_sam_cli = record("process_template_for_sam_cli", d_sam)(
        sam_integration.process_template_for_sam_cli)

    def d_expand(template, parameter_values=None, *, enabled):
        return {"template": plain(template), "parameters": plain(parameter_values), "enabled": bool(enabled)}

    orig_expand = sam_integration.expand_language_extensions

    def expand_json(template, parameter_values=None, *, enabled):
        r = orig_expand(template, parameter_values, enabled=enabled)
        return {
            "had_language_extensions": r.had_language_extensions,
            "expanded_template": r.expanded_template,
            "original_template": r.original_template,
            "dynamic_artifact_properties": [
                dict(dataclasses.asdict(p), outer_loops=[list(o) for o in p.outer_loops])
                for p in r.dynamic_artifact_properties],
        }

    # Record the JSON view; the real function still returns the dataclass.
    rec_expand = record("expand_language_extensions", d_expand)(expand_json)

    def expand_wrapper(template, parameter_values=None, *, enabled):
        if _DEPTH[0] == 0:
            try:
                rec_expand(template, parameter_values, enabled=enabled)
            except Exception:  # noqa: BLE001 - recorded; the real call raises again below
                pass
        return orig_expand(template, parameter_values, enabled=enabled)

    sam_integration.expand_language_extensions = expand_wrapper

    def simple(name, mod, fields):
        def d(*a, **k):
            vals = dict(zip(fields, a))
            vals.update(k)
            return {f: plain(vals.get(f)) for f in fields}

        setattr(mod, name, record(name, d)(getattr(mod, name)))

    simple("contains_loop_variable", sam_integration, ["value", "loop_variable"])
    simple("substitute_loop_variable", sam_integration, ["template_str", "loop_variable", "value"])
    simple("sanitize_resource_key_for_mapping", sam_integration, ["resource_key"])
    simple("resolve_collection", sam_integration, ["collection_value", "template", "parameter_values"])
    simple("resolve_parameter_collection", sam_integration, ["param_name", "template", "parameter_values"])
    simple("check_using_language_extension", sam_integration, ["template"])
    simple("derive_partition", utils, ["region"])
    simple("derive_url_suffix", utils, ["region"])
    simple("is_sam_generated_mapping", utils, ["mapping_name"])
    simple("is_foreach_key", utils, ["key"])
    simple("is_intrinsic_key", utils, ["key"])

    def d_ser(template, indent=2, sort_keys=False):
        return {"template": plain(template), "indent": indent, "sort_keys": bool(sort_keys)}

    serialization.serialize_to_json = record("serialize_to_json", d_ser)(serialization.serialize_to_json)

    def dyn_json(props):
        return [dict(dataclasses.asdict(p), outer_loops=[list(o) for o in p.outer_loops]) for p in props]

    orig_detect = sam_integration.detect_dynamic_artifact_properties

    def detect_json(template, parameter_values=None):
        return dyn_json(orig_detect(template, parameter_values))

    rec_detect = record("detect_dynamic_artifact_properties",
                        lambda template, parameter_values=None: {"template": plain(template),
                                                                 "parameters": plain(parameter_values)})(detect_json)

    def detect_wrapper(template, parameter_values=None):
        if _DEPTH[0] == 0:
            try:
                rec_detect(template, parameter_values)
            except Exception:  # noqa: BLE001
                pass
        return orig_detect(template, parameter_values)

    sam_integration.detect_dynamic_artifact_properties = detect_wrapper

    # IntrinsicResolver.resolve_value(value)
    def d_resolve(self, value):
        return {"resolver": resolver_state(self), "ctx": ctx_state(self.context), "value": plain(value)}

    def a_resolve(self, value):
        return {"resolved_conditions": plain(self.context.resolved_conditions)}

    base.IntrinsicResolver.resolve_value = record("resolve_value", d_resolve, a_resolve)(
        base.IntrinsicResolver.resolve_value)

    # <FnXResolver>.resolve(value) with a parent resolver that shares the context.
    for cls in [R.ConditionResolver, R.FnIfResolver, R.FnRefResolver, R.FnBase64Resolver, R.FnJoinResolver,
                R.FnSplitResolver, R.FnSubResolver, R.FnSelectResolver, R.FnLengthResolver, R.FnFindInMapResolver,
                R.FnToJsonStringResolver]:
        def d_fn(self, value, _cls=cls):
            if type(self) is not _cls:
                raise NotJson
            if self.parent is None:
                # No parent: arguments are not resolved further. Replayed as a resolver
                # with only this function registered, which is equivalent when nothing
                # nested is an intrinsic (`unit_replay.rs` checks that).
                return {"class": _cls.__name__, "resolver": None, "ctx": ctx_state(self.context),
                        "value": plain(value)}
            if self.parent.context is not self.context:
                raise NotJson
            return {"class": _cls.__name__, "resolver": resolver_state(self.parent), "ctx": ctx_state(self.context),
                    "value": plain(value)}

        def a_fn(self, value):
            return {"resolved_conditions": plain(self.context.resolved_conditions)}

        cls.resolve = record("resolver.resolve", d_fn, a_fn)(cls.resolve)

    # Processors: process_template(context) mutates the context.
    def proc(cls, name, describe_self):
        def d(self, context):
            return {"processor": describe_self(self), "ctx": ctx_state(context)}

        def a(self, context):
            return {"ctx": ctx_state(context)}

        cls.process_template = record(name, d, a)(cls.process_template)

    proc(parsing.TemplateParsingProcessor, "processor", lambda s: {"kind": "parsing"})

    def fe(s):
        r = s._intrinsic_resolver
        if type(s) is not foreach.ForEachProcessor:
            raise NotJson
        return {"kind": "foreach", "resolver": None if r is None else resolver_state(r)}

    proc(foreach.ForEachProcessor, "processor", fe)

    def pol(s):
        return {"kind": "policy", "policy": s.POLICY_NAME}

    proc(resource_policy.ResourcePolicyProcessor, "processor", pol)

    def irp(s):
        if type(s) is not api.IntrinsicResolverProcessor:
            raise NotJson
        return {"kind": "intrinsics", "resolver": resolver_state(s._resolver)}

    proc(api.IntrinsicResolverProcessor, "processor", irp)


def pytest_configure(config):
    install()


def pytest_unconfigure(config):
    out = os.environ["LANGEXT_RECORD_OUT"]
    with open(out, "w", encoding="utf-8") as fh:
        for r in _OUT:
            fh.write(json.dumps(r, ensure_ascii=False) + "\n")
