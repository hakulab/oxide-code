//! Shared helpers for offline `ox` CLI integration tests.

use std::path::{Path, PathBuf};

use indoc::formatdoc;
use wiremock::ResponseTemplate;

/// Path to the compiled `ox` binary under test.
pub fn ox_bin() -> &'static str {
    env!("CARGO_BIN_EXE_ox")
}

/// Writes an isolated TOML config pointing an Anthropic-wire provider at `base_url`.
pub fn write_anthropic_config(dir: &Path, base_url: &str, extra_toml: &str) -> PathBuf {
    let config_path = dir.join("ox.toml");
    let contents = formatdoc! {"
        default_model = \"test\"

        [providers.mock]
        wire = \"anthropic\"
        base_url = \"{base_url}\"
        api_key = \"test-key\"

        [models.test]
        provider = \"mock\"
        model = \"claude-test\"
        {extra_toml}
    "};
    std::fs::write(&config_path, contents).expect("write mock ox config");
    config_path
}

/// Builds a canned Anthropic SSE response streaming a single text block.
pub fn anthropic_text_sse(text: &str) -> String {
    let text_json = serde_json::to_string(text).expect("serialize text");
    formatdoc! {r#"
        event: message_start
        data: {{"type":"message_start","message":{{"usage":{{"input_tokens":10}}}}}}

        event: content_block_start
        data: {{"type":"content_block_start","index":0,"content_block":{{"type":"text","text":""}}}}

        event: content_block_delta
        data: {{"type":"content_block_delta","index":0,"delta":{{"type":"text_delta","text":{text_json}}}}}

        event: content_block_stop
        data: {{"type":"content_block_stop","index":0}}

        event: message_delta
        data: {{"type":"message_delta","delta":{{"stop_reason":"end_turn"}},"usage":{{"output_tokens":5}}}}

        event: message_stop
        data: {{"type":"message_stop"}}

    "#}
}

/// Builds a 200 OK SSE `ResponseTemplate` with `body`.
pub fn sse_response(body: String) -> ResponseTemplate {
    ResponseTemplate::new(200)
        .insert_header("content-type", "text/event-stream")
        .set_body_string(body)
}
