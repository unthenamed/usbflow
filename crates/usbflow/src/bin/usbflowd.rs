use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::Result;
use clap::{Parser, Subcommand};
use serde::Serialize;
use usbflow::config::{Config, DEFAULT_CONFIG_PATH};
use usbflow::doctor::{self, Level};
use usbflow::print_table;
use usbflow::server::Server;
use usbflow::sysfs::Sysfs;

#[derive(Parser, Debug)]
#[command(
    name = "usbflowd",
    version,
    about = "USB/IP server: export Linux USB devices to a remote usbflow client",
    long_about = None
)]
struct Cli {
    /// Server configuration file.
    #[arg(short, long, global = true, default_value = DEFAULT_CONFIG_PATH)]
    config: PathBuf,

    /// Override the configured log level.
    #[arg(long, global = true)]
    log_level: Option<String>,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Run the server (default).
    Run,
    /// Validate the configuration and the kernel environment.
    Check,
    /// List local USB devices and their export state.
    Devices {
        /// Machine-readable output.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Serialize)]
struct LocalRow {
    busid: String,
    vid_pid: String,
    speed: String,
    driver: Option<String>,
    usbip_status: Option<String>,
    product: Option<String>,
    exported: bool,
    in_use: bool,
    path: String,
}

fn main() -> ExitCode {
    match real_main() {
        Ok(code) => code,
        Err(err) => {
            eprintln!("usbflowd: error: {err:#}");
            ExitCode::FAILURE
        }
    }
}

fn real_main() -> Result<ExitCode> {
    let cli = Cli::parse();
    match cli.command.unwrap_or(Command::Run) {
        Command::Run => {
            let cfg = Config::load(&cli.config)?;
            usbflow::init_tracing(cli.log_level.as_deref().unwrap_or_else(|| cfg.log_level()));
            let server = Server::new(cfg)?;
            server.run()?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Check => {
            let (cfg, config_error) = match Config::load(&cli.config) {
                Ok(cfg) => (Some(cfg), None),
                Err(err) => (None, Some(err)),
            };
            let mut checks = doctor::run_checks(cfg.as_ref());
            if let Some(err) = config_error {
                checks.insert(
                    0,
                    doctor::Check {
                        level: Level::Fail,
                        name: "config",
                        detail: format!("{err:#}"),
                    },
                );
            }
            for check in &checks {
                let tag = match check.level {
                    Level::Ok => "OK  ",
                    Level::Warn => "WARN",
                    Level::Fail => "FAIL",
                };
                println!("[{tag}] {:<14} {}", check.name, check.detail);
            }
            Ok(if doctor::failed(&checks) {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            })
        }
        Command::Devices { json } => {
            let sysfs = Sysfs::new();
            let devices = sysfs.devices()?;
            let rows: Vec<LocalRow> = devices
                .iter()
                .map(|d| LocalRow {
                    busid: d.device.busid.clone(),
                    vid_pid: d.vid_pid(),
                    speed: d.device.speed_name().to_string(),
                    driver: d.driver.clone(),
                    usbip_status: d.usbip_status.map(|_| d.status_name().to_string()),
                    product: d.product.clone(),
                    exported: d.is_exported(),
                    in_use: d.is_in_use(),
                    path: d.device.path.clone(),
                })
                .collect();
            if json {
                println!("{}", serde_json::to_string_pretty(&rows)?);
            } else {
                let table: Vec<Vec<String>> = rows
                    .iter()
                    .map(|r| {
                        vec![
                            r.busid.clone(),
                            r.vid_pid.clone(),
                            r.speed.clone(),
                            r.driver.clone().unwrap_or_else(|| "-".into()),
                            r.usbip_status.clone().unwrap_or_else(|| "-".into()),
                            r.product.clone().unwrap_or_default(),
                        ]
                    })
                    .collect();
                print_table(
                    &["BUSID", "VID:PID", "SPEED", "DRIVER", "USBIP", "PRODUCT"],
                    &table,
                );
            }
            Ok(ExitCode::SUCCESS)
        }
    }
}
