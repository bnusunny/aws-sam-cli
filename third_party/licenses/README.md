# Licence texts sam-rs ships that its dependencies do not provide offline

`fetch.py` downloads every file here over HTTPS from the upstream source repository, at the
commit the linked or ported version's tag points to, and records it in `SOURCES` (path, URL,
ref, sha256). `fetch.py --check` re-downloads everything and compares. Do not edit the texts
by hand.

- `go/`: the Go standard library LICENSE at go1.26.10 and the licence files of the 13 Go
  modules statically linked into the embedded RIE binaries (v1.38). They are read by
  `third_party/aws-lambda-rie/gen-third-party-licenses.sh`. The RIE's own LICENSE and NOTICE
  are in `third_party/aws-lambda-rie/`.
- `crates/<name>-<version>/`: files a published crate does not ship, at the same relative
  paths. These are base64-simd and vsimd 0.8.0 and bollard-stubs 1.49.1-rc.28.4.0, which ship
  no licence file, and the aws-lc files that aws-lc-sys 0.47.0's LICENSE points at but does not
  ship: s2n-bignum (LICENSE, NOTICE), jitterentropy (LICENSE, LICENSE.bsd; aws-lc elects
  BSD-3-Clause), googletest and wycheproof test vectors (test-only, not linked).
- `ported/`: licences of the code sam-rs ports (see `NOTICE`): py27hash 1.0.2, CPython 3.7.17,
  PyYAML 6.0.3 and tomlkit 0.15.1.

`scripts/third-party-licenses.py` (run by `make dist`) fails if any file here is missing from
`SOURCES` or does not match its sha256, if a linked crate or Go module has no licence text, or
if a licence file points at a file that is neither shipped nor here.

## MSVC C runtime (open item for the Windows port)

Windows is not released yet. When the Windows port lands, its builds are planned to link the MSVC
C runtime statically (`+crt-static`: libcmt, libvcruntime, libucrt). This question must be
answered before then. Nothing here applies to the Linux and macOS releases.

- Microsoft documents static linking as a supported way to deploy the CRT. Sources: "C runtime
  (CRT) and C++ standard library (STL) .lib files"
  (https://learn.microsoft.com/en-us/cpp/c-runtime-library/crt-library-features) and
  "Universal CRT deployment"
  (https://learn.microsoft.com/en-us/cpp/windows/universal-crt-deployment), both read
  2026-12-02.
- Redistribution is governed by the Visual Studio license terms' "Distributable Code" section.
  "Redistributing Visual C++ files"
  (https://learn.microsoft.com/en-us/cpp/windows/redistributing-visual-cpp-files) limits
  distribution to licensed Visual Studio users. The REDIST list
  (https://learn.microsoft.com/en-us/visualstudio/releases/2022/redistribution) covers the
  runtime DLLs and merge modules and does not list the static `.lib` files.
- Neither page asks for a third-party notice or attribution text in the program.
- Not checked: the license terms themselves
  (https://visualstudio.microsoft.com/license-terms/vs2022-ga-community/). The page renders
  its text with JavaScript and could not be read from here. Also open: which Visual Studio
  edition and license apply to the compiler on GitHub's windows-latest and windows-11-arm
  images. No MSVC notice is added until someone reads those terms.
