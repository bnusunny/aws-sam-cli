"""Generates the golden fixtures of tests/golden.rs.

Each case is a hand-written `terraform show -json` document plus a project tree. The expected
outputs come from running upstream aws-sam-cli's `hook.prepare` on it (with `PlanFile`, so no
terraform is needed). Run offline, e.g.:

    unshare -rn python3 -I tests/gen_fixtures.py <path to aws-sam-cli checkout>

Paths of the temporary project directory are replaced by <ROOT> in the expected files.
"""

import json
import os
import shutil
import sys
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
FIXTURES = os.path.join(HERE, "fixtures")

AWS = "registry.terraform.io/hashicorp/aws"
NULL = "registry.terraform.io/hashicorp/null"


def const(v):
    return {"constant_value": v}


def refs(*r):
    return {"references": list(r)}


def ref_attr(addr, attr):
    """`addr.attr` as terraform lists it: the attribute reference, then the resource."""
    return refs(f"{addr}.{attr}", addr)


def planned(module, rtype, name, values, provider=AWS, mode="managed", index=None):
    addr = f"{rtype}.{name}" if mode == "managed" else f"data.{rtype}.{name}"
    if index is not None:
        addr += f"[{json.dumps(index)}]"
    if module:
        addr = f"{module}.{addr}"
    r = {"address": addr, "mode": mode, "type": rtype, "name": name, "provider_name": provider, "values": values}
    if index is not None:
        r["index"] = index
    return r


def config(rtype, name, expressions, mode="managed"):
    addr = f"{rtype}.{name}" if mode == "managed" else f"data.{rtype}.{name}"
    return {"address": addr, "mode": mode, "type": rtype, "name": name, "expressions": expressions}


def metadata(module, name, triggers):
    return planned(module, "null_resource", f"sam_metadata_{name}", {"triggers": triggers}, provider=NULL)


def metadata_config(name, expressions=None):
    return config("null_resource", f"sam_metadata_{name}", expressions or {"triggers": refs("local.x")})


def plan(root_resources, root_config, child_modules=None, variables=None):
    root = {"resources": root_resources}
    if child_modules:
        root["child_modules"] = child_modules
    doc = {"format_version": "1.2", "planned_values": {"root_module": root}, "configuration": {"root_module": root_config}}
    if variables is not None:
        doc["variables"] = variables
    return doc


def fn_values(name, **kw):
    v = {
        "function_name": name,
        "handler": "app.handler",
        "runtime": "python3.12",
        "architectures": ["x86_64"],
        "package_type": "Zip",
        "timeout": 3,
        "memory_size": 128,
        "environment": [],
        "image_config": [],
    }
    v.update(kw)
    return v


CASES = {}

# --- (1) zip functions, layers, nested modules, sam metadata --------------------------------
CASES["zip_layers_modules"] = {
    "dirs": ["src/func1", "src/layer1", "src/m1f", "src/m2f"],
    "plan": plan(
        [
            planned("", "aws_lambda_layer_version", "layer1", {
                "layer_name": "layer1", "compatible_runtimes": ["python3.12"], "filename": "./build/layer1.zip",
                "compatible_architectures": None}),
            planned("", "aws_lambda_function", "func1", fn_values(
                "func1", filename="./build/func1.zip",
                environment=[{"variables": {"A": "b", "UNICODE": "café"}}])),
            planned("", "aws_lambda_function", "func_existing_layer", fn_values(
                "func_existing_layer", filename="/abs/path/existing.zip",
                layers=["arn:aws:lambda:us-east-1:123456789012:layer:existing:1"])),
            metadata("", "func1", {
                "resource_name": "aws_lambda_function.func1", "resource_type": "ZIP_LAMBDA_FUNCTION",
                "original_source_code": "./src/func1", "built_output_path": "./build/func1.zip"}),
            metadata("", "layer1", {
                "resource_type": "LAMBDA_LAYER", "original_source_code": "[\"./src/layer1\"]",
                "built_output_path": "./build/layer1.zip"}),
            planned("", "aws_caller_identity", "current", {"account_id": "123456789012"}, mode="data"),
            planned("", "random_id", "x", {"byte_length": 4}, provider="registry.terraform.io/hashicorp/random"),
        ],
        {
            "resources": [
                config("aws_lambda_layer_version", "layer1", {"layer_name": const("layer1"),
                                                              "filename": const("./build/layer1.zip")}),
                config("aws_lambda_function", "func1", {
                    "function_name": const("func1"), "filename": const("./build/func1.zip"),
                    "layers": ref_attr("aws_lambda_layer_version.layer1", "arn"),
                    "environment": [{"variables": const({"A": "b"})}]}),
                config("aws_lambda_function", "func_existing_layer", {
                    "function_name": const("func_existing_layer"),
                    "layers": const(["arn:aws:lambda:us-east-1:123456789012:layer:existing:1"])}),
                metadata_config("func1"),
                metadata_config("layer1"),
                config("aws_caller_identity", "current", {}, mode="data"),
                config("random_id", "x", {"byte_length": const(4)}),
            ],
            "module_calls": {
                "m1": {
                    "source": "./modules/m",
                    "expressions": {"layer_arn": ref_attr("aws_lambda_layer_version.layer1", "arn"),
                                    "name": const("m1func")},
                    "module": {
                        "variables": {"layer_arn": {}, "name": {"default": "dflt"}},
                        "outputs": {"fn_arn": {"expression": ref_attr("aws_lambda_function.f", "arn")}},
                        "resources": [
                            config("aws_lambda_function", "f", {
                                "function_name": refs("var.name"), "filename": const("./build/m1f.zip"),
                                "layers": refs("var.layer_arn")}),
                            metadata_config("f"),
                        ],
                        "module_calls": {
                            "m2": {
                                "source": "./m2",
                                "expressions": {"layer_arn": refs("var.layer_arn")},
                                "module": {
                                    "variables": {"layer_arn": {}},
                                    "resources": [
                                        config("aws_lambda_function", "g", {
                                            "function_name": const("m2func"), "filename": const("./build/m2f.zip"),
                                            "layers": refs("var.layer_arn")}),
                                        metadata_config("g"),
                                    ],
                                },
                            }
                        },
                    },
                }
            },
        },
        child_modules=[
            {
                "address": "module.m1",
                "resources": [
                    planned("module.m1", "aws_lambda_function", "f", fn_values("m1func", filename="./build/m1f.zip")),
                    metadata("module.m1", "f", {
                        "resource_name": "aws_lambda_function.f", "resource_type": "ZIP_LAMBDA_FUNCTION",
                        "original_source_code": "{\"path\": \"./src/m1f\"}", "source_code_property": "path",
                        "built_output_path": "./build/m1f.zip"}),
                ],
                "child_modules": [
                    {
                        "address": "module.m1.module.m2",
                        "resources": [
                            planned("module.m1.module.m2", "aws_lambda_function", "g",
                                    fn_values("m2func", filename="./build/m2f.zip")),
                            metadata("module.m1.module.m2", "g", {
                                "resource_type": "ZIP_LAMBDA_FUNCTION", "original_source_code": "./src/m2f",
                                "built_output_path": "./build/m2f.zip"}),
                        ],
                    }
                ],
            }
        ],
        variables={"region": {"value": "us-east-1"}},
    ),
}

# --- s3 sources, unknown buckets, image functions, count ----------------------------------
CASES["s3_image_count"] = {
    "dirs": ["src/s3func", "src/image"],
    "plan": plan(
        [
            planned("", "aws_s3_object", "obj", {"bucket": "my-bucket", "key": "func.zip",
                                                  "source": "./build/s3func.zip"}),
            planned("", "aws_lambda_function", "s3func", fn_values("s3func", s3_bucket="my-bucket",
                                                                   s3_key="func.zip")),
            metadata("", "s3func", {"resource_type": "ZIP_LAMBDA_FUNCTION",
                                    "original_source_code": "./src/s3func",
                                    "built_output_path": "./build/s3func.zip"}),
            planned("", "aws_s3_object", "obj2", {"key": "f2.zip", "source": "./build/f2.zip"}),
            planned("", "aws_lambda_function", "s3func2", fn_values("s3func2", s3_key="f2.zip",
                                                                    s3_object_version="3")),
            planned("", "aws_lambda_function", "imagefunc", {
                "function_name": "imagefunc", "package_type": "Image", "architectures": ["arm64"],
                "image_config": [{"command": ["app.handler"], "entry_point": None, "working_directory": "/w"}],
                "timeout": 10}),
            metadata("", "image", {"resource_name": "aws_lambda_function.imagefunc",
                                   "resource_type": "IMAGE_LAMBDA_FUNCTION", "docker_context": "./src/image",
                                   "docker_file": "Dockerfile", "docker_build_args": "{\"A\": \"1\"}",
                                   "docker_tag": "latest", "built_image_uri": "img:latest"}),
            planned("", "aws_lambda_function", "counted", fn_values("counted0", filename="c.zip"), index=0),
            planned("", "aws_lambda_function", "counted", fn_values("counted1", filename="c.zip"), index=1),
        ],
        {
            "resources": [
                config("aws_s3_object", "obj", {"bucket": const("my-bucket"), "key": const("func.zip"),
                                                "source": const("./build/s3func.zip")}),
                config("aws_lambda_function", "s3func", {"s3_bucket": const("my-bucket"),
                                                         "s3_key": const("func.zip")}),
                metadata_config("s3func"),
                config("aws_s3_object", "obj2", {"bucket": ref_attr("aws_s3_bucket.b2", "id"),
                                                 "key": const("f2.zip"), "source": const("./build/f2.zip")}),
                config("aws_lambda_function", "s3func2", {"s3_bucket": ref_attr("aws_s3_bucket.b2", "id"),
                                                          "s3_key": const("f2.zip")}),
                config("aws_lambda_function", "imagefunc", {
                    "package_type": const("Image"),
                    "image_uri": ref_attr("aws_ecr_repository.r", "repository_url")}),
                metadata_config("image"),
                config("aws_lambda_function", "counted", {"filename": const("c.zip"), "count": const(2)}),
            ]
        },
    ),
}

# --- (3) API Gateway v1 ---------------------------------------------------------------------
CASES["apigw_v1"] = {
    "dirs": [],
    "plan": plan(
        [
            planned("", "aws_lambda_function", "fn", fn_values("fn", filename="fn.zip")),
            planned("", "aws_lambda_function", "auth", fn_values("auth", filename="auth.zip")),
            planned("", "aws_api_gateway_rest_api", "api", {"name": "api", "binary_media_types": ["image/png"],
                                                            "parameters": None}),
            planned("", "aws_api_gateway_resource", "res", {"path_part": "hello"}),
            planned("", "aws_api_gateway_resource", "child", {"path_part": "child"}),
            planned("", "aws_api_gateway_method", "get", {"http_method": "GET", "authorization": "CUSTOM"}),
            planned("", "aws_api_gateway_method", "root_post", {"http_method": "POST", "authorization": "NONE"}),
            planned("", "aws_api_gateway_integration", "get", {"http_method": "GET", "type": "AWS_PROXY",
                                                               "content_handling": None}),
            planned("", "aws_api_gateway_integration", "root_post", {"http_method": "POST", "type": "MOCK"}),
            planned("", "aws_api_gateway_method_response", "get", {
                "http_method": "GET", "status_code": "200",
                "response_parameters": {"method.response.header.X-Test": True}}),
            planned("", "aws_api_gateway_authorizer", "auth", {"name": "auth", "type": "TOKEN",
                                                               "identity_source": "method.request.header.Auth"}),
            planned("", "aws_api_gateway_stage", "prod", {"stage_name": "prod", "variables": {"v": "1"}}),
        ],
        {
            "resources": [
                config("aws_lambda_function", "fn", {"filename": const("fn.zip")}),
                config("aws_lambda_function", "auth", {"filename": const("auth.zip")}),
                config("aws_api_gateway_rest_api", "api", {"name": const("api")}),
                config("aws_api_gateway_resource", "res", {
                    "rest_api_id": ref_attr("aws_api_gateway_rest_api.api", "id"),
                    "parent_id": ref_attr("aws_api_gateway_rest_api.api", "root_resource_id"),
                    "path_part": const("hello")}),
                config("aws_api_gateway_resource", "child", {
                    "rest_api_id": ref_attr("aws_api_gateway_rest_api.api", "id"),
                    "parent_id": ref_attr("aws_api_gateway_resource.res", "id"),
                    "path_part": const("child")}),
                config("aws_api_gateway_method", "get", {
                    "rest_api_id": ref_attr("aws_api_gateway_rest_api.api", "id"),
                    "resource_id": ref_attr("aws_api_gateway_resource.res", "id"),
                    "authorizer_id": ref_attr("aws_api_gateway_authorizer.auth", "id"),
                    "http_method": const("GET"), "authorization": const("CUSTOM")}),
                config("aws_api_gateway_method", "root_post", {
                    "rest_api_id": ref_attr("aws_api_gateway_rest_api.api", "id"),
                    "resource_id": ref_attr("aws_api_gateway_rest_api.api", "root_resource_id"),
                    "http_method": const("POST")}),
                config("aws_api_gateway_integration", "get", {
                    "rest_api_id": ref_attr("aws_api_gateway_rest_api.api", "id"),
                    "resource_id": ref_attr("aws_api_gateway_resource.res", "id"),
                    "http_method": ref_attr("aws_api_gateway_method.get", "http_method"),
                    "type": const("AWS_PROXY"),
                    "uri": ref_attr("aws_lambda_function.fn", "invoke_arn")}),
                config("aws_api_gateway_integration", "root_post", {
                    "rest_api_id": ref_attr("aws_api_gateway_rest_api.api", "id"),
                    "resource_id": ref_attr("aws_api_gateway_rest_api.api", "root_resource_id"),
                    "http_method": const("POST"), "type": const("MOCK")}),
                config("aws_api_gateway_method_response", "get", {
                    "rest_api_id": ref_attr("aws_api_gateway_rest_api.api", "id"),
                    "resource_id": ref_attr("aws_api_gateway_resource.res", "id"),
                    "http_method": const("GET")}),
                config("aws_api_gateway_authorizer", "auth", {
                    "rest_api_id": ref_attr("aws_api_gateway_rest_api.api", "id"),
                    "authorizer_uri": ref_attr("aws_lambda_function.auth", "invoke_arn")}),
                config("aws_api_gateway_stage", "prod", {
                    "rest_api_id": ref_attr("aws_api_gateway_rest_api.api", "id")}),
            ]
        },
    ),
}

# --- (3) API Gateway v2 ---------------------------------------------------------------------
CASES["apigw_v2"] = {
    "dirs": [],
    "plan": plan(
        [
            planned("", "aws_lambda_function", "fn", fn_values("fn", filename="fn.zip")),
            planned("", "aws_apigatewayv2_api", "api", {
                "name": "api", "protocol_type": "HTTP",
                "cors_configuration": [{"allow_origins": ["*"], "allow_methods": ["GET"], "max_age": 0,
                                        "allow_credentials": False}],
                "body": "{\"openapi\": \"3.0.1\", \"info\": {\"title\": \"t\", \"version\": 1.0}}"}),
            planned("", "aws_apigatewayv2_api", "quick", {"name": "quick", "protocol_type": "HTTP"}),
            planned("", "aws_apigatewayv2_integration", "int", {"integration_type": "AWS_PROXY",
                                                                "payload_format_version": "2.0"}),
            planned("", "aws_apigatewayv2_route", "route", {"route_key": "GET /hello",
                                                            "operation_name": None}),
            planned("", "aws_apigatewayv2_route", "applied", {
                "route_key": "GET /applied", "target": "integrations/abc123", "api_id": "existing-api"}),
            planned("", "aws_apigatewayv2_authorizer", "auth", {"authorizer_type": "REQUEST", "name": "auth",
                                                                "identity_sources": ["$request.header.Auth"],
                                                                "enable_simple_responses": True}),
            planned("", "aws_apigatewayv2_stage", "stage", {"name": "$default",
                                                            "stage_variables": None}),
        ],
        {
            "resources": [
                config("aws_lambda_function", "fn", {"filename": const("fn.zip")}),
                config("aws_apigatewayv2_api", "api", {"name": const("api")}),
                config("aws_apigatewayv2_api", "quick", {
                    "name": const("quick"), "target": ref_attr("aws_lambda_function.fn", "invoke_arn")}),
                config("aws_apigatewayv2_integration", "int", {
                    "api_id": ref_attr("aws_apigatewayv2_api.api", "id"),
                    "integration_uri": ref_attr("aws_lambda_function.fn", "invoke_arn")}),
                config("aws_apigatewayv2_route", "route", {
                    "api_id": ref_attr("aws_apigatewayv2_api.api", "id"),
                    "target": refs("aws_apigatewayv2_integration.int.id", "aws_apigatewayv2_integration.int"),
                    "authorizer_id": ref_attr("aws_apigatewayv2_authorizer.auth", "id")}),
                config("aws_apigatewayv2_route", "applied", {"route_key": const("GET /applied")}),
                config("aws_apigatewayv2_authorizer", "auth", {
                    "api_id": ref_attr("aws_apigatewayv2_api.api", "id"),
                    "authorizer_uri": ref_attr("aws_lambda_function.fn", "invoke_arn")}),
                config("aws_apigatewayv2_stage", "stage", {"api_id": ref_attr("aws_apigatewayv2_api.api", "id")}),
            ]
        },
    ),
}

# --- error cases -------------------------------------------------------------------------------
def fn_case(layers_expr, extra_config=None, extra_planned=None, module_calls=None):
    resources = [config("aws_lambda_function", "f", {"filename": const("f.zip"), "layers": layers_expr})]
    resources += extra_config or []
    cfg = {"resources": resources, "variables": {"v": {"default": "arn:aws:lambda:us-east-1:1:layer:v:1"}}}
    if module_calls:
        cfg["module_calls"] = module_calls
    return {"dirs": [], "plan": plan([planned("", "aws_lambda_function", "f", fn_values("f", filename="f.zip"))]
                                     + (extra_planned or []), cfg)}


LAYER_PLANNED = [planned("", "aws_lambda_layer_version", "l1", {"filename": "l1.zip"}),
                 planned("", "aws_lambda_layer_version", "l2", {"filename": "l2.zip"})]
LAYER_CONFIG = [config("aws_lambda_layer_version", "l1", {"filename": const("l1.zip")}),
                config("aws_lambda_layer_version", "l2", {"filename": const("l2.zip")})]

CASES["err_local_layer"] = fn_case(refs("local.layer_arn"))
CASES["err_multi_layers"] = fn_case(
    refs("aws_lambda_layer_version.l1.arn", "aws_lambda_layer_version.l1", "aws_lambda_layer_version.l2.arn",
         "aws_lambda_layer_version.l2"), LAYER_CONFIG, LAYER_PLANNED)
CASES["err_mixed_constant"] = fn_case(
    refs("var.v", "aws_lambda_layer_version.l1.arn", "aws_lambda_layer_version.l1"), LAYER_CONFIG, LAYER_PLANNED)
CASES["err_unexpected_dest"] = fn_case(refs("aws_lambda_function.f.arn", "aws_lambda_function.f"))
CASES["err_missing_variable"] = fn_case(refs("var.nope"))
CASES["err_dummy_s3"] = {
    "dirs": [],
    "plan": plan([planned("", "aws_lambda_function", "f", fn_values("f", s3_key="k.zip"))],
                 {"resources": [config("aws_lambda_function", "f", {
                     "s3_bucket": ref_attr("aws_s3_bucket.b", "id"), "s3_key": const("k.zip")})]}),
}
CASES["err_unserializable_version"] = {
    "dirs": [],
    "plan": plan([planned("", "aws_lambda_function", "f", fn_values("f", s3_key="k.zip", s3_bucket="b"))],
                 {"resources": [config("aws_lambda_function", "f", {
                     "s3_object_version": ref_attr("aws_s3_object.o", "version_id"),
                     "s3_key": const("k.zip"), "s3_bucket": const("b")})]}),
}
CASES["err_metadata_type"] = {
    "dirs": [],
    "plan": plan([planned("", "aws_lambda_function", "f", fn_values("f", filename="f.zip")),
                  metadata("", "f", {"resource_name": "aws_lambda_function.f", "resource_type": "FOO"})],
                 {"resources": [config("aws_lambda_function", "f", {"filename": const("f.zip")}),
                                metadata_config("f")]}),
}
CASES["err_metadata_wrong_resource"] = {
    "dirs": ["src"],
    "plan": plan([planned("", "aws_lambda_function", "f", fn_values("f", filename="f.zip")),
                  metadata("", "f", {"resource_name": "aws_lambda_function.f", "resource_type": "LAMBDA_LAYER",
                                     "original_source_code": "src"})],
                 {"resources": [config("aws_lambda_function", "f", {"filename": const("f.zip")}),
                                metadata_config("f")]}),
}
CASES["err_metadata_no_name"] = {
    "dirs": ["src"],
    "plan": plan([planned("", "aws_lambda_function", "f", fn_values("f", filename="f.zip")),
                  metadata("", "f", {"resource_type": "ZIP_LAMBDA_FUNCTION", "original_source_code": "src",
                                     "built_output_path": "other.zip"})],
                 {"resources": [config("aws_lambda_function", "f", {"filename": const("f.zip")}),
                                metadata_config("f")]}),
}
CASES["err_openapi_body"] = {
    "dirs": [],
    "plan": plan([planned("", "aws_api_gateway_rest_api", "api", {"name": "api"})],
                 {"resources": [config("aws_api_gateway_rest_api", "api", {
                     "body": refs("data.template_file.spec.rendered", "data.template_file.spec")})]}),
}
CASES["err_missing_module_config"] = {
    "dirs": [],
    "plan": plan([], {"resources": []}, child_modules=[{"address": "module.ghost", "resources": []}]),
}
CASES["err_missing_resource_config"] = {
    "dirs": [],
    "plan": plan([planned("", "aws_s3_bucket", "b", {"bucket": "b"})], {"resources": [
        config("aws_lambda_function", "other", {})]}),
}
CASES["err_image_config_list"] = {
    "dirs": [],
    "plan": plan([planned("", "aws_lambda_function", "f", fn_values("f", filename="f.zip",
                                                                     image_config=[{}, {}]))],
                 {"resources": [config("aws_lambda_function", "f", {"filename": const("f.zip")})]}),
}
CASES["applied_links_symlinks"] = {
    "dirs": ["src/f", "proj"],
    "params": {"MountSymlinks": True, "ProjectRootDir": "<ROOT>/proj"},
    "plan": plan(
        [
            planned("", "aws_lambda_layer_version", "l", {"filename": "l.zip",
                                                         "arn": "arn:aws:lambda:us-east-1:1:layer:l:3"}),
            planned("", "aws_lambda_function", "f", fn_values(
                "f", filename="f.zip", invoke_arn="arn:invoke:f",
                layers=["arn:aws:lambda:us-east-1:1:layer:l:3", "arn:aws:lambda:us-east-1:1:layer:other:1"])),
            metadata("", "f", {"resource_name": "aws_lambda_function.f", "resource_type": "ZIP_LAMBDA_FUNCTION",
                               "original_source_code": "src/f"}),
            planned("", "aws_api_gateway_rest_api", "api", {"name": "api", "id": "abc", "root_resource_id": "r00t"}),
            planned("", "aws_api_gateway_method", "m", {"http_method": "ANY", "rest_api_id": "abc",
                                                        "resource_id": "r00t"}),
            planned("", "aws_api_gateway_integration", "i", {"http_method": "ANY", "rest_api_id": "abc",
                                                             "resource_id": "r00t", "type": "AWS_PROXY",
                                                             "uri": "arn:invoke:f"}),
        ],
        {"resources": [
            config("aws_lambda_layer_version", "l", {"filename": const("l.zip")}),
            config("aws_lambda_function", "f", {"filename": const("f.zip"),
                                                "layers": ref_attr("aws_lambda_layer_version.l", "arn")}),
            metadata_config("f"),
            config("aws_api_gateway_rest_api", "api", {"name": const("api")}),
            config("aws_api_gateway_method", "m", {"rest_api_id": ref_attr("aws_api_gateway_rest_api.api", "id")}),
            config("aws_api_gateway_integration", "i", {"type": const("AWS_PROXY"),
                                                        "uri": ref_attr("aws_lambda_function.f", "invoke_arn")}),
        ]},
    ),
}
CASES["empty_plan"] = {"dirs": [], "plan": {"format_version": "1.2", "planned_values": {}}}


def run_case(upstream, name, case):
    # The pinned upstream checkouts (the aws-sam-cli checkout's parent) first on sys.path,
    # or exit (scripts/upstream_pins.py).
    sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "..", "..", "scripts"))
    import upstream_pins

    upstream_pins.pin(os.path.dirname(os.path.abspath(upstream)))
    from samcli.hook_packages.terraform.hooks.prepare import hook

    case_dir = os.path.join(FIXTURES, name)
    expected_dir = os.path.join(case_dir, "expected")
    shutil.rmtree(case_dir, ignore_errors=True)
    os.makedirs(expected_dir)
    with open(os.path.join(case_dir, "plan.json"), "w") as f:
        json.dump(case["plan"], f, indent=2)
        f.write("\n")
    with open(os.path.join(case_dir, "dirs.json"), "w") as f:
        json.dump(case["dirs"], f)
    if "params" in case:
        with open(os.path.join(case_dir, "params.json"), "w") as f:
            json.dump(case["params"], f)

    root = tempfile.mkdtemp()
    try:
        for d in case["dirs"]:
            os.makedirs(os.path.join(root, d))
        out = os.path.join(root, ".aws-sam-iacs", "iacs_metadata")
        params = {"IACProjectPath": root, "OutputDirPath": out,
                  "PlanFile": os.path.join(case_dir, "plan.json")}
        for k, v in case.get("params", {}).items():
            params[k] = v.replace("<ROOT>", root) if isinstance(v, str) else v
        try:
            hook.prepare(params)
        except Exception as e:  # noqa: BLE001 - recorded as the expected error
            with open(os.path.join(expected_dir, "error.txt"), "w") as f:
                f.write(f"{type(e).__name__}\n{str(e).replace(root, '<ROOT>')}")
            return
        for entry in sorted(os.listdir(out)):
            if entry in ("copy_terraform_built_artifacts.py", "zip.py", "z_samcli_backend_override"):
                continue
            with open(os.path.join(out, entry)) as f:
                content = f.read().replace(root, "<ROOT>")
            with open(os.path.join(expected_dir, entry), "w") as f:
                f.write(content)
    finally:
        shutil.rmtree(root)


if __name__ == "__main__":
    for case_name, case_def in CASES.items():
        run_case(sys.argv[1], case_name, case_def)
        print(case_name, sorted(os.listdir(os.path.join(FIXTURES, case_name, "expected"))))
