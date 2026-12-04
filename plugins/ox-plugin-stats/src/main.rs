//! Out-of-process `/stats` reference plugin binary for `oxide-code`.

use anyhow::Result;

#[tokio::main]
async fn main() -> Result<()> {
    ox_plugin_stats::serve(tokio::io::stdin(), tokio::io::stdout()).await
}
