"""Golden generator for sam-deploy's packaging tests.

Runs upstream aws-sam-cli's own packaging code (`PackageContext._export`, the real
`S3Uploader`/`ECRUploader`/`Template` classes) over upstream's package test templates,
with S3, ECR and Docker replaced by in-process stubs. Nothing talks to AWS: the boto3 S3
client is created with dummy credentials and never called (`file_exists` and the
transfer manager are stubbed).

Usage (from anywhere; needs the Python that has sam-cli's dependencies installed):

    PYTHONPATH=<upstream>/aws-sam-cli python3 -I package_oracle.py \
        <upstream>/aws-sam-cli <out-dir>

Writes, per template `<name>`:
  <name>.yaml        the packaged template (`yaml_dump`), or
  <name>.error       the error message when packaging fails
  <name>.uploads     one line per upload: `<key> <md5 of body> <size>`
and `zip-tree.zip`: `make_zip_with_lambda_permissions` of a fixed tree (see below).
"""

import base64
import hashlib
import os
import shutil
import sys
import tempfile

import boto3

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


def main():
    upstream, out_dir = sys.argv[1], sys.argv[2]
    os.makedirs(out_dir, exist_ok=True)
    data_dir = os.path.join(upstream, "tests", "integration", "testdata", "package")
    os.chdir(data_dir)
    names = sorted(
        n for n in os.listdir(data_dir) if n.endswith((".yaml", ".json")) and os.path.isfile(n)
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
        s3 = S3Uploader(s3_client, BUCKET, PREFIX, None, False, True)
        # HeadObject: only what this run already uploaded exists.
        s3.file_exists = lambda remote_path, log=log: any(k == remote_path for k, _, _ in log)
        s3.transfer_manager = FakeTransfer(log)
        ecr = ECRUploader(FakeDocker(), FakeEcr(), IMAGE_REPO, None, True)
        ctx = PackageContext(
            template_file=name, s3_bucket=BUCKET, image_repository=IMAGE_REPO, image_repositories=None,
            s3_prefix=PREFIX, kms_key_id=None, output_template_file=None, use_json=False,
            force_upload=False, no_progressbar=True, metadata=None, region=REGION, profile=None,
        )
        ctx.uploaders = Uploaders(s3, ecr)
        ctx.code_signer = CodeSigner(None, None)
        base = os.path.join(out_dir, name)
        for ext in (".yaml", ".error"):
            if os.path.exists(base + ext):
                os.remove(base + ext)
        try:
            text = ctx._export(name, False)
            with open(base + ".yaml", "w") as f:
                f.write(text)
        except Exception as ex:  # noqa: BLE001 - record any failure as the expected error
            with open(base + ".error", "w") as f:
                f.write(str(ex))
        with open(base + ".uploads", "w") as f:
            for key, md5, size in log:
                f.write(f"{key} {md5} {size}\n")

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
