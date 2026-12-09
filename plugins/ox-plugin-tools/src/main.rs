//! Out-of-process core filesystem and shell tools plugin binary for `oxide-code`.

use anyhow::Result;

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::args()
        .skip(1)
        .any(|arg| arg == "--version" || arg == "-V")
    {
        println!("ox-plugin-tools {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    ox_plugin_tools::serve(tokio::io::stdin(), tokio::io::stdout()).await
}
