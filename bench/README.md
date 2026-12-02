# r19 benchmarks: sam-rs against Python sam 1.174.1

Measurement only; nothing here is shipped. The report is `analysis/r19-bench.md` in the
member directory (outside the repo).

| Section | Script | What |
|---|---|---|
| host | `run.sh host` | CPU, cores, load, kernel, binary hash |
| A | `run.sh startup` | `--version`, `--help`, `build --help`, `validate` on 3 translator inputs |
| B | `run.sh build` | `sam build` clean and `--cached` on 4 offline projects, outputs compared |
| C | (A and B) | max RSS from wait4(2), as GNU `time -v` reports it |
| D | `footprint.sh <data> [--installer]` | binary, archive, pip venv, official installer sizes |
| E | `run.sh translator` | E1 in-process loop over the 2,064 M1 cases, E2 one process per template |
| cold | `run.sh cold` | one first run after evicting the page cache (posix_fadvise DONTNEED) |

Prerequisites, with `CARGO_TARGET_DIR` inside the worktree:

```text
make release-musl
cargo build --release --locked -p sam-translator --example translate_bench
```

`run.sh` refuses the 01:25-01:45 UTC backup window and runs `run.py` under `unshare -rn`.
`run.py` gives every child a cleared environment: dummy credentials for sam-rs set in code,
Python sam through `sam_py.py` (the M2 oracle, which sets them in-process before botocore is
imported, plus version checks of samcli 1.174.1, samtranslator 1.118.0 and
aws-lambda-builders 1.71.0), and a temp HOME / `__SAM_CLI_APP_DIR` / TMPDIR under
`target/r19-bench-tmp`. It stats the real `~/.aws-sam` before and after and fails if anything
changed. The translator drivers are `translator_py.py` (Python) and
`crates/sam-translator/examples/translate_bench.rs` (Rust), both with M1's fixtures.
