#[tokio::main]
async fn main() -> anyhow::Result<()> {
    arah_cli::run_cli_with_default_profile(Some("arah-demotic")).await
}
