use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use serde::Serialize;
use usbflow::daemon_state::{load_or_default, NodeState};
use usbflow::node::NodeDaemon;
use usbflow::node_config::{NodeConfig, DEFAULT_NODE_CONFIG};
use usbflow::print_table;
use usbflow::sysfs::Sysfs;
use usbflow::system;

#[derive(Parser, Debug)]
#[command(
    name = "usbflow-node",
    version,
    about = "usbflow node: expose local USB ports to remote clients",
    long_about = None
)]
struct Cli {
    /// Node configuration file.
    #[arg(short, long, global = true, default_value = DEFAULT_NODE_CONFIG)]
    config: PathBuf,

    /// Override the configured log level.
    #[arg(long, global = true)]
    log_level: Option<String>,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Run the node daemon (default).
    Run,
    /// Validate the config and the kernel environment.
    Check,
    /// List USB ports and their node state.
    Ports {
        #[arg(long)]
        json: bool,
    },
}

#[derive(Serialize)]
struct PortRow {
    busid: String,
    present: bool,
    enabled: bool,
    vid_pid: Option<String>,
    product: Option<String>,
    driver: Option<String>,
    exported: bool,
    in_use: bool,
}

fn main() -> ExitCode {
    match real_main() {
        Ok(code) => code,
        Err(err) => {
            eprintln!("usbflow-node: error: {err:#}");
            ExitCode::FAILURE
        }
    }
}

fn real_main() -> Result<ExitCode> {
    let cli = Cli::parse();
    let cfg = NodeConfig::load(&cli.config)?;
    usbflow::init_tracing(cli.log_level.as_deref().unwrap_or_else(|| cfg.log_level()));
    match cli.command.unwrap_or(Command::Run) {
        Command::Run => {
            let daemon = NodeDaemon::new(cfg)?;
            daemon.run()?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Check => {
            cfg.validate()?;
            if !system::sysfs_available() {
                anyhow::bail!("/sys/bus/usb is missing");
            }
            if !system::is_root() {
                anyhow::bail!("node daemon must run as root");
            }
            if !system::ensure_module("usbip-host", cfg.modprobe)? {
                anyhow::bail!("usbip-host is not available");
            }
            println!("config ok: {}", cli.config.display());
            println!("node_id: {}", cfg.node_id());
            println!("usbip: {}", cfg.usbip_listen);
            println!("web: {}", cfg.web_listen);
            println!("clients: {:?}", cfg.clients);
            Ok(ExitCode::SUCCESS)
        }
        Command::Ports { json } => {
            let sysfs = Sysfs::new();
            let ports = sysfs.physical_ports().context("cannot enumerate ports")?;
            let devices = sysfs.devices().unwrap_or_default();
            let state: NodeState = load_or_default(&cfg.state_file)?;
            let rows: Vec<PortRow> = ports
                .into_iter()
                .map(|port| {
                    let dev = devices.iter().find(|dev| dev.device.busid == port.busid);
                    PortRow {
                        enabled: state.enabled_ports.contains(&port.busid),
                        present: dev.is_some() || port.occupied,
                        vid_pid: dev.map(|dev| dev.vid_pid()),
                        product: dev.and_then(|dev| dev.product.clone()),
                        driver: dev.and_then(|dev| dev.driver.clone()),
                        exported: dev.map(|dev| dev.is_exported()).unwrap_or(false),
                        in_use: dev.map(|dev| dev.is_in_use()).unwrap_or(false),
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
                            row.busid.clone(),
                            if row.present { "yes" } else { "-" }.into(),
                            row.vid_pid.clone().unwrap_or_else(|| "-".into()),
                            row.product.clone().unwrap_or_else(|| "-".into()),
                            row.driver.clone().unwrap_or_else(|| "-".into()),
                            if row.exported { "yes" } else { "-" }.into(),
                            if row.in_use { "yes" } else { "-" }.into(),
                        ]
                    })
                    .collect();
                print_table(
                    &[
                        "BUSID", "PRESENT", "VID:PID", "PRODUCT", "DRIVER", "EXPORTED", "IN_USE",
                    ],
                    &table,
                );
            }
            Ok(ExitCode::SUCCESS)
        }
    }
}
