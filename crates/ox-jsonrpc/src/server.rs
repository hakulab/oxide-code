//! Protocol-agnostic NDJSON-RPC 2.0 async server loop and parameter helpers.

use std::io;

use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite, BufReader};

use crate::{Request, Response, RpcError, parse_request, read_line, write_message};

/// Action returned by a [`serve_ndjson`] request handler.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DispatchAction {
    /// Write the response and continue reading requests.
    Reply(Response),
    /// Write the response and exit the server loop cleanly.
    Shutdown(Response),
    /// Do not write a response and continue reading requests.
    Ignore,
}

/// Runs an NDJSON-RPC 2.0 server loop over `reader` and `writer` until EOF or
/// [`DispatchAction::Shutdown`].
///
/// Parse and protocol-version errors are answered automatically with JSON-RPC error responses.
/// Notifications (requests without an `id`) are ignored without invoking `handler`.
pub async fn serve_ndjson<R, W, F>(reader: R, mut writer: W, mut handler: F) -> io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    F: AsyncFnMut(&mut BufReader<R>, &mut W, Request) -> DispatchAction,
{
    let mut lines = BufReader::new(reader);

    while let Some(line) = read_line(&mut lines).await? {
        let req = match parse_request(&line) {
            Ok(req) => req,
            Err(err_resp) => {
                write_message(&mut writer, &err_resp).await?;
                continue;
            }
        };

        if req.id.is_none() {
            continue;
        }

        match handler(&mut lines, &mut writer, req).await {
            DispatchAction::Reply(resp) => {
                write_message(&mut writer, &resp).await?;
            }

            DispatchAction::Shutdown(resp) => {
                write_message(&mut writer, &resp).await?;
                break;
            }

            DispatchAction::Ignore => {}
        }
    }

    Ok(())
}

/// Deserializes optional JSON-RPC method parameters, returning `T::default()` when `params` is
/// `Value::Null`.
pub fn parse_optional_params<T: DeserializeOwned + Default>(
    method: &str,
    params: Value,
) -> Result<T, RpcError> {
    if params.is_null() {
        return Ok(T::default());
    }
    serde_json::from_value(params)
        .map_err(|err| RpcError::invalid_params(format!("invalid {method} params: {err}")))
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;
    use serde_json::{Value, json};

    use super::{DispatchAction, parse_optional_params, serve_ndjson};
    use crate::{INVALID_PARAMS, PARSE_ERROR, Response};

    #[derive(Debug, Default, PartialEq, Eq, Deserialize)]
    struct SampleParams {
        limit: Option<u32>,
    }

    #[tokio::test]
    async fn serve_ndjson_handles_parse_error_notifications_reply_ignore_and_shutdown() {
        let input = concat!(
            "not valid json\n",
            r#"{"jsonrpc":"2.0","method":"notify","params":{}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":1,"method":"ignore","params":{}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":2,"method":"echo","params":{"x":42}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":3,"method":"shutdown","params":{}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":4,"method":"echo","params":{"x":99}}"#,
            "\n",
        );
        let mut output = Vec::new();
        let mut seen_methods = Vec::new();

        serve_ndjson(
            input.as_bytes(),
            &mut output,
            async |_lines, _writer, req| {
                seen_methods.push(req.method.clone());
                let id = req.id.expect("serve_ndjson filters notifications");
                match req.method.as_str() {
                    "ignore" => DispatchAction::Ignore,
                    "echo" => {
                        DispatchAction::Reply(Response::ok(id, req.params.unwrap_or(Value::Null)))
                    }
                    "shutdown" => DispatchAction::Shutdown(Response::ok(id, json!({}))),
                    other => panic!("unexpected method: {other}"),
                }
            },
        )
        .await
        .expect("serve_ndjson should succeed");

        assert_eq!(seen_methods, vec!["ignore", "echo", "shutdown"]);

        let responses: Vec<Response> = String::from_utf8(output)
            .expect("output should be UTF-8")
            .lines()
            .map(|line| serde_json::from_str(line).expect("line should be valid response"))
            .collect();
        assert_eq!(responses.len(), 3);
        assert_eq!(responses[0].id, Value::Null);
        assert_eq!(
            responses[0].error.as_ref().map(|e| e.code),
            Some(PARSE_ERROR)
        );
        assert_eq!(responses[1].id, json!(2));
        assert_eq!(responses[1].result, Some(json!({ "x": 42 })));
        assert_eq!(responses[2].id, json!(3));
        assert_eq!(responses[2].result, Some(json!({})));
    }

    #[tokio::test]
    async fn serve_ndjson_exits_cleanly_on_eof() {
        let input = concat!(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#, "\n");
        let mut output = Vec::new();

        serve_ndjson(
            input.as_bytes(),
            &mut output,
            async |_lines, _writer, req| {
                let id = req.id.expect("request should have id");
                DispatchAction::Reply(Response::ok(id, json!({ "pong": true })))
            },
        )
        .await
        .expect("serve_ndjson should exit cleanly on EOF");

        let resp: Response =
            serde_json::from_slice(&output).expect("output should be a valid response");
        assert_eq!(resp.id, json!(1));
        assert_eq!(resp.result, Some(json!({ "pong": true })));
    }

    #[test]
    fn parse_optional_params_handles_null_valid_and_malformed() {
        let defaulted: SampleParams =
            parse_optional_params("initialize", Value::Null).expect("null should use default");
        assert_eq!(defaulted, SampleParams { limit: None });

        let parsed: SampleParams =
            parse_optional_params("initialize", json!({ "limit": 10 })).expect("valid params");
        assert_eq!(parsed, SampleParams { limit: Some(10) });

        let err = parse_optional_params::<SampleParams>("initialize", json!({ "limit": "bad" }))
            .expect_err("malformed params should fail");
        assert_eq!(err.code, INVALID_PARAMS);
        assert!(err.message.contains("invalid initialize params"));
    }
}
