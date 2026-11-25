require 'json'

def lambda_handler(event:, context:)
  {
    statusCode: 200,
    body: {
      message: ENV['GREETING'],
      name: event['name'],
      local: ENV['AWS_SAM_LOCAL'],
      fn: context.function_name,
      mem: context.memory_limit_in_mb
    }.to_json
  }
end
