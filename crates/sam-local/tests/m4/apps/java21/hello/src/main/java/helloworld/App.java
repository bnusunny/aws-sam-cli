package helloworld;

import java.util.LinkedHashMap;
import java.util.Map;

public class App {
    private static String q(Object s) {
        return s == null ? "null" : "\"" + s.toString().replace("\\", "\\\\").replace("\"", "\\\"") + "\"";
    }

    public Map<String, Object> handleRequest(Map<String, Object> event) {
        String body = "{\"message\": " + q(System.getenv("GREETING"))
                + ", \"name\": " + q(event.get("name"))
                + ", \"local\": " + q(System.getenv("AWS_SAM_LOCAL"))
                + ", \"fn\": " + q(System.getenv("AWS_LAMBDA_FUNCTION_NAME"))
                + ", \"mem\": " + System.getenv("AWS_LAMBDA_FUNCTION_MEMORY_SIZE") + "}";
        Map<String, Object> out = new LinkedHashMap<>();
        out.put("statusCode", 200);
        out.put("body", body);
        return out;
    }
}
