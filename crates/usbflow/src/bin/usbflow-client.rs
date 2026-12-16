use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::Result;
use clap::{Parser, Subcommand};
use serde::Serialize;
use usbflow::client_config::{ClientConfig, DEFAULT_CLIENT_CONFIG};
use usbflow::client_daemon::ClientDaemon;
use usbflow::print_table;
use usbflow::system;
use usbflow::vhci::Vhci;

#[derive(Parser, Debug)]
#[command(
    name = "usbflow-client",
    version,
    about = "usbflow client: consume USB ports from registered nodes",
    long_about = None
)]
struct Cli {
    /// Client configuration file.
    #[arg(short, long, global = true, default_value = DEFAULT_CLIENT_CONFIG)]
    config: PathBuf,

    /// Override the configured log level.
    #[arg(long, global = true)]
    log_level: Option<String>,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Run the client daemon (default).
    Run,
    /// Validate the config and the kernel environment.
    Check,
    /// Show local vhci ports.
    Status {
        #[arg(long)]
        json: bool,
    },
}

#[derive(Serialize)]
struct VhciRow {
    hub: String,
    port: u32,
    status: String,
    speed: u32,
    busid: String,
}

fn main() -> ExitCode {
    match real_main() {
        Ok(code) => code,
        Err(err) => {
            eprintln!("usbflow-client: error: {err:#}");
            ExitCode::FAILURE
        }
    }
}

fn real_main() -> Result<ExitCode> {
    let cli = Cli::parse();
    let cfg = ClientConfig::load(&cli.config)?;
    usbflow::init_tracing(cli.log_level.as_deref().unwrap_or_else(|| cfg.log_level()));
    match cli.command.unwrap_or(Command::Run) {
        Command::Run => {
            let daemon = ClientDaemon::new(cfg)?;
            daemon.run()?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Check => {
            cfg.validate()?;
            if !system::sysfs_available() {
                anyhow::bail!("/sys/bus/usb is missing");
            }
            if !system::is_root() {
                anyhow::bail!("client daemon must run as root");
            }
            if !system::ensure_module("vhci-hcd", cfg.modprobe)? {
                anyhow::bail!("vhci-hcd is not available");
            }
            println!("config ok: {}", cli.config.display());
            println!("control: {}", cfg.listen);
            println!("web: {}", cfg.web_listen);
            println!("auto_approve: {}", cfg.auto_approve);
            println!("auto_attach: {}", cfg.auto_attach);
            Ok(ExitCode::SUCCESS)
        }
        Command::Status { json } => {
            let vhci = Vhci::ensure(std::path::Path::new("/sys"), cfg.modprobe)?;
            let rows: Vec<VhciRow> = vhci
                .ports()?
                .into_iter()
                .map(|port| {
                    let status = port.status_name().to_string();
                    VhciRow {
                        hub: port.hub,
                        port: port.port,
                        status,
                        speed: port.speed,
                        busid: port.busid,
                    }
                })
                .collect();
            if json {
                println!("{}", serde_json::to_string_pretty(&rows)?);
            } else {
                let table: Vec<Vec<String>> = rows
                    .iter()
                    .map(|row| {
                        vec![
                            row.hub.clone(),
                            row.port.to_string(),
                            row.status.clone(),
                            format!("{:03}", row.speed),
                            row.busid.clone(),
                        ]
                    })
                    .collect();
                print_table(&["HUB", "PORT", "STATUS", "SPEED", "BUSID"], &table);
            }
            Ok(ExitCode::SUCCESS)
        }
    }
}
