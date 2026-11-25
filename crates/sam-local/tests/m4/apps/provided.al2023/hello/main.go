package main

import (
	"context"
	"encoding/json"
	"os"

	"github.com/aws/aws-lambda-go/lambda"
	"github.com/aws/aws-lambda-go/lambdacontext"
)

type response struct {
	StatusCode int    `json:"statusCode"`
	Body       string `json:"body"`
}

func handler(ctx context.Context, event map[string]interface{}) (response, error) {
	lc, _ := lambdacontext.FromContext(ctx)
	_ = lc
	body, _ := json.Marshal(map[string]interface{}{
		"message": os.Getenv("GREETING"),
		"name":    event["name"],
		"local":   os.Getenv("AWS_SAM_LOCAL"),
		"fn":      lambdacontext.FunctionName,
		"mem":     lambdacontext.MemoryLimitInMB,
	})
	return response{StatusCode: 200, Body: string(body)}, nil
}

func main() {
	lambda.Start(handler)
}
