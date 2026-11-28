# aws-lambda-rie (third-party, vendored binaries)

The Lambda Runtime Interface Emulator, prebuilt, copied byte for byte from AWS SAM CLI.

| file | sha256 | size |
|---|---|---|
| `aws-lambda-rie-x86_64` | `5ccd1df155e92aa3eb055e60fba492afdebf424626a7983b13a39aa5c2b71616` | 9334946 |
| `aws-lambda-rie-arm64` | `65ade4687c22c308ff7acac6974d088d8aafaadea59e61985a083bad86f921d2` | 8650914 |

- Project: aws-lambda-runtime-interface-emulator,
  [github.com/aws/aws-lambda-runtime-interface-emulator](https://github.com/aws/aws-lambda-runtime-interface-emulator),
  Copyright Amazon.com, Inc. or its affiliates. Licensed under the Apache License, Version 2.0
  (`LICENSE` here, the Apache-2.0 text as shipped in aws-sam-cli).
- Taken from: aws-sam-cli v1.174.1 (commit `1c7f80ac1dc0272f399860835c050e47448de17e`, see
  `third_party/UPSTREAM.lock`), files `samcli/local/rapid/aws-lambda-rie-x86_64` and
  `samcli/local/rapid/aws-lambda-rie-arm64`. The binaries report module
  `github.com/aws/aws-lambda-runtime-interface-emulator (devel)`, built with go1.26.10.
- Not modified. The files are stored here without the executable bit; sam-rs puts them in
  the rapid image's build context with mode 0755 (and the Dockerfile `chmod +x`es them).

The SHA-256 values above are also `RIE_SHA256` in `crates/sam-local/src/docker.rs`; a unit
test there asserts the embedded bytes hash to them, so the pin has one source of truth in code.

Used by `crates/sam-local` (cargo feature `bundled-rie`, on by default): both files are
embedded with `include_bytes!` and written straight from memory into the build context of the
rapid image (see `docker::find_rie` and `build_context`). Nothing is extracted to disk.

Statically linked Go modules and their licences: `THIRD-PARTY-LICENSES`, generated offline
from the binaries' Go buildinfo by `gen-third-party-licenses.sh` (licence texts come from the
local Go module cache; the ones not cached, and the RIE repo's own NOTICE, must be fetched
before any distribution).

To update: copy the two files from the new aws-sam-cli release's `samcli/local/rapid/`, update
`RIE_SHA256`, this table and `third_party/UPSTREAM.lock`, and rerun
`gen-third-party-licenses.sh`.
