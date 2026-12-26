use anyhow::Result;
use ephemeral_mcp_proxy::config::expand_path;
use ephemeral_mcp_proxy::manager::ServerManager;
use ephemeral_mcp_proxy::server::ProxyServer;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;

fn print_usage() {
    eprintln!(
        "ephemeral-mcp-proxy {}\n\
         Lightweight local MCP proxy with lazy on-demand connect & reconnect.\n\n\
         USAGE:\n\
         \tephemeral-mcp-proxy <CONFIG_PATH>\n\
         \tEPHEMERAL_MCP_CONFIG=<CONFIG_PATH> ephemeral-mcp-proxy\n\n\
         OPTIONS:\n\
         \t-h, --help       Print help\n\
         \t-V, --version    Print version",
        env!("CARGO_PKG_VERSION")
    );
}

fn resolve_config_path() -> Option<PathBuf> {
    let mut args = std::env::args().skip(1);
    if let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                print_usage();
                std::process::exit(0);
            }
            "-V" | "--version" => {
                let _ = writeln!(
                    std::io::stdout(),
                    "ephemeral-mcp-proxy {}",
                    env!("CARGO_PKG_VERSION")
                );
                std::process::exit(0);
            }
            _ => return Some(PathBuf::from(expand_path(&arg))),
        }
    }

    if let Ok(env_path) = std::env::var("EPHEMERAL_MCP_CONFIG") {
        if !env_path.trim().is_empty() {
            return Some(PathBuf::from(expand_path(&env_path)));
        }
    }

    None
}

#[tokio::main]
async fn main() -> Result<()> {
    let Some(config_path) = resolve_config_path() else {
        print_usage();
        std::process::exit(1);
    };

    let manager = Arc::new(ServerManager::from_file(config_path)?);
    let server = ProxyServer::new(Arc::clone(&manager));

    let shutdown_manager = Arc::clone(&manager);
    tokio::spawn(async move {
        wait_for_shutdown_signal().await;
        shutdown_manager.shutdown().await;
        std::process::exit(0);
    });

    let result = server.run_stdio().await;
    manager.shutdown().await;
    result
}

#[cfg(unix)]
async fn wait_for_shutdown_signal() {
    use tokio::signal::unix::{signal, SignalKind};
    let Ok(mut sigterm) = signal(SignalKind::terminate()) else {
        let _ = tokio::signal::ctrl_c().await;
        return;
    };
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = sigterm.recv() => {}
    }
}

#[cfg(not(unix))]
async fn wait_for_shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
}
