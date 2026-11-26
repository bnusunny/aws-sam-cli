package helloworld;
import com.amazonaws.services.lambda.runtime.Context;
public class App { public String handleRequest(Object in, Context c) { return "hello"; } }
