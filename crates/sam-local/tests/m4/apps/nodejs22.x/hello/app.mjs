export const handler = async (event, context) => ({
  statusCode: 200,
  body: JSON.stringify({
    message: process.env.GREETING,
    name: event.name,
    local: process.env.AWS_SAM_LOCAL,
    fn: context.functionName,
    mem: context.memoryLimitInMB,
  }),
});
