//! The `zone` binary: a node of the RLN Membership Zone (the library's `node`) started
//! from the command line and its environment, stopped by Ctrl-C.

use anyhow::Result;
use clap::Parser as _;
use zone::node::{Config, run};

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "warn,zone=info,logos_blockchain=error".into()),
        )
        .init();
    run(Config::parse(), async {
        // A Ctrl-C that cannot be listened for never stops the node: a kill does.
        if tokio::signal::ctrl_c().await.is_err() {
            std::future::pending::<()>().await;
        }
    })
    .await
}
