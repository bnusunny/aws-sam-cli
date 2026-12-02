"""Dump how upstream `sam` 1.174.1 renders `--help` for every command and group.

Run it only through `dump_help.sh` (env -i, unshare -rn, a throwaway HOME):
    crates/sam-cli/tools/dump_help.sh   (writes src/help_data.json and
                                         tests/fixtures/help-rendered-1.174.1.json)

For each command the dump holds the calls its `format_help` makes on the click
`HelpFormatter` ("ops"), recorded at the top level only (what a formatter method calls on
itself is not recorded) and at a huge width, so the stream does not depend on the terminal:
`sam-cli`'s `help` module replays it with a Rust port of click's formatter at the real
width. The two width-dependent values samcli computes itself are kept symbolic:

- `get_short_help_str(limit)` returns a `\\0<n>\\0` token; `shorts[n]` holds the command's
  `short_help` / `help` and the limit as an offset from the formatter width;
- `sam package`'s rich table (`Table(width=max_content_width)` printed through the rich
  console, which crops each line at the console width): `Console.capture().get()` returns a
  `\\0r<n>\\0` token and `rich[n]` holds the uncropped capture;
- the formatter's `left_justification_length` is kept as the value it is clamped from
  (`min(want, width // 2 - indent_increment)`), or as `docs` (always `width // 2 - 2`).

The dump is recorded at two huge widths and must come out identical (else some other
width-dependent value leaked in). `rendered` also keeps upstream's real `get_help()` text at
a few `COLUMNS` values, for the Rust unit test that replays every command at those widths.

`sam docs <words>` is the same `DocsBaseCommand` page whatever the words (only the usage
line's program differs); it is dumped once, as `sam docs --help`.

`sam local generate-event`'s ~90 service groups and their events are not dumped: they are
plain click (`ServiceCommand`, `EventTypeSubCommand`) and `sam-cli` builds their ops from the
events library; one service and one event are rendered for the unit test.
"""
import inspect
import json
import os
import sys
from contextlib import contextmanager

for _k in list(os.environ):
    if _k.startswith("AWS_"):
        os.environ.pop(_k)
os.environ.update({
    "AWS_ACCESS_KEY_ID": "testing",
    "AWS_SECRET_ACCESS_KEY": "testing",
    "AWS_DEFAULT_REGION": "us-east-1",
    "AWS_EC2_METADATA_DISABLED": "true",
    "AWS_CONFIG_FILE": "/dev/null",
    "AWS_SHARED_CREDENTIALS_FILE": "/dev/null",
    "SAM_CLI_TELEMETRY": "0",
})
os.environ.pop("COLUMNS", None)
sys.argv_out = sys.argv[1:3]
sys.argv = ["sam"]

# The pinned upstream checkouts first on sys.path, or exit (scripts/upstream_pins.py).
sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "..", "..", "scripts"))
import upstream_pins  # noqa: E402

upstream_pins.pin()

import click  # noqa: E402

assert click.__version__ == "8.1.8", click.__version__
import samcli  # noqa: E402

assert samcli.__version__ == "1.174.1", samcli.__version__
import samcli.lib.utils.version_checker as _vc  # noqa: E402

_vc._inform_newer_version = lambda *a, **k: None
from samcli.cli.main import cli  # noqa: E402
from samcli.cli.context import Context as SamCtx  # noqa: E402

HUGE = 1_000_000
WIDTHS = [50, 80, 100, 145, 200]  # COLUMNS values for `rendered`

STATE = {"mode": None, "huge": HUGE, "ops": None, "shorts": None, "rich": None, "out": None, "fmt": None}


def row(r):
    if isinstance(r, tuple) and not hasattr(r, "_fields"):
        return [r[0], r[1] if len(r) > 1 else ""]
    return {
        "name": r.name,
        "text": r.text,
        "mods": [type(m).__name__ for m in (r.extra_row_modifiers or [])],
    }


class Recorder:
    """Stands in for the formatter: records each call, then forwards it."""

    def __init__(self, real, ops):
        self._real = real
        self._ops = ops

    def __getattr__(self, name):
        return getattr(self._real, name)

    def _rec(self, *op):
        self._ops.append(list(op))

    def write(self, s):
        self._rec("write", s)
        self._real.write(s)

    def write_usage(self, prog, args="", prefix=None):
        self._rec("usage", prog, args, prefix)
        self._real.write_usage(prog, args, prefix)

    def write_heading(self, heading):
        self._rec("heading", heading)
        self._real.write_heading(heading)

    def write_paragraph(self):
        self._rec("paragraph")
        self._real.write_paragraph()

    def write_text(self, text):
        self._rec("text", text)
        self._real.write_text(text)

    def write_dl(self, rows, col_max=30, col_spacing=2):
        rows = list(rows)
        self._rec("dl", [row(r) for r in rows], col_max, col_spacing)
        self._real.write_dl(rows, col_max=col_max, col_spacing=col_spacing)

    def write_rd(self, rows, col_max=30, col_spacing=2):
        rows = list(rows)
        self._rec("rd", [row(r) for r in rows], col_max, col_spacing)
        self._real.write_rd(rows, col_max=col_max, col_spacing=col_spacing)

    def write_text_rows(self, rows):
        rows = list(rows)
        self._rec("text_rows", [row(r) for r in rows])
        self._real.write_text_rows(rows)

    def indent(self):
        self._rec("indent")
        self._real.indent()

    def dedent(self):
        self._rec("dedent")
        self._real.dedent()

    @contextmanager
    def section(self, name):
        self._rec("section", name)
        with self._real.section(name):
            yield
        self._rec("end")

    @contextmanager
    def indented_section(self, name, extra_indents=0):
        self._rec("isection", name, extra_indents)
        with self._real.indented_section(name, extra_indents=extra_indents):
            yield
        self._rec("iend", extra_indents)

    @contextmanager
    def indentation(self):
        self._rec("indent")
        with self._real.indentation():
            yield
        self._rec("dedent")


_orig_get_help = click.Command.get_help
_orig_short = click.Command.get_short_help_str


def get_help(self, ctx):
    if STATE["mode"] == "render":
        STATE["out"] = _orig_get_help(self, ctx)
        return ""
    ctx.terminal_width = STATE["huge"]
    real = ctx.make_formatter()
    STATE["fmt"] = real
    ops = STATE["ops"] = []
    STATE["shorts"] = []
    STATE["rich"] = []
    self.format_help(ctx, Recorder(real, ops))
    return ""


def get_short_help_str(self, limit=45):
    if STATE["mode"] != "record":
        return _orig_short(self, limit)
    shorts = STATE["shorts"]
    shorts.append({
        "short_help": inspect.cleandoc(self.short_help) if self.short_help else None,
        "help": self.help,
        "deprecated": bool(self.deprecated),
        "offset": limit - STATE["huge"],
    })
    return f"\0{len(shorts) - 1}\0"


import rich.console  # noqa: E402

_orig_capture = rich.console.Console.capture


def capture(self):
    if STATE["mode"] != "record":
        return _orig_capture(self)
    console, cap = self, _orig_capture(self)

    class Uncropped:
        def __enter__(s):
            s.old = console._width
            console._width = STATE["huge"]
            cap.__enter__()
            return s

        def __exit__(s, *exc):
            try:
                return cap.__exit__(*exc)
            finally:
                console._width = s.old

        def get(s):
            STATE["rich"].append(cap.get())
            return f"\0r{len(STATE['rich']) - 1}\0"

    return Uncropped()


rich.console.Console.capture = capture
click.Command.get_help = get_help
click.Command.get_short_help_str = get_short_help_str


def run(args):
    """`sam <args>` in-process; returns the exit code (help exits 0)."""
    sys.argv = ["sam"] + args
    code = cli.main(args=list(args), prog_name="sam", standalone_mode=False)
    return 0 if code is None else code


def formatter_info(f):
    kind = type(f).__name__
    info = {"class": kind, "indent_increment": f.indent_increment}
    if kind == "DocsCommandHelpTextFormatter":
        info["ljust"] = "docs"
    elif hasattr(f, "left_justification_length"):
        info["ljust"] = f.left_justification_length
    return info


def record(args):
    out = []
    for huge in (HUGE, HUGE + 1000):
        STATE.update(mode="record", huge=huge, ops=None)
        assert run(args) == 0, args
        assert STATE["ops"] is not None, f"{args}: no help rendered"
        out.append({"formatter": formatter_info(STATE["fmt"]), "ops": STATE["ops"], "shorts": STATE["shorts"],
                    "rich": STATE["rich"]})
    assert out[0] == out[1], f"{args}: the ops depend on the width"
    return out[0]


def render(args, columns):
    os.environ["COLUMNS"] = str(columns)
    try:
        STATE.update(mode="render", out=None)
        assert run(args) == 0, args
        return STATE["out"]
    finally:
        os.environ.pop("COLUMNS", None)


def walk(cmd, path, ctx, out):
    out.append(path)
    if isinstance(cmd, click.Group) and path[-1:] not in (["generate-event"], ["docs"]):
        for n in cmd.list_commands(ctx):
            c = cmd.get_command(ctx, n)
            if c is not None:
                walk(c, path + [n], click.Context(c, parent=ctx, info_name=n, obj=ctx.obj), out)


paths = []
walk(cli, [], click.Context(cli, info_name="sam", obj=SamCtx()), paths)
commands = []
for p in paths:
    entry = {"path": p}
    entry.update(record(p + ["--help"]))
    entry["rendered"] = {str(c): render(p + ["--help"], c) for c in WIDTHS}
    commands.append(entry)

# Plain-click generate-event levels, rendered only (the unit test checks sam-cli's own ops).
samples = {}
for words in (["s3"], ["s3", "put"], ["alexa-smart-home", "smart-home-control-turn-off-request"]):
    args = ["local", "generate-event"] + words + ["--help"]
    samples[" ".join(words)] = {str(c): render(args, c) for c in WIDTHS}

ops_path, rendered_path = sys.argv_out
with open(ops_path, "w") as f:
    json.dump(
        {"version": samcli.__version__, "click": click.__version__,
         "commands": [{k: v for k, v in c.items() if k != "rendered"} for c in commands]},
        f, indent=None, sort_keys=True, ensure_ascii=False, separators=(",", ":"),
    )
    f.write("\n")
with open(rendered_path, "w") as f:
    json.dump(
        {"widths": WIDTHS, "commands": {" ".join(c["path"]): c["rendered"] for c in commands},
         "generate_event": samples},
        f, indent=1, sort_keys=True, ensure_ascii=False,
    )
    f.write("\n")
