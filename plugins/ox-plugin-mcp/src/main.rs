//! Placeholder MCP bridge plugin for `oxide-code` v0.2.0.
//!
//! Prints a stub JSON-RPC `initialize` response and exits cleanly until the
//! full plugin transport lands in `v0.2.0-plugins`.

use serde_json::json;

fn main() {
    let response = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "result": {
            "protocolVersion": "2024-11-05",
            "serverInfo": {
                "name": "ox-plugin-mcp",
                "version": env!("CARGO_PKG_VERSION"),
            },
            "capabilities": {},
        },
    });
    println!("{response}");
}
