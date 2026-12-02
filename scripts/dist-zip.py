#!/usr/bin/env python3
"""Write a reproducible zip of <stage>/<name>/ (used by scripts/dist.sh for Windows assets).

Usage: dist-zip.py <stage dir> <name> <output.zip> <SOURCE_DATE_EPOCH>

Entries are sorted, named with "/" separators under <name>/, stamped with the epoch (zip
cannot go below 1980) and given mode 0755 for .exe files, 0644 otherwise.
"""

import os
import sys
import time
import zipfile


def main():
    stage, name, out, epoch = sys.argv[1], sys.argv[2], sys.argv[3], int(sys.argv[4])
    stamp = max(time.gmtime(epoch)[:6], (1980, 1, 1, 0, 0, 0))
    files = []
    for dirpath, _, filenames in os.walk(os.path.join(stage, name)):
        for f in filenames:
            path = os.path.join(dirpath, f)
            files.append((os.path.relpath(path, stage).replace(os.sep, "/"), path))
    with zipfile.ZipFile(out, "w") as z:
        for arcname, path in sorted(files):
            info = zipfile.ZipInfo(arcname, stamp)
            info.external_attr = (0o100755 if arcname.endswith(".exe") else 0o100644) << 16
            info.compress_type = zipfile.ZIP_DEFLATED
            with open(path, "rb") as fh:
                z.writestr(info, fh.read(), compresslevel=9)


if __name__ == "__main__":
    main()
