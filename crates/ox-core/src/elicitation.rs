//! Frontend-agnostic user elicitation primitives and the `ask_user` tool.

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use thiserror::Error;
use tokio_util::sync::CancellationToken;

use crate::message::ToolSpec;
use crate::tools::{Tool, ToolContext, ToolError, ToolOutput};

/// Built-in tool name exposing structured form elicitation to the model.
pub const ASK_USER_TOOL_NAME: &str = "ask_user";

/// Mode of an [`ElicitationRequest`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ElicitationMode {
    /// Structured form input described by a flat JSON Schema object with primitive properties.
    Form {
        /// JSON Schema object describing the requested form fields.
        requested_schema: Value,
    },
    /// Out-of-band URL interaction (for example OAuth or browser confirmation).
    Url {
        /// Target URL to present to the user.
        url: String,
        /// Stable identifier correlating the URL flow.
        elicitation_id: String,
    },
}

/// Request sent to an [`ElicitationHandler`] to gather structured input from the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ElicitationRequest {
    /// Human-readable prompt explaining what input is needed and why.
    pub message: String,
    /// Form or URL interaction mode.
    pub mode: ElicitationMode,
}

/// Outcome returned by an [`ElicitationHandler`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ElicitationOutcome {
    /// The user accepted and optionally provided form values.
    Accept {
        /// Submitted form fields keyed by property name.
        content: Option<BTreeMap<String, Value>>,
    },
    /// The user explicitly declined to answer.
    Decline,
    /// The user dismissed or cancelled the prompt.
    Cancel,
}

/// Errors produced while validating or executing an elicitation request.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ElicitationError {
    /// The requested form schema violated flat primitive-property constraints.
    #[error("invalid elicitation schema: {0}")]
    InvalidSchema(String),
    /// The active frontend does not support the requested elicitation mode.
    #[error("elicitation mode `{0}` is not supported by the active frontend")]
    UnsupportedMode(&'static str),
    /// The request was cancelled before completion.
    #[error("elicitation cancelled")]
    Cancelled,
    /// The underlying frontend transport failed or disconnected.
    #[error("elicitation transport error: {0}")]
    Transport(String),
    /// The frontend rejected the request with an application-level error.
    #[error("elicitation rejected: {0}")]
    Rejected(String),
}

/// Frontend-agnostic handler bridging user elicitation requests to the active host.
#[async_trait]
pub trait ElicitationHandler: Send + Sync {
    /// Returns `true` when the active frontend supports structured form elicitation.
    fn supports_form(&self) -> bool {
        false
    }

    /// Returns `true` when the active frontend supports URL elicitation.
    fn supports_url(&self) -> bool {
        false
    }

    /// Presents `request` to the user and awaits their response or `cancel`.
    async fn elicit(
        &self,
        request: ElicitationRequest,
        cancel: CancellationToken,
    ) -> Result<ElicitationOutcome, ElicitationError>;
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AskUserArgs {
    message: String,
    schema: Option<Value>,
}

/// Read-only tool allowing the model to ask the user for structured input via an
/// [`ElicitationHandler`].
pub struct AskUserTool {
    handler: Arc<dyn ElicitationHandler>,
}

impl AskUserTool {
    /// Creates an [`AskUserTool`] backed by `handler`.
    pub fn new(handler: Arc<dyn ElicitationHandler>) -> Self {
        Self { handler }
    }
}

#[async_trait]
impl Tool for AskUserTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: ASK_USER_TOOL_NAME.to_owned(),
            description:
                "Ask the user for structured input or confirmation using a flat form schema."
                    .to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "message": {
                        "type": "string",
                        "description": "Clear prompt explaining what input is needed from the user."
                    },
                    "schema": {
                        "type": "object",
                        "description": r#"Optional flat JSON Schema object (`type: "object"`) with primitive properties (`string`, `number`, `integer`, `boolean`). Defaults to a single required `response` string field."#
                    }
                },
                "required": ["message"],
                "additionalProperties": false
            }),
            deferred: false,
            read_only: true,
            backgroundable: false,
            subagent_only: false,
            display_arg: Some("message".to_owned()),
        }
    }

    fn is_available(&self) -> bool {
        self.handler.supports_form()
    }

    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
        let parsed: AskUserArgs =
            serde_json::from_value(args).map_err(|err| ToolError::InvalidArgs(err.to_string()))?;
        let message = parsed.message.trim();
        if message.is_empty() {
            return Err(ToolError::InvalidArgs(
                "message must not be empty".to_owned(),
            ));
        }

        let requested_schema = parsed.schema.unwrap_or_else(default_form_schema);
        validate_form_schema(&requested_schema)
            .map_err(|err| ToolError::InvalidArgs(err.to_string()))?;

        let request = ElicitationRequest {
            message: message.to_owned(),
            mode: ElicitationMode::Form { requested_schema },
        };

        match self.handler.elicit(request, ctx.cancel.clone()).await {
            Ok(ElicitationOutcome::Accept { content }) => {
                let payload = json!({
                    "action": "accept",
                    "content": content.unwrap_or_default(),
                });
                Ok(ToolOutput::ok(payload.to_string()))
            }
            Ok(ElicitationOutcome::Decline) => {
                Ok(ToolOutput::ok(json!({ "action": "decline" }).to_string()))
            }
            Ok(ElicitationOutcome::Cancel) => {
                Ok(ToolOutput::ok(json!({ "action": "cancel" }).to_string()))
            }
            Err(ElicitationError::InvalidSchema(msg)) => Err(ToolError::InvalidArgs(msg)),
            Err(ElicitationError::Cancelled) => {
                Ok(ToolOutput::error("Elicitation request was cancelled."))
            }
            Err(err) => Ok(ToolOutput::error(err.to_string())),
        }
    }
}

/// Validates that `schema` is a flat JSON Schema object containing only primitive properties.
pub fn validate_form_schema(schema: &Value) -> Result<(), ElicitationError> {
    let Some(obj) = schema.as_object() else {
        return Err(ElicitationError::InvalidSchema(
            "requested_schema must be a JSON object".to_owned(),
        ));
    };

    if obj.get("type").and_then(Value::as_str) != Some("object") {
        return Err(ElicitationError::InvalidSchema(
            r#"requested_schema.type must be "object""#.to_owned(),
        ));
    }

    let Some(properties) = obj.get("properties").and_then(Value::as_object) else {
        return Err(ElicitationError::InvalidSchema(
            "requested_schema.properties must be a JSON object".to_owned(),
        ));
    };
    if properties.is_empty() {
        return Err(ElicitationError::InvalidSchema(
            "requested_schema.properties must define at least one field".to_owned(),
        ));
    }

    for (name, prop) in properties {
        let Some(prop_obj) = prop.as_object() else {
            return Err(ElicitationError::InvalidSchema(format!(
                "property `{name}` must be a JSON object"
            )));
        };
        let prop_type = prop_obj.get("type").and_then(Value::as_str);
        if !matches!(prop_type, Some("string" | "number" | "integer" | "boolean")) {
            return Err(ElicitationError::InvalidSchema(format!(
                "property `{name}` must have a primitive type (string, number, integer, or boolean)"
            )));
        }
        if prop_obj.contains_key("properties") || prop_obj.contains_key("items") {
            return Err(ElicitationError::InvalidSchema(format!(
                "property `{name}` must be flat and cannot define nested properties or items"
            )));
        }
    }

    if let Some(required) = obj.get("required") {
        let Some(required_arr) = required.as_array() else {
            return Err(ElicitationError::InvalidSchema(
                "requested_schema.required must be an array of strings".to_owned(),
            ));
        };
        for item in required_arr {
            let Some(field) = item.as_str() else {
                return Err(ElicitationError::InvalidSchema(
                    "requested_schema.required entries must be strings".to_owned(),
                ));
            };
            if !properties.contains_key(field) {
                return Err(ElicitationError::InvalidSchema(format!(
                    "required field `{field}` is not defined in properties"
                )));
            }
        }
    }

    Ok(())
}

fn default_form_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "response": {
                "type": "string",
                "description": "User response"
            }
        },
        "required": ["response"]
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use serde_json::{Value, json};
    use tokio_util::sync::CancellationToken;

    use super::{
        ASK_USER_TOOL_NAME, AskUserTool, ElicitationError, ElicitationHandler, ElicitationMode,
        ElicitationOutcome, ElicitationRequest, validate_form_schema,
    };
    use crate::tools::{Tool as _, ToolContext, ToolError};

    struct StubHandler {
        supports_form: bool,
        outcome: Mutex<Option<Result<ElicitationOutcome, ElicitationError>>>,
        captured: Mutex<Option<ElicitationRequest>>,
    }

    impl StubHandler {
        fn returning(outcome: Result<ElicitationOutcome, ElicitationError>) -> Arc<Self> {
            Arc::new(Self {
                supports_form: true,
                outcome: Mutex::new(Some(outcome)),
                captured: Mutex::new(None),
            })
        }
    }

    #[async_trait]
    impl ElicitationHandler for StubHandler {
        fn supports_form(&self) -> bool {
            self.supports_form
        }

        async fn elicit(
            &self,
            request: ElicitationRequest,
            _cancel: CancellationToken,
        ) -> Result<ElicitationOutcome, ElicitationError> {
            *self.captured.lock().expect("lock captured") = Some(request);
            self.outcome
                .lock()
                .expect("lock outcome")
                .take()
                .unwrap_or(Ok(ElicitationOutcome::Cancel))
        }
    }

    #[test]
    fn validate_form_schema_accepts_flat_primitive_properties_and_rejects_nested() {
        let valid = json!({
            "type": "object",
            "properties": {
                "name": { "type": "string" },
                "count": { "type": "integer" },
                "ratio": { "type": "number" },
                "confirm": { "type": "boolean" }
            },
            "required": ["name", "confirm"]
        });
        assert!(validate_form_schema(&valid).is_ok());

        let nested = json!({
            "type": "object",
            "properties": {
                "nested": { "type": "object", "properties": { "a": { "type": "string" } } }
            }
        });
        assert!(matches!(
            validate_form_schema(&nested),
            Err(ElicitationError::InvalidSchema(_))
        ));

        let unknown_required = json!({
            "type": "object",
            "properties": { "a": { "type": "string" } },
            "required": ["missing"]
        });
        assert!(matches!(
            validate_form_schema(&unknown_required),
            Err(ElicitationError::InvalidSchema(_))
        ));

        let empty_props = json!({
            "type": "object",
            "properties": {}
        });
        assert!(matches!(
            validate_form_schema(&empty_props),
            Err(ElicitationError::InvalidSchema(_))
        ));

        let invalid_cases = [
            ("non-object root", json!("not-an-object")),
            (
                "primitive with nested properties",
                json!({
                    "type": "object",
                    "properties": {
                        "name": { "type": "string", "properties": { "sub": { "type": "string" } } }
                    }
                }),
            ),
            (
                "primitive with items",
                json!({
                    "type": "object",
                    "properties": {
                        "count": { "type": "integer", "items": { "type": "string" } }
                    }
                }),
            ),
            (
                "non-object property schema",
                json!({
                    "type": "object",
                    "properties": { "a": "string" }
                }),
            ),
            (
                "non-array required",
                json!({
                    "type": "object",
                    "properties": { "a": { "type": "string" } },
                    "required": "a"
                }),
            ),
            (
                "non-string required entry",
                json!({
                    "type": "object",
                    "properties": { "a": { "type": "string" } },
                    "required": [42]
                }),
            ),
        ];

        for (label, schema) in invalid_cases {
            assert!(
                matches!(
                    validate_form_schema(&schema),
                    Err(ElicitationError::InvalidSchema(_))
                ),
                "case `{label}` expected InvalidSchema"
            );
        }
    }

    #[tokio::test]
    async fn ask_user_tool_maps_accept_decline_cancel_and_errors() {
        let ctx = ToolContext::new(".");
        let mut content = BTreeMap::new();
        content.insert("env".to_owned(), json!("staging"));
        let handler = StubHandler::returning(Ok(ElicitationOutcome::Accept {
            content: Some(content),
        }));
        let tool = AskUserTool::new(Arc::clone(&handler) as Arc<dyn ElicitationHandler>);
        assert_eq!(tool.spec().name, ASK_USER_TOOL_NAME);
        assert!(tool.spec().read_only);
        assert!(tool.is_available());

        let output = tool
            .execute(
                &ctx,
                json!({
                    "message": "Select deployment target",
                    "schema": {
                        "type": "object",
                        "properties": { "env": { "type": "string" } },
                        "required": ["env"]
                    }
                }),
            )
            .await
            .expect("accept succeeds");
        assert!(!output.is_error);
        let parsed: Value = serde_json::from_str(&output.content).expect("json output");
        assert_eq!(
            parsed,
            json!({ "action": "accept", "content": { "env": "staging" } })
        );

        let captured = handler
            .captured
            .lock()
            .expect("lock")
            .clone()
            .expect("captured request");
        assert_eq!(captured.message, "Select deployment target");
        assert!(matches!(captured.mode, ElicitationMode::Form { .. }));

        let decline_handler = StubHandler::returning(Ok(ElicitationOutcome::Decline));
        let decline_tool =
            AskUserTool::new(Arc::clone(&decline_handler) as Arc<dyn ElicitationHandler>);
        let decline = decline_tool
            .execute(&ctx, json!({ "message": "Continue?" }))
            .await
            .expect("decline succeeds");
        assert!(!decline.is_error);
        assert_eq!(
            serde_json::from_str::<Value>(&decline.content).expect("json"),
            json!({ "action": "decline" })
        );
        let default_req = decline_handler
            .captured
            .lock()
            .expect("lock")
            .clone()
            .expect("captured default schema request");
        assert_eq!(
            default_req.mode,
            ElicitationMode::Form {
                requested_schema: super::default_form_schema(),
            }
        );
    }

    #[tokio::test]
    async fn ask_user_tool_handles_cancel_cancelled_and_invalid_inputs() {
        let ctx = ToolContext::new(".");
        let cancel_tool = AskUserTool::new(StubHandler::returning(Ok(ElicitationOutcome::Cancel)));
        let cancel = cancel_tool
            .execute(&ctx, json!({ "message": "Proceed?" }))
            .await
            .expect("cancel succeeds");
        assert!(!cancel.is_error);
        assert_eq!(
            serde_json::from_str::<Value>(&cancel.content).expect("json"),
            json!({ "action": "cancel" })
        );

        let cancelled_tool =
            AskUserTool::new(StubHandler::returning(Err(ElicitationError::Cancelled)));
        let cancelled = cancelled_tool
            .execute(&ctx, json!({ "message": "Proceed?" }))
            .await
            .expect("cancelled maps to ToolOutput::error");
        assert!(cancelled.is_error);
        assert!(cancelled.content.contains("cancelled"));

        let blank_msg = cancelled_tool
            .execute(&ctx, json!({ "message": "   \n\t " }))
            .await
            .expect_err("blank message returns InvalidArgs");
        assert!(matches!(blank_msg, ToolError::InvalidArgs(_)));

        let err_tool = AskUserTool::new(StubHandler::returning(Err(ElicitationError::Transport(
            "disconnected".to_owned(),
        ))));
        let transport_err = err_tool
            .execute(&ctx, json!({ "message": "Continue?" }))
            .await
            .expect("transport error maps to ToolOutput::error");
        assert!(transport_err.is_error);
        assert!(transport_err.content.contains("disconnected"));

        let bad_schema = err_tool
            .execute(
                &ctx,
                json!({
                    "message": "Bad",
                    "schema": { "type": "array" }
                }),
            )
            .await
            .expect_err("invalid schema returns InvalidArgs");
        assert!(matches!(bad_schema, ToolError::InvalidArgs(_)));
    }
}
