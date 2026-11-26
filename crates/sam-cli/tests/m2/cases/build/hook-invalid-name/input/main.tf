# Not read by the fake terraform (bin/terraform): it replays bin/plan.json and bin/state.json.
resource "aws_lambda_function" "hello" {
  filename      = "builds/hello.zip"
  function_name = "hello_function"
  handler       = "app.handler"
  runtime       = "python3.12"
  role          = "arn:aws:iam::123456789012:role/lambda"
}

resource "null_resource" "sam_metadata_aws_lambda_function_hello" {
  triggers = {
    resource_name        = "aws_lambda_function.hello"
    resource_type        = "ZIP_LAMBDA_FUNCTION"
    original_source_code = "./src/hello"
    built_output_path    = "builds/hello"
  }
}
