use cc_switch_lib::{AppType, Database, ProxyService};
use std::sync::Arc;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let db = Arc::new(Database::init()?);

    // The official route deliberately contains no credential. Codex Desktop
    // supplies its existing ChatGPT authorization to the loopback proxy, and
    // CC Switch passes it through only to the fixed first-party endpoint.
    db.ensure_official_seed_by_id("codex-official", AppType::Codex)?;

    let proxy = ProxyService::new(db);
    let info = proxy.start().await.map_err(std::io::Error::other)?;
    println!(
        "CC Switch Codex model router listening on {}:{}",
        info.address, info.port
    );

    std::future::pending::<()>().await;
    Ok(())
}
