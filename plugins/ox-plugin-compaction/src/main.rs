//! Out-of-process compaction reference plugin binary for `oxide-code`.

use anyhow::Result;

#[tokio::main]
async fn main() -> Result<()> {
    ox_plugin_compaction::serve(tokio::io::stdin(), tokio::io::stdout()).await
}
