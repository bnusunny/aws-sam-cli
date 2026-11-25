using System.Collections.Generic;
using System.Text.Json;
using Amazon.Lambda.Core;

[assembly: LambdaSerializer(typeof(Amazon.Lambda.Serialization.SystemTextJson.DefaultLambdaJsonSerializer))]

namespace HelloWorld;

public class Function
{
    public Dictionary<string, object> FunctionHandler(Dictionary<string, JsonElement> input, ILambdaContext context)
    {
        var body = new Dictionary<string, object?>
        {
            ["message"] = System.Environment.GetEnvironmentVariable("GREETING"),
            ["name"] = input.TryGetValue("name", out var n) ? n.GetString() : null,
            ["local"] = System.Environment.GetEnvironmentVariable("AWS_SAM_LOCAL"),
            ["fn"] = context.FunctionName,
            ["mem"] = context.MemoryLimitInMB,
        };
        return new Dictionary<string, object>
        {
            ["statusCode"] = 200,
            ["body"] = JsonSerializer.Serialize(body),
        };
    }
}
