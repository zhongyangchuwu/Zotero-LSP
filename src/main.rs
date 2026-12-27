mod bibliography;
mod extra;
mod index;
mod parser;
mod render;
mod server;
mod uri;
mod zotero;

use std::num::NonZeroU64;
use std::path::PathBuf;
use std::time::Duration;

use clap::Parser;
use directories::BaseDirs;
use reqwest::Url;
use tower_lsp_server::{LspService, Server};

#[derive(Parser)]
#[command(version, about)]
struct Args {
    /// Zotero desktop HTTP origin
    #[arg(
        long,
        env = "ZOTERO_LSP_ENDPOINT",
        default_value = "http://127.0.0.1:23119"
    )]
    endpoint: Url,
    /// Path to the offline index snapshot
    #[arg(long, env = "ZOTERO_LSP_CACHE")]
    cache: Option<PathBuf>,
    /// Seconds between background refreshes (zero disables polling)
    #[arg(long, default_value_t = 8)]
    refresh_seconds: u64,
    /// Discover and sync group libraries in addition to the personal library
    #[arg(long)]
    include_groups: bool,
    /// Sync only these groups (comma-separated or repeated); implies --include-groups
    #[arg(long, value_delimiter = ',', value_name = "ID,...")]
    group_ids: Vec<NonZeroU64>,
}

#[tokio::main]
async fn main() -> std::process::ExitCode {
    let args = Args::parse();
    let cache = args
        .cache
        .or_else(|| BaseDirs::new().map(|dirs| dirs.cache_dir().join("zotero-lsp/index.json")));
    let groups = (args.include_groups || !args.group_ids.is_empty()).then_some(args.group_ids);
    let source = match zotero::Source::new(args.endpoint, cache, groups).await {
        Ok(source) => source,
        Err(err) => {
            eprintln!("zotero-lsp: {err}");
            return std::process::ExitCode::FAILURE;
        }
    };
    let interval = Duration::from_secs(args.refresh_seconds);
    let (service, socket) =
        LspService::new(|client| server::Backend::new(client, source, interval));
    Server::new(tokio::io::stdin(), tokio::io::stdout(), socket)
        .serve(service)
        .await;
    std::process::ExitCode::SUCCESS
}
