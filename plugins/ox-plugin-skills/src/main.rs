//! Out-of-process skills plugin binary for `oxide-code`.

use anyhow::Result;

#[tokio::main]
async fn main() -> Result<()> {
    ox_plugin_skills::serve(tokio::io::stdin(), tokio::io::stdout()).await
}
