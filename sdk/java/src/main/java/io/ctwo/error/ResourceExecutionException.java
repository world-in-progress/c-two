package io.ctwo.error;

import java.util.Map;

public final class ResourceExecutionException extends C2Exception {
    private static final long serialVersionUID = 1L;

    public ResourceExecutionException(String message) {
        this(message, Map.of());
    }

    public ResourceExecutionException(String message, Map<String, String> details) {
        super(ErrorCode.RESOURCE_FUNCTION_EXECUTING, message, details);
    }

    ResourceExecutionException(Facts facts) {
        super(facts);
    }
}
