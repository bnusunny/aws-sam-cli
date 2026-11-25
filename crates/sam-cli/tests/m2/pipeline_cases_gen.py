"""Writes the M2 cases of `sam pipeline bootstrap` and `sam pipeline init` into tests/m2/cases.

    python3 crates/sam-cli/tests/m2/pipeline_cases_gen.py
    SAM_UPSTREAM_DIR=... crates/sam-cli/tests/m2/oracle.sh pipeline-   # record from Python sam 1.174.1

Every AWS call goes to the 127.0.0.1 fake. Profiles come only from the case's own
`aws-config` file (static dummy keys). Pipeline templates clone from the local snapshot of
aws-sam-cli-pipeline-init-templates through the harness's git URL rewrite (offline).
M2 markers already in a case.json are kept.
"""

import json
import os
import shutil

HERE = os.path.dirname(os.path.abspath(__file__))
CASES = os.path.join(HERE, "cases")
STAGE_TEMPLATE = os.path.join(
    HERE, "..", "..", "src", "commands", "pipeline", "stage_resources.yaml"
)
MARKERS = ("gap", "help", "divergence", "covers", "hand_recorded", "note")

# Dummy, static, test-only profile (never real credentials).
AWS_CONFIG = """[profile m2]
region = eu-west-1
aws_access_key_id = M2PROFILEKEY
aws_secret_access_key = m2-profile-secret
"""

ACCOUNT = "123456789012"
USER = f"arn:aws:iam::{ACCOUNT}:user/my-user"
EXEC_ROLE = f"arn:aws:iam::{ACCOUNT}:role/my-pipeline-exec"
CFN_ROLE = f"arn:aws:iam::{ACCOUNT}:role/my-cfn-exec"
BUCKET = "arn:aws:s3:::my-artifacts"
REPO = f"arn:aws:ecr:us-east-1:{ACCOUNT}:repository/my-repo"
CONFIG = ".aws-sam/pipeline/pipelineconfig.toml"
GH_URL = "https://token.actions.githubusercontent.com"
GH_PROVIDER = f"arn:aws:iam::{ACCOUNT}:oidc-provider/token.actions.githubusercontent.com"
GL_PROVIDER = f"arn:aws:iam::{ACCOUNT}:oidc-provider/gitlab.com"
BB_URL = "https://api.bitbucket.org/2.0/workspaces/ws/pipelines-config/identity/oidc"
BB_PROVIDER = f"arn:aws:iam::{ACCOUNT}:oidc-provider/api.bitbucket.org/2.0/workspaces/ws/pipelines-config/identity/oidc"


def stage_params(**kw):
    p = {
        "PipelineUserArn": "",
        "PipelineExecutionRoleArn": "",
        "CloudFormationExecutionRoleArn": "",
        "ArtifactsBucketArn": "",
        "CreateImageRepository": "false",
        "ImageRepositoryArn": "",
        "IdentityProviderThumbprint": "",
        "OidcClientId": "",
        "OidcProviderUrl": "",
        "UseOidcProvider": "false",
        "SubjectClaim": "",
        "CreateNewOidcProvider": "false",
    }
    p.update(kw)
    return p


def case(cmd, name, spec, files=None, stage_template=False):
    d = os.path.join(CASES, cmd, name)
    inp = os.path.join(d, "input")
    if os.path.isdir(inp):
        shutil.rmtree(inp)
    os.makedirs(inp)
    with open(os.path.join(inp, ".keep"), "w") as f:
        f.write("")
    if stage_template:
        shutil.copy(STAGE_TEMPLATE, os.path.join(inp, "stage_resources.yaml"))
    for rel, text in (files or {}).items():
        p = os.path.join(inp, rel)
        os.makedirs(os.path.dirname(p), exist_ok=True)
        with open(p, "w") as f:
            f.write(text)
    spec_path = os.path.join(d, "case.json")
    if os.path.exists(spec_path):
        with open(spec_path) as f:
            old = json.load(f)
        for k in MARKERS:
            if k in old and k not in spec:
                spec[k] = old[k]
    with open(spec_path, "w") as f:
        json.dump(spec, f, indent=2)
        f.write("\n")


def bootstrap(name, args, covers, stdin=None, files=None, **extra):
    spec = {
        "args": ["pipeline", "bootstrap"] + args,
        "aws": True,
        "files": [CONFIG],
        "covers": covers,
    }
    if stdin is not None:
        spec["stdin"] = stdin
    spec.update(extra)
    case("pipeline-bootstrap", name, spec, files=files, stage_template="managed_stacks" in extra)


NI = ["--no-interactive"]

# ---- non-interactive
bootstrap("create", NI + ["--stage", "dev", "--no-confirm-changeset"], ["mode:non-interactive", "mode:iam-create-user"])
bootstrap("confirm-yes", NI + ["--stage", "dev"], ["mode:confirm-changeset"], stdin="y\n")
bootstrap("confirm-no", NI + ["--stage", "dev"], ["mode:confirm-changeset", "error:confirm-declined"], stdin="n\n")
bootstrap("confirm-eof", NI + ["--stage", "dev"], ["error:prompt-eof"])
bootstrap("confirm-invalid", NI + ["--stage", "dev"], ["mode:confirm-changeset"], stdin="maybe\nyes\n")
bootstrap(
    "all-provided",
    NI + ["--stage", "prod", "--pipeline-user", USER, "--pipeline-execution-role", EXEC_ROLE,
          "--cloudformation-execution-role", CFN_ROLE, "--bucket", BUCKET, "--image-repository", REPO],
    ["mode:all-provided"],
)
bootstrap(
    "some-provided",
    NI + ["--stage", "beta", "--pipeline-user", USER, "--bucket", BUCKET, "--no-confirm-changeset"],
    ["mode:user-provided"],
)
bootstrap("create-image-repo", NI + ["--stage", "dev", "--create-image-repository", "--no-confirm-changeset"], ["mode:image-repository"])
bootstrap("image-repo-arn", NI + ["--stage", "dev", "--image-repository", REPO, "--no-confirm-changeset"], ["mode:image-repository"])
bootstrap("stage-sanitized", NI + ["--stage", "my_dev.stage", "--no-confirm-changeset"], ["mode:non-interactive"])
bootstrap("missing-stage", NI, ["error:missing-stage"])
bootstrap("bad-permissions-provider", NI + ["--stage", "dev", "--permissions-provider", "ldap"], ["error:bad-choice"])
bootstrap("region", NI + ["--stage", "dev", "--region", "eu-west-1", "--no-confirm-changeset"], [])
bootstrap(
    "profile",
    NI + ["--stage", "dev", "--profile", "m2", "--no-confirm-changeset"],
    [], files={"aws-config": AWS_CONFIG}, aws_config="aws-config", aws_access_keys=True,
)
bootstrap("profile-missing", NI + ["--stage", "dev", "--profile", "nope"], ["error:profile-missing"])
bootstrap(
    "samconfig",
    [],
    [],
    files={"samconfig.toml": 'version = 0.1\n[default.pipeline_bootstrap.parameters]\ninteractive = false\nstage = "fromcfg"\nconfirm_changeset = false\ncreate_image_repository = true\n'},
)
bootstrap(
    "config-env",
    ["--config-env", "ci"],
    [],
    files={"samconfig.toml": 'version = 0.1\n[ci.pipeline_bootstrap.parameters]\ninteractive = false\nstage = "ci"\nconfirm_changeset = false\n'},
)
bootstrap(
    "existing-pipelineconfig",
    NI + ["--stage", "prod", "--no-confirm-changeset"],
    ["mode:pipelineconfig-reuse"],
    files={CONFIG: f'version = 0.1\n[default.pipeline_bootstrap.parameters]\npipeline_user = "{USER}"\npermissions_provider = "AWS IAM"\n\n[dev.pipeline_bootstrap.parameters]\npipeline_execution_role = "{EXEC_ROLE}"\nregion = "us-east-1"\n'},
)
bootstrap(
    "update-stack",
    NI + ["--stage", "dev", "--create-image-repository", "--no-confirm-changeset"],
    ["mode:update-stack"],
    managed_stacks={"aws-sam-cli-managed-dev-pipeline-resources": {"template": "stage_resources.yaml", "parameters": stage_params()}},
)
bootstrap(
    "update-no-change",
    NI + ["--stage", "dev", "--no-confirm-changeset"],
    ["mode:update-stack", "error:no-updates"],
    managed_stacks={"aws-sam-cli-managed-dev-pipeline-resources": {"template": "stage_resources.yaml", "parameters": stage_params()}},
)
bootstrap(
    "unmanaged-stack",
    NI + ["--stage", "dev", "--no-confirm-changeset"],
    ["error:unmanaged-stack"],
    files={"other.yaml": "Resources:\n  B:\n    Type: AWS::S3::Bucket\n"},
    stacks={"aws-sam-cli-managed-dev-pipeline-resources": "other.yaml"},
)

# ---- OIDC (an existing IAM identity provider for the URL: no thumbprint download)
# Upstream replaces --oidc-provider with --cicd-provider (None when absent), so OIDC needs
# --cicd-provider; `oidc-provider-flag-only` pins that.
GH = ["--permissions-provider", "oidc", "--cicd-provider", "github-actions", "--oidc-provider-url", GH_URL,
      "--oidc-client-id", "sts.amazonaws.com", "--github-org", "my-org", "--github-repo", "my-repo",
      "--deployment-branch", "main"]
bootstrap(
    "oidc-provider-flag-only",
    NI + ["--stage", "dev", "--permissions-provider", "oidc", "--oidc-provider", "github-actions", "--oidc-provider-url", GH_URL,
          "--oidc-client-id", "sts.amazonaws.com", "--github-org", "o", "--github-repo", "r", "--deployment-branch", "main"],
    ["error:oidc-missing-provider"],
)
bootstrap("oidc-github", NI + ["--stage", "dev", "--no-confirm-changeset"] + GH, ["mode:oidc-github"], oidc_providers=[GH_PROVIDER])
bootstrap(
    "oidc-gitlab",
    NI + ["--stage", "dev", "--no-confirm-changeset", "--permissions-provider", "oidc", "--cicd-provider", "gitlab",
          "--oidc-provider-url", "https://gitlab.com", "--oidc-client-id", "https://gitlab.com",
          "--gitlab-group", "grp", "--gitlab-project", "proj", "--deployment-branch", "release"],
    ["mode:oidc-gitlab"], oidc_providers=[GL_PROVIDER],
)
bootstrap(
    "oidc-bitbucket",
    NI + ["--stage", "dev", "--no-confirm-changeset", "--permissions-provider", "oidc", "--cicd-provider", "bitbucket-pipelines",
          "--oidc-provider-url", BB_URL, "--oidc-client-id", "ari:cloud:bitbucket::workspace/abc",
          "--bitbucket-repo-uuid", "{1234-abcd}"],
    ["mode:oidc-bitbucket"], oidc_providers=[BB_PROVIDER],
)
bootstrap(
    "oidc-cicd-provider",
    NI + ["--stage", "dev", "--no-confirm-changeset", "--cicd-provider", "github-actions", "--permissions-provider", "oidc",
          "--oidc-provider-url", GH_URL, "--oidc-client-id", "sts.amazonaws.com", "--github-org", "o", "--github-repo", "r",
          "--deployment-branch", "main"],
    ["mode:cicd-provider"], oidc_providers=[GH_PROVIDER],
)
bootstrap(
    "oidc-missing-param",
    NI + ["--stage", "dev", "--permissions-provider", "oidc", "--cicd-provider", "github-actions", "--github-org", "o",
          "--github-repo", "r"],
    ["error:oidc-missing-parameter"],
)
bootstrap("oidc-missing-provider", NI + ["--stage", "dev", "--permissions-provider", "oidc"], ["error:oidc-missing-provider"])
bootstrap(
    "oidc-mutex",
    NI + ["--stage", "dev", "--permissions-provider", "oidc", "--github-org", "o", "--gitlab-group", "g"],
    ["error:mutex"],
)
bootstrap(
    "oidc-provider-requires",
    NI + ["--stage", "dev", "--permissions-provider", "oidc", "--oidc-provider", "gitlab", "--gitlab-group", "g"],
    ["error:mutex"],
)
bootstrap(
    "oidc-existing-stack",
    NI + ["--stage", "dev", "--no-confirm-changeset"] + GH,
    ["mode:oidc-github", "mode:update-stack"],
    oidc_providers=[GH_PROVIDER],
    managed_stacks={"aws-sam-cli-managed-dev-pipeline-resources": {"template": "stage_resources.yaml", "parameters": stage_params(
        UseOidcProvider="true", OidcProviderUrl=GH_URL, OidcClientId="sts.amazonaws.com", CreateNewOidcProvider="true",
        SubjectClaim="repo:my-org/my-repo:ref:refs/heads/main", IdentityProviderThumbprint="0123")}},
)
bootstrap(
    "oidc-new-provider",
    NI + ["--stage", "dev", "--no-confirm-changeset"] + GH,
    ["mode:oidc-new-provider"],
    note="no IAM identity provider for the URL: upstream downloads the provider's TLS thumbprint",
)

# ---- interactive
bootstrap(
    "interactive-iam",
    [],
    ["mode:interactive", "mode:iam-create-user"],
    stdin="dev\n1\n\n1\n\n\n\n\nn\n\ny\n",
)
bootstrap(
    "interactive-provided",
    ["--stage", "qa"],
    ["mode:interactive", "mode:user-provided"],
    stdin=f"1\n\n1\n{USER}\n{EXEC_ROLE}\n\n{BUCKET}\ny\n{REPO}\n\ny\n",
)
bootstrap(
    "interactive-edit-summary",
    [],
    ["mode:interactive"],
    stdin="dev\n1\neu-west-1\n1\n\n\n\n\nn\n2\nstaging\n9\nx\n0\ny\n",
)
bootstrap(
    "interactive-oidc-github",
    [],
    ["mode:interactive", "mode:oidc-github"],
    stdin="dev\n1\n\n2\n1\n\n\nmy-org\nmy-repo\n\n\n\n\nn\n\ny\n",
    oidc_providers=[GH_PROVIDER],
)
bootstrap(
    "interactive-oidc-gitlab-bitbucket",
    ["--cicd-provider", "bitbucket-pipelines"],
    ["mode:interactive", "mode:oidc-bitbucket", "mode:cicd-provider"],
    stdin=f"dev\n1\n\n2\n{BB_URL}\nclient\n{{uuid}}\n\n\n\nn\n\ny\n",
    oidc_providers=[BB_PROVIDER],
)
bootstrap(
    "interactive-cicd-jenkins",
    ["--cicd-provider", "jenkins"],
    ["mode:interactive", "mode:cicd-provider"],
    stdin="dev\n1\n\n\n\n\n\nn\n\nn\n",
)
bootstrap(
    "interactive-profile-choice",
    [],
    ["mode:interactive"],
    stdin="dev\n2\n\n1\n\n\n\n\nn\n\ny\n",
    files={"aws-config": AWS_CONFIG}, aws_config="aws-config", aws_access_keys=True,
)
bootstrap(
    "interactive-quit",
    [],
    ["mode:interactive"],
    stdin="dev\nq\n",
)
bootstrap(
    "interactive-sts-fails",
    ["--stage", "dev"],
    ["mode:interactive", "error:sts-failed"],
    stdin="1\n",
    sts_fails=True,
)
bootstrap("interactive-eof", [], ["mode:interactive", "error:prompt-eof"], stdin="")
