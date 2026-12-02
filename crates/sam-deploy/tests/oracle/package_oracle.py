"""Golden generator for sam-deploy's packaging tests.

Runs upstream aws-sam-cli's own packaging code (`PackageContext._export`, the real
`S3Uploader`/`ECRUploader`/`Template` classes) over upstream's package test templates,
with S3, ECR and Docker replaced by in-process stubs. Nothing talks to AWS: the boto3 S3
client is created with dummy credentials and never called (`file_exists` and the
transfer manager are stubbed).

Usage (from anywhere; needs the Python that has sam-cli's dependencies installed):

    PYTHONPATH=<upstream>/aws-sam-cli python3 package_oracle.py \
        <upstream>/aws-sam-cli <out-dir>

Writes, per template `<name>`:
  <name>.yaml        the packaged template (`yaml_dump`), or
  <name>.error       the error message when packaging fails
  <name>.uploads     one line per upload: `<key> <md5 of body> <size>`
and `zip-tree.zip`: `make_zip_with_lambda_permissions` of a fixed tree (see below).

    PYTHONPATH=<upstream>/aws-sam-cli python3 package_oracle.py --adversarial \
        <crate>/tests/fixtures/package-adversarial <crate>/tests/golden/package-adversarial

does the same for the adversarial corpus, once per `VARIANTS` entry (`<out>/<variant>/`).

    PYTHONPATH=<upstream>/aws-sam-cli python3 package_oracle.py --language-extensions \
        <upstream>/aws-sam-cli <crate>/tests/golden/package-langext

packages with `language_extensions=True` (see `LANGEXT_BUILDCMD`).

Do not run it with `python3 -I`: isolated mode ignores PYTHONPATH and imports whatever
samcli is installed; the script refuses anything but 1.174.1.
"""

import base64
import hashlib
import os
import shutil
import sys
import tempfile

# Isolation that does not depend on the caller: botocore must never open ~/.aws or see
# the caller's credentials or profile. Set before anything imports botocore.
for _var in (
    "AWS_PROFILE",
    "AWS_DEFAULT_PROFILE",
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "AWS_SECURITY_TOKEN",
):
    os.environ.pop(_var, None)
os.environ["AWS_CONFIG_FILE"] = os.devnull
os.environ["AWS_SHARED_CREDENTIALS_FILE"] = os.devnull
os.environ["AWS_EC2_METADATA_DISABLED"] = "true"
os.environ["AWS_ACCESS_KEY_ID"] = "testing"
os.environ["AWS_SECRET_ACCESS_KEY"] = "testing"
os.environ["AWS_DEFAULT_REGION"] = "us-east-1"

# The pinned upstream checkouts first on sys.path, or exit (scripts/upstream_pins.py).
sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "..", "..", "..", "scripts"))
import upstream_pins  # noqa: E402

upstream_pins.pin()

import samcli  # noqa: E402

assert samcli.__version__ == "1.174.1", (
    f"samcli {samcli.__version__} from {samcli.__file__}: put the 1.174.1 checkout on "
    "PYTHONPATH and run without -I"
)

import boto3  # noqa: E402

from samcli.commands.package.package_context import PackageContext
from samcli.lib.package.code_signer import CodeSigner
from samcli.lib.package.ecr_uploader import ECRUploader
from samcli.lib.package.s3_uploader import S3Uploader
from samcli.lib.package.uploaders import Uploaders
from samcli.lib.package import utils as pkg_utils
from samcli.lib.utils.boto_utils import get_boto_config_with_user_agent

BUCKET = "sam-rs-bucket"
PREFIX = "prefix"
REGION = "us-east-1"
IMAGE_REPO = "123456789012.dkr.ecr.us-east-1.amazonaws.com/sam-rs-repo"
IMAGE_ID = "sha256:" + "0123456789abcdef" * 4


class Future:
    def result(self):
        return None


class FakeTransfer:
    def __init__(self, log):
        self.log = log

    def upload(self, file_name, bucket, key, extra_args, subscribers=None):
        with open(file_name, "rb") as f:
            data = f.read()
        self.log.append((key, hashlib.md5(data).hexdigest(), len(data)))
        return Future()


class FakeEcr:
    def get_authorization_token(self):
        token = base64.b64encode(b"AWS:password").decode()
        return {"authorizationData": [{"authorizationToken": token, "proxyEndpoint": "https://123456789012.dkr.ecr.us-east-1.amazonaws.com"}]}


class FakeImage:
    id = IMAGE_ID

    def tag(self, repository, tag):
        return True


class FakeImages:
    def get(self, name):
        return FakeImage()


class FakeApi:
    def push(self, **kwargs):
        return iter([])


class FakeDocker:
    images = FakeImages()
    api = FakeApi()

    def login(self, **kwargs):
        return None


def make_tree(root):
    """One file and at most one subdirectory per directory, so os.walk order does not
    depend on the file system."""
    os.makedirs(os.path.join(root, "pkg", "sub"))
    files = {
        "app.py": b"def handler(event, context):\n    return {'statusCode': 200}\n",
        "pkg/requirements.txt": b"requests==2.31.0\n" * 50,
        "pkg/sub/run.sh": b"#!/bin/sh\necho hi\n",
    }
    for rel, data in files.items():
        with open(os.path.join(root, rel), "wb") as f:
            f.write(data)
    os.chmod(os.path.join(root, "app.py"), 0o644)
    os.chmod(os.path.join(root, "pkg/requirements.txt"), 0o600)
    os.chmod(os.path.join(root, "pkg/sub/run.sh"), 0o755)


def export_all(
    data_dir, out_dir, prefix=PREFIX, use_json=False, force=False, skip=(), placeholder=False,
    names=None, language_extensions=False, parameter_overrides=None,
):
    """`PackageContext._export` every template in `data_dir` into `out_dir`.

    `names` (paths relative to `data_dir`) overrides the top-level listing; a `/` in a
    name is spelled `__` in the golden file name."""
    os.makedirs(out_dir, exist_ok=True)
    os.chdir(data_dir)
    if names is None:
        names = sorted(
            n
            for n in os.listdir(data_dir)
            if n.endswith((".yaml", ".json")) and os.path.isfile(n) and n not in skip
        )
    # The client PackageContext.run builds (region inside the s3v4 config, so the
    # endpoint is regional), with dummy credentials. It is never called.
    s3_client = boto3.client(
        "s3",
        aws_access_key_id="testing",
        aws_secret_access_key="testing",
        config=get_boto_config_with_user_agent(signature_version="s3v4", region_name=REGION),
    )
    for name in names:
        log = []
        s3 = S3Uploader(s3_client, BUCKET, prefix, None, force, True)
        # HeadObject: only what this run already uploaded exists.
        s3.file_exists = lambda remote_path, log=log: any(k == remote_path for k, _, _ in log)
        s3.transfer_manager = FakeTransfer(log)
        ecr = ECRUploader(FakeDocker(), FakeEcr(), IMAGE_REPO, None, True)
        ctx = PackageContext(
            template_file=name, s3_bucket=BUCKET, image_repository=IMAGE_REPO, image_repositories=None,
            s3_prefix=prefix, kms_key_id=None, output_template_file=None, use_json=use_json,
            force_upload=force, no_progressbar=True, metadata=None, region=REGION, profile=None,
            language_extensions=language_extensions, parameter_overrides=parameter_overrides,
        )
        ctx.uploaders = Uploaders(s3, ecr)
        ctx.code_signer = CodeSigner(None, None)
        base = os.path.join(out_dir, name.replace("/", "__"))
        for ext in (".yaml", ".error"):
            if os.path.exists(base + ext):
                os.remove(base + ext)
        try:
            text = ctx._export(name, use_json)
            with open(base + ".yaml", "w") as f:
                f.write(text)
        except Exception as ex:  # noqa: BLE001 - record any failure as the expected error
            with open(base + ".error", "w") as f:
                # A temporary data dir is not reproducible: the test substitutes it too.
                f.write(str(ex).replace(data_dir, "<DATA>") if placeholder else str(ex))
        with open(base + ".uploads", "w") as f:
            for key, md5, size in log:
                f.write(f"{key} {md5} {size}\n")


# The adversarial corpus (`tests/fixtures/package-adversarial`, from the r3/deploy
# review): (variant, s3 prefix, use_json, force_upload). Only `base` packages the two
# generated heavy trees (many.yaml, big.yaml).
VARIANTS = [
    ("base", "prefix", False, False),
    ("noprefix", None, False, False),
    ("deepprefix", "a/b/日本", False, False),
    ("force", "prefix", False, True),
    ("json", "prefix", True, False),
    ("jsonforce", "prefix", True, True),
]
HEAVY = ("many.yaml", "big.yaml")


def big_blob():
    """20,000,000 incompressible bytes: MD5 in counter mode (same in package_golden.rs)."""
    return b"".join(hashlib.md5(str(i).encode()).digest() for i in range(1_250_000))


def prepare_adversarial(fixture, dest):
    """Copy the committed tree (symlinks kept) and add what git cannot hold or should
    not: an empty directory, 70,000 small files and a 20 MB blob."""
    shutil.copytree(fixture, dest, symlinks=True)
    os.makedirs(os.path.join(dest, "code", "odd", "emptydir"))
    for i in range(70_000):
        d = os.path.join(dest, "many", "d%03d" % (i // 1000))
        os.makedirs(d, exist_ok=True)
        with open(os.path.join(d, f"f{i}.txt"), "w") as f:
            f.write(str(i))
    os.makedirs(os.path.join(dest, "big"))
    with open(os.path.join(dest, "big", "blob.bin"), "wb") as f:
        f.write(big_blob())
    with open(os.path.join(dest, "big", "app.py"), "w") as f:
        f.write("def h(e,c): pass\n")


# `--language-extensions`: `sam package --language-extensions` over every package
# template (top level and `<dir>/template.yaml`) and the buildcmd Language Extensions
# projects. Goldens in `<out>/{package,buildcmd}/`.
LANGEXT_BUILDCMD = [
    "language-extensions.yaml",
    "language-extensions-dynamic-codeuri/template.yaml",
    "language-extensions-foreach-zipfile-dynamic/template.yaml",
    "language-extensions-foreach-zipfile-static/template.yaml",
    "language-extensions-nested-foreach-dynamic-codeuri/template.yaml",
    "language-extensions-zipfile-fnsub/template.yaml",
    "microvm-image-foreach/template.yaml",
]


def langext_package_names(data):
    names = [n for n in os.listdir(data) if n.endswith((".yaml", ".json")) and os.path.isfile(os.path.join(data, n))]
    names += [
        f"{d}/template.yaml" for d in os.listdir(data) if os.path.isfile(os.path.join(data, d, "template.yaml"))
    ]
    return sorted(names)


def main():
    if sys.argv[1] == "--language-extensions":
        upstream, out_dir = sys.argv[2], os.path.abspath(sys.argv[3])
        testdata = os.path.join(upstream, "tests", "integration", "testdata")
        data = os.path.join(testdata, "package")
        export_all(data, os.path.join(out_dir, "package"), names=langext_package_names(data), language_extensions=True)
        export_all(
            os.path.join(testdata, "buildcmd"), os.path.join(out_dir, "buildcmd"), names=LANGEXT_BUILDCMD,
            language_extensions=True,
        )
        return
    if sys.argv[1] == "--adversarial":
        fixture, out_dir = os.path.abspath(sys.argv[2]), os.path.abspath(sys.argv[3])
        # realpath: upstream reports resolved paths, and `<DATA>` must match them.
        tmp = os.path.realpath(tempfile.mkdtemp())
        try:
            data = os.path.join(tmp, "package")
            prepare_adversarial(fixture, data)
            for variant, prefix, use_json, force in VARIANTS:
                export_all(
                    data, os.path.join(out_dir, variant), prefix, use_json, force,
                    skip=() if variant == "base" else HEAVY, placeholder=True,
                )
        finally:
            shutil.rmtree(tmp)
        return
    upstream, out_dir = sys.argv[1], os.path.abspath(sys.argv[2])
    export_all(os.path.join(upstream, "tests", "integration", "testdata", "package"), out_dir)

    tree = tempfile.mkdtemp()
    try:
        src = os.path.join(tree, "src")
        os.makedirs(src)
        make_tree(src)
        z = pkg_utils.make_zip_with_lambda_permissions(os.path.join(tree, "out"), src)
        shutil.copyfile(z, os.path.join(out_dir, "zip-tree-lambda.zip"))
        z = pkg_utils.make_zip(os.path.join(tree, "out2"), src)
        shutil.copyfile(z, os.path.join(out_dir, "zip-tree-plain.zip"))
        from samcli.lib.utils.hash import dir_checksum

        with open(os.path.join(out_dir, "zip-tree.md5"), "w") as f:
            f.write(dir_checksum(src) + "\n")
    finally:
        shutil.rmtree(tree)


if __name__ == "__main__":
    main()
