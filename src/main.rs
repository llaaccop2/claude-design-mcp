//! claude-design-mcp: an MCP server and CLI that drives Claude Design artifacts on claude.ai through
//! the user's own signed-in Chrome profile over the Chrome DevTools Protocol.

mod accounts;
mod api;
mod artifacts;
mod cdp;
mod chrome;
mod cli;
mod history;
mod mcp;
mod session;
mod tools;
mod util;

fn main() {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("error: cannot start the async runtime: {error}");
            std::process::exit(1);
        }
    };
    let code = runtime.block_on(async move {
        let code = if argv.is_empty() {
            match mcp::serve().await {
                Ok(()) => 0,
                Err(error) => {
                    eprintln!("error: {error:#}");
                    1
                }
            }
        } else {
            match cli::run(argv).await {
                Ok(code) => code,
                Err(error) => {
                    eprintln!("error: {error:#}");
                    1
                }
            }
        };
        // Never leave our own tabs behind in an external browser the user runs.
        if tokio::time::timeout(std::time::Duration::from_secs(10), session::release_external_pages()).await.is_err() {
            util::log_event("page.release_timeout", serde_json::json!({}));
        }
        code
    });
    // Background page holds and the CDP socket would otherwise keep the runtime alive.
    runtime.shutdown_timeout(std::time::Duration::from_millis(200));
    std::process::exit(code);
}
