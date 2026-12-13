use agent_connect::cli::commands::{cmd_doctor, cmd_models, cmd_run, parse_cli_args};
use agent_connect::cli::install_agy::cmd_install_agy;
use agent_connect::cli::statusline;
use agent_connect::cli::wait::run_wait;
use agent_connect::core::ipc::start_ipc_server;
use agent_connect::mcp::server::run_mcp_stdio;
use agent_connect::BridgeContext;

fn print_help() {
    println!(
        "agent-connect v{} - High-performance Rust MCP bridge for codex, opencode, and grok\n\n\
Usage:\n  \
  agent-connect [serve]                 Start MCP stdio server + Unix IPC socket (default)\n  \
  agent-connect statusline              Render live Antigravity statusLine output (~2ms)\n  \
  agent-connect wait <agent_id>         Zero-polling reactive wait over Unix IPC socket\n  \
  agent-connect doctor [--json]         Check installed CLIs, auth, models, and agy setup\n  \
  agent-connect models [backend]        List/filter models (backend: all|codex|opencode|grok)\n  \
  agent-connect run <backend> -p \"...\"  Run a quick one-shot turn from terminal\n  \
  agent-connect install-agy             Register Rust binary, MCP, skill, subagents & statusLine\n  \
  agent-connect install-agy --uninstall Remove MCP, skill, native subagents & statusLine from agy"
        ,
        env!("CARGO_PKG_VERSION")
    );
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let sub = args.get(1).map(String::as_str).unwrap_or("serve");

    // Fast path for statusline: bypass Tokio runtime completely for minimal cold-start latency
    if sub == "statusline" {
        statusline::run_sync();
    }

    if matches!(sub, "-h" | "--help" | "help") {
        print_help();
        return;
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("Failed building Tokio runtime");

    let exit_code = rt.block_on(async {
        match sub {
            "serve" => {
                let ctx = BridgeContext::new(None, None, None, None);
                let ipc_guard = match start_ipc_server(
                    ctx.store.clone(),
                    ctx.runner.clone(),
                    ctx.config.clone(),
                ) {
                    Ok(g) => Some(g),
                    Err(e) => {
                        eprintln!("[agent-connect] Warning: IPC server unavailable: {e}");
                        None
                    }
                };

                let mcp_fut = run_mcp_stdio(
                    ctx.registry.clone(),
                    ctx.store.clone(),
                    ctx.runner.clone(),
                    ctx.orchestrator.clone(),
                    ctx.config.clone(),
                    tokio::io::stdin(),
                    tokio::io::stdout(),
                );

                #[cfg(unix)]
                {
                    use tokio::signal::unix::{signal, SignalKind};
                    let mut sigint = signal(SignalKind::interrupt()).ok();
                    let mut sigterm = signal(SignalKind::terminate()).ok();
                    tokio::select! {
                        _ = mcp_fut => {}
                        _ = async {
                            if let Some(ref mut s) = sigint { s.recv().await; } else { std::future::pending::<()>().await; }
                        } => {
                            ctx.runner.cleanup_all_running();
                            ctx.store.flush_now();
                        }
                        _ = async {
                            if let Some(ref mut s) = sigterm { s.recv().await; } else { std::future::pending::<()>().await; }
                        } => {
                            ctx.runner.cleanup_all_running();
                            ctx.store.flush_now();
                        }
                    }
                }
                #[cfg(not(unix))]
                {
                    mcp_fut.await;
                }

                if let Some(g) = ipc_guard {
                    g.shutdown();
                }
                0
            }
            "wait" => {
                let rest = if args.len() > 2 { &args[2..] } else { &[] };
                run_wait(rest).await
            }
            "doctor" => {
                let rest = if args.len() > 2 { &args[2..] } else { &[] };
                let parsed = parse_cli_args(rest);
                cmd_doctor(&parsed).await
            }
            "models" => {
                let rest = if args.len() > 2 { &args[2..] } else { &[] };
                let parsed = parse_cli_args(rest);
                cmd_models(&parsed).await
            }
            "run" => {
                let rest = if args.len() > 2 { &args[2..] } else { &[] };
                let parsed = parse_cli_args(rest);
                cmd_run(&parsed).await
            }
            "install-agy" => {
                let rest = if args.len() > 2 { &args[2..] } else { &[] };
                let parsed = parse_cli_args(rest);
                cmd_install_agy(&parsed).await
            }
            other => {
                eprintln!("Unknown subcommand: {other}");
                print_help();
                1
            }
        }
    });

    if exit_code != 0 {
        std::process::exit(exit_code);
    }
}
