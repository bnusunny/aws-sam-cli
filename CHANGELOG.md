# Changelog

Release tags are `sam-rs-v<version>`; assets are on the repository's GitHub Releases page.

## 0.1.1

Compatibility targets are unchanged: aws-sam-cli 1.174.1, aws-sam-translator 1.118.0 and
aws-lambda-builders 1.71.0. `sam --version` still prints the upstream version
(`SAM CLI, version 1.174.1`); `sam --info` reports the sam-rs version.

- **Faster translation of large REST APIs.** The Swagger editor's deep copies now share the
  subtrees a copy would not change, instead of cloning the whole document each time. For a
  template with an implicit API and 1,000 functions, a translate takes 3.1 s, against 19.5 s
  in 0.1.0 and 80 s in Python aws-sam-translator 1.118.0 (median of the `bench/deepcopy`
  runs; Python is a single run). Output is byte-identical to 0.1.0 on all 2,064 upstream
  translator cases (581 success templates x 3 partitions, plus 321 error templates).
  Peak memory at N = 1,000 (implicit API, one process): 34.8 MiB, against 49.3 MiB in 0.1.0
  and 103.3 MiB in Python (median peak RSS of 5 runs, `bench/deepcopy/run.sh rss`). Over the
  whole 2,064-case suite in one process: 65.6 MiB, against 65.1 MiB in 0.1.0.
- **Parity checks pin their Python reference.** The M2 (commands), M3 (build workflows) and
  M4 (local invoke) oracles now load aws-sam-cli 1.174.1, aws-sam-translator 1.118.0 and
  aws-lambda-builders 1.71.0 from the upstream checkouts and fail unless each reports that
  version (`scripts/upstream_pins.py`). Before, M2 ran against translator 1.113.0 from
  site-packages, M4 against sam 1.166.2, and M3's lambda-builders version was not checked.
  The M2 cases were re-recorded from the pinned oracle; no verdict changed (M2 37/37, M3 11/11,
  M4 6/6, as before).
- **Benchmark harness** in `bench/`: startup, `sam build`, memory, footprint and translator
  timings against Python sam 1.174.1, plus `bench/deepcopy` for translation time and peak
  memory against the number of functions. Measurement only; nothing in `bench/` ships.

## 0.1.0

First release. Rust port of aws-sam-cli 1.174.1 (aws-sam-translator 1.118.0,
aws-lambda-builders 1.71.0) for Linux (x86_64, arm64, static musl) and macOS (x86_64, arm64).
