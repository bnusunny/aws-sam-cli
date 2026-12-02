"""Dump the installed Python `sam` click tree as JSON (the M2 parity reference).

Usage: python3 dump_click.py > click-tree.json
   (against a source checkout: PYTHONPATH=<aws-sam-cli clone> python3 dump_click.py)

Shape: {"version": str, "commands": [CommandNode]} where every command and group in the
tree is listed (depth-first) with its options. `sam local generate-event` is emitted as a
leaf: its ~90 per-service subcommands are data-driven and counted as one leaf (milestones.md).
The Rust side (`cargo run -p sam-cli --example dump_cli`) emits the same shape.
"""
import json
import os
import sys
from pathlib import Path

# Never reach a real AWS account: dummy credentials, no IMDS, no config/credential files.
for _k in ("AWS_PROFILE", "AWS_DEFAULT_PROFILE", "AWS_SESSION_TOKEN", "AWS_SECURITY_TOKEN",
           "AWS_ROLE_ARN", "AWS_WEB_IDENTITY_TOKEN_FILE", "AWS_CONTAINER_CREDENTIALS_FULL_URI",
           "AWS_CONTAINER_CREDENTIALS_RELATIVE_URI"):
    os.environ.pop(_k, None)
os.environ.update({
    "AWS_ACCESS_KEY_ID": "testing",
    "AWS_SECRET_ACCESS_KEY": "testing",
    "AWS_EC2_METADATA_DISABLED": "true",
    "AWS_CONFIG_FILE": "/dev/null",
    "AWS_SHARED_CREDENTIALS_FILE": "/dev/null",
    "SAM_CLI_TELEMETRY": "0",
})

# The pinned upstream checkouts first on sys.path, or exit (scripts/upstream_pins.py).
sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "..", "..", "scripts"))
import upstream_pins  # noqa: E402

upstream_pins.pin()

import click
from samcli import __version__

assert __version__ == "1.174.1", __version__
from samcli.cli.context import Context as SamCtx
from samcli.cli.main import cli

from samcli.commands._utils.click_mutex import ClickMutex
from samcli.commands._utils.custom_options.option_nargs import OptionNargs
from samcli.commands.build.click_container import ContainerOptions

try:
    from samcli.commands._utils.custom_options.structured_output_option import StructuredOutputOption
except ImportError:  # older releases
    StructuredOutputOption = ()

HOME = str(Path.home())


def jsonable(v):
    """JSON for a click default, evaluated at import time on THIS machine. Values that only
    make sense on the dump machine are recorded symbolically, never as their repr."""
    if callable(v):
        return "<dynamic>"
    if isinstance(v, (tuple, list)):
        return [jsonable(x) for x in v]
    if isinstance(v, dict):
        return {str(k): jsonable(x) for k, x in v.items()}
    if v is sys.stdout:
        return "-"  # click.File's spelling of stdout
    if isinstance(v, Path):
        v = str(v)
    if isinstance(v, str) and (v == HOME or v.startswith(HOME + "/")):
        return {"$home": v[len(HOME) :].lstrip("/")}  # `Path.home() / ...`, resolved at runtime
    if isinstance(v, (str, int, float, bool)) or v is None:
        return v
    raise TypeError(f"default {v!r} has no JSON form; teach jsonable about it")


def constraint(p):
    """Parse-time checks of samcli's option classes (their `handle_parse_result`)."""
    if isinstance(p, ContainerOptions):
        return {"kind": "needs_use_container"}
    if isinstance(p, ClickMutex):
        return {
            "kind": "mutex",
            "required_param_lists": p.required_param_lists,
            "required_params_hint": p.required_params_hint,
            "incompatible_params": p.incompatible_params,
            "incompatible_params_hint": p.incompatible_params_hint,
        }
    return None


def type_info(p):
    t = p.type
    info = {"type": getattr(t, "name", type(t).__name__)}
    if isinstance(t, click.Choice):
        info["choices"] = [str(c) for c in t.choices]
        info["case_sensitive"] = bool(t.case_sensitive)
    return info


def option(p):
    longs = [o for o in p.opts if o.startswith("--")]
    shorts = [o for o in p.opts if not o.startswith("--")]
    envvar = p.envvar
    if isinstance(envvar, str):
        envvar = [envvar]
    d = {
        "name": p.name,
        "long": longs,
        "short": shorts,
        # click names the option in error hints by `opts` in declaration order (`'-r' / '--runtime'`).
        "short_first": bool(p.opts) and not p.opts[0].startswith("--"),
        "secondary": list(p.secondary_opts),
        "is_flag": bool(p.is_flag),
        "is_bool_flag": bool(getattr(p, "is_bool_flag", False)),
        "flag_value": jsonable(p.flag_value) if p.is_flag else None,
        "count": bool(getattr(p, "count", False)),
        "multiple": bool(p.multiple),
        "nargs": p.nargs,
        # OptionNargs: greedily takes every following token up to the next `-`-prefixed one.
        "nargs_greedy": isinstance(p, OptionNargs),
        "expose_value": bool(p.expose_value),
        "constraint": constraint(p),
        "required": bool(p.required),
        "hidden": bool(p.hidden),
        "envvar": list(envvar or []),
        "default": jsonable(p.default),
        "help": (p.help or "").strip(),
        "structured_output": isinstance(p, StructuredOutputOption) if StructuredOutputOption else False,
    }
    d.update(type_info(p))
    return d


def argument(p):
    d = {"name": p.name, "nargs": p.nargs, "required": bool(p.required)}
    d.update(type_info(p))
    return d


def walk(cmd, path, ctx, out):
    is_group = isinstance(cmd, click.Group) and path[-1:] != ["generate-event"]
    node = {
        "path": path,
        "group": is_group,
        "hidden": bool(getattr(cmd, "hidden", False)),
        "short_help": (cmd.short_help or "").strip(),
        "help": (cmd.help or "").strip(),
        "options": [option(p) for p in cmd.params if isinstance(p, click.Option)],
        "arguments": [argument(p) for p in cmd.params if isinstance(p, click.Argument)],
    }
    if is_group:
        node["subcommands"] = list(cmd.list_commands(ctx))
    out.append(node)
    if is_group:
        for n in cmd.list_commands(ctx):
            c = cmd.get_command(ctx, n)
            if c is not None:
                walk(c, path + [n], click.Context(c, parent=ctx, info_name=n, obj=ctx.obj), out)


out = []
walk(cli, [], click.Context(cli, info_name="sam", obj=SamCtx()), out)
json.dump({"version": __version__, "commands": out}, sys.stdout, indent=1, sort_keys=True)
sys.stdout.write("\n")
