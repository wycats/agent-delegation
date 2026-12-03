//! Compiled wire capabilities, not a probe of a model, account or editor.
use serde_json::{Value, json};

pub(crate) fn describe() -> Value {
    json!({
        "version": 1,
        "program": "agent-delegation",
        "packageVersion": env!("CARGO_PKG_VERSION"),
        "scope": "compiled-protocol-only",
        "action": {
            "protocolVersion": 1,
            "kinds": ["start", "continue"],
            "detachedOwner": true,
            "recoveryDoesNotDispatch": true,
            "completion": {
                "version": 1,
                "scope": "retained-terminal",
                "legacyDiagnostic": "exact-final-markdown-suffix",
                "taskAcceptance": false,
                "retryAuthorization": false
            },
            "continuation": {
                "version": 1,
                "command": "launch",
                "delivery": "queued",
                "acceptance": "retained-consumption-event",
                "predecessorCompareAndSwap": false,
                "predecessorAuthority": "retained-local-chain",
                "remoteHistory": "may-include-outside-contributions",
                "lostCorrelation": "uncertain-no-resend",
                "route": "inherited"
            },
            "wait": {
                "version": 1,
                "scope": "single-action",
                "cursor": "durable-acknowledgement",
                "cancellation": "observer-only",
                "hostQueries": false,
                "checkpointAt": "one-shot-notification"
            }
        }
    })
}
