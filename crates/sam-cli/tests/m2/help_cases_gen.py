"""Writes the r12 `--help` M2 cases into tests/m2/cases: `<command> --help` for every one of
the 37 commands, every group (filed under `root/`, as groups are not commands), the short
`-h`, a group run without a subcommand, several terminal widths (`COLUMNS`), and the order
of click's eager options.

    python3 crates/sam-cli/tests/m2/help_cases_gen.py
    SAM_UPSTREAM_DIR=... crates/sam-cli/tests/m2/oracle.sh help   # record from Python sam 1.174.1

Existing case.json files are left as they are.
"""

import json
import os

HERE = os.path.dirname(os.path.abspath(__file__))
CASES = os.path.join(HERE, "cases")

LEAVES = [
    "init", "validate", "build",
    "local callback fail", "local callback heartbeat", "local callback succeed",
    "local execution get", "local execution history", "local execution stop",
    "local generate-event", "local invoke", "local start-api", "local start-lambda",
    "package", "deploy", "delete", "logs", "publish", "traces", "sync",
    "pipeline bootstrap", "pipeline init",
    "list endpoints", "list resources", "list stack-outputs",
    "docs",
    "remote callback fail", "remote callback heartbeat", "remote callback succeed",
    "remote execution get", "remote execution history", "remote execution stop",
    "remote invoke",
    "remote test-event delete", "remote test-event get", "remote test-event list",
    "remote test-event put",
]
GROUPS = [
    "local", "local callback", "local execution", "pipeline", "list", "remote",
    "remote callback", "remote execution", "remote test-event",
]
assert len(LEAVES) == 37


def case(cmd_dir, name, spec, help=True):
    d = os.path.join(CASES, cmd_dir, name)
    path = os.path.join(d, "case.json")
    if os.path.exists(path):
        return
    os.makedirs(d, exist_ok=True)
    if help:  # the `help` marker: the run prints a help page
        spec = dict(spec, help=True)
    with open(path, "w") as f:
        json.dump(spec, f, indent=2)
        f.write("\n")


for leaf in LEAVES:
    case(leaf.replace(" ", "-"), "help", {"args": leaf.split() + ["--help"]})
for group in GROUPS:
    slug = group.replace(" ", "-")
    case("root", f"help-{slug}", {"args": group.split() + ["--help"]})

# `-h` (samcli's `help_option_names`) on a group and on a nested leaf.
case("root", "short-help-pipeline", {"args": ["pipeline", "-h"]})
case("remote-test-event-put", "short-help", {"args": ["remote", "test-event", "put", "-h"]})
# A group without a subcommand prints its help (click `no_args_is_help`).
case("root", "no-args-remote", {"args": ["remote"]})
# Help at a group level wins over the subcommand after it (click's eager callback).
case("root", "help-before-subcommand", {"args": ["local", "--help", "invoke"]})
# Root eager options: the first one given wins.
case("root", "version-before-help", {"args": ["--version", "--help"]}, help=False)
case("root", "help-before-version", {"args": ["--help", "--version"]})
# Help is eager, but click's parser still rejects an unknown option first (exit 2).
case("build", "help-unknown-option", {"args": ["build", "--help", "--no-such-option"]}, help=False)
# Help wins over a missing required option and over samconfig.
case("deploy", "help-with-other-options", {"args": ["deploy", "--stack-name", "x", "--help"]})

# Other terminal widths: COLUMNS is honoured (shutil.get_terminal_size); the formatter width
# is max(COLUMNS - 5, 60), and `sam package`'s rich table is cropped at COLUMNS itself.
for cols in ("120", "200"):
    case("build", f"help-columns-{cols}", {"args": ["build", "--help"], "env": {"COLUMNS": cols}})
case("root", "help-columns-50", {"args": ["--help"], "env": {"COLUMNS": "50"}})
case("root", "help-local-columns-100", {"args": ["local", "--help"], "env": {"COLUMNS": "100"}})
case("package", "help-columns-150", {"args": ["package", "--help"], "env": {"COLUMNS": "150"}})
case("package", "help-columns-90", {"args": ["package", "--help"], "env": {"COLUMNS": "90"}})
case("docs", "help-columns-120", {"args": ["docs", "local", "invoke", "--help"], "env": {"COLUMNS": "120"}})
case("local-generate-event", "help-service-columns-60",
     {"args": ["local", "generate-event", "s3", "--help"], "env": {"COLUMNS": "60"}})
case("local-generate-event", "help-event-columns-140",
     {"args": ["local", "generate-event", "apigateway", "aws-proxy", "--help"], "env": {"COLUMNS": "140"}})
