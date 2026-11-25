"""Run argv lists through upstream sam's click parsers; the reference for tests/parse_suite.rs.

Usage (from crates/sam-cli):
    PYTHONPATH=<aws-sam-cli v1.174.1> python3 tools/parse_probe.py tests/fixtures/parse-cases.json \
        > tests/fixtures/parse-suite-1.174.1.json

For each case: walk `sam` to the leaf command, run its click `OptionParser` (with upstream's
`OptionNargs` patching) on the remaining argv, then `consume_value` per parameter, which
applies click's env-var lookup and splitting. Only values from the command line or the
environment are recorded, with click's type cast for int/bool/choice/string (other types,
including samcli's custom ones, stay as the raw strings / token tuples the parser produced).
No command callback, context callback or `handle_parse_result` runs, so this is parse
behaviour only. A click usage error (exit 2) is recorded as `{"exit": 2}`.
"""
import json
import os
import sys

import click
from click.core import ParameterSource
from samcli.cli.context import Context as SamCtx
from samcli.cli.main import cli

CAST = (click.types.IntParamType, click.types.BoolParamType, click.Choice, click.types.StringParamType)


def plain(v):
    if isinstance(v, (tuple, list)):
        return [plain(x) for x in v]
    return v


def probe(case):
    saved = dict(os.environ)
    os.environ.update(case.get("env", {}))
    try:
        path = [a for a in case["argv"]]
        ctx = click.Context(cli, info_name="sam", obj=SamCtx())
        cmd = cli
        while isinstance(cmd, click.Group):
            name = path.pop(0)
            cmd = cmd.get_command(ctx, name)
            ctx = click.Context(cmd, parent=ctx, info_name=name, obj=ctx.obj)
        try:
            opts, largs, _ = cmd.make_parser(ctx).parse_args(args=path)
            if largs:
                raise click.UsageError(f"Got unexpected extra argument(s) {largs}")
            params, args = {}, {}
            for p in cmd.get_params(ctx):
                if not p.name or p.name == "help":
                    continue
                value, source = p.consume_value(ctx, opts)
                if isinstance(p, click.Argument):
                    if source == ParameterSource.COMMANDLINE and value not in (None, ()):
                        args[p.name] = plain(value)
                    continue
                if source not in (ParameterSource.COMMANDLINE, ParameterSource.ENVIRONMENT):
                    continue
                if isinstance(p.type, CAST):
                    value = p.type_cast_value(ctx, value)
                params[p.name] = [plain(value), source.name]
            return {"exit": 0, "params": params, "args": args}
        except click.UsageError as e:  # BadParameter, NoSuchOption, BadOptionUsage, ...
            return {"exit": 2, "error": e.format_message()}
    finally:
        os.environ.clear()
        os.environ.update(saved)


def main():
    from samcli import __version__

    cases = json.load(open(sys.argv[1]))
    out = {"version": __version__, "results": {c["id"]: probe(c) for c in cases}}
    json.dump(out, sys.stdout, indent=1, sort_keys=True)
    sys.stdout.write("\n")


if __name__ == "__main__":
    main()
