//! `hooks/prepare/constants.py` plus the CFN type names it imports from
//! `samcli/lib/utils/resources.py` and `resources/internal.py`.

pub const SAM_METADATA_RESOURCE_NAME_ATTRIBUTE: &str = "resource_name";
pub const REMOTE_DUMMY_VALUE: &str = "<<REMOTE DUMMY VALUE - RAISE ERROR IF IT IS STILL THERE>>";

pub const TF_AWS_LAMBDA_FUNCTION: &str = "aws_lambda_function";
pub const TF_AWS_LAMBDA_LAYER_VERSION: &str = "aws_lambda_layer_version";
pub const TF_AWS_API_GATEWAY_RESOURCE: &str = "aws_api_gateway_resource";
pub const TF_AWS_API_GATEWAY_REST_API: &str = "aws_api_gateway_rest_api";
pub const TF_AWS_API_GATEWAY_STAGE: &str = "aws_api_gateway_stage";
pub const TF_AWS_API_GATEWAY_METHOD: &str = "aws_api_gateway_method";
pub const TF_AWS_API_GATEWAY_INTEGRATION: &str = "aws_api_gateway_integration";
pub const TF_AWS_API_GATEWAY_AUTHORIZER: &str = "aws_api_gateway_authorizer";
pub const TF_AWS_API_GATEWAY_INTEGRATION_RESPONSE: &str = "aws_api_gateway_method_response";
pub const TF_AWS_API_GATEWAY_V2_API: &str = "aws_apigatewayv2_api";
pub const TF_AWS_API_GATEWAY_V2_ROUTE: &str = "aws_apigatewayv2_route";
pub const TF_AWS_API_GATEWAY_V2_STAGE: &str = "aws_apigatewayv2_stage";
pub const TF_AWS_API_GATEWAY_V2_INTEGRATION: &str = "aws_apigatewayv2_integration";
pub const TF_AWS_API_GATEWAY_V2_AUTHORIZER: &str = "aws_apigatewayv2_authorizer";

pub const CFN_AWS_LAMBDA_FUNCTION: &str = "AWS::Lambda::Function";
pub const CFN_AWS_LAMBDA_LAYER_VERSION: &str = "AWS::Lambda::LayerVersion";
pub const CFN_AWS_APIGATEWAY_RESTAPI: &str = "AWS::ApiGateway::RestApi";
pub const CFN_AWS_APIGATEWAY_STAGE: &str = "AWS::ApiGateway::Stage";
pub const CFN_AWS_APIGATEWAY_RESOURCE: &str = "AWS::ApiGateway::Resource";
pub const CFN_AWS_APIGATEWAY_METHOD: &str = "AWS::ApiGateway::Method";
pub const CFN_AWS_APIGATEWAY_AUTHORIZER: &str = "AWS::ApiGateway::Authorizer";
pub const CFN_AWS_APIGATEWAY_V2_API: &str = "AWS::ApiGatewayV2::Api";
pub const CFN_AWS_APIGATEWAY_V2_ROUTE: &str = "AWS::ApiGatewayV2::Route";
pub const CFN_AWS_APIGATEWAY_V2_STAGE: &str = "AWS::ApiGatewayV2::Stage";
pub const CFN_AWS_APIGATEWAY_V2_INTEGRATION: &str = "AWS::ApiGatewayV2::Integration";
pub const CFN_AWS_APIGATEWAY_V2_AUTHORIZER: &str = "AWS::ApiGatewayV2::Authorizer";

/// `resources/internal.py`: translation-only resource types, never written to the template.
pub const INTERNAL_PREFIX: &str = "Internal::";
pub const INTERNAL_API_GATEWAY_INTEGRATION: &str = "Internal::ApiGateway::Method::Integration";
pub const INTERNAL_API_GATEWAY_INTEGRATION_RESPONSE: &str =
    "Internal::ApiGateway::Method::Integration::Response";

/// `samcli.lib.utils.packagetype`.
pub const ZIP: &str = "Zip";
pub const IMAGE: &str = "Image";

/// `CFN_CODE_PROPERTIES`: the code property of each buildable CFN type.
pub fn cfn_code_property(cfn_type: &str) -> Option<&'static str> {
    match cfn_type {
        CFN_AWS_LAMBDA_FUNCTION => Some("Code"),
        CFN_AWS_LAMBDA_LAYER_VERSION => Some("Content"),
        _ => None,
    }
}
