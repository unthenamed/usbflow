use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use clap::{Args, Parser, Subcommand};
use serde::Serialize;
use usbflow::client::{self, Endpoint};
use usbflow::config::{Config, DEFAULT_CONFIG_PATH};
use usbflow::doctor::{self, Level};
use usbflow::export;
use usbflow::print_table;
use usbflow::sysfs::Sysfs;
use usbflow::vhci::Vhci;
use usbip_proto::ExportableDevice;

#[derive(Parser, Debug)]
#[command(
    name = "usbflow",
    version,
    about = "Realtime USB forwarding: attach a remote Linux USB device as if it were local",
    long_about = None
)]
struct Cli {
    #[arg(long, global = true, default_value = "warn")]
    log_level: String,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// List devices exported by a remote usbflowd.
    List {
        #[command(flatten)]
        remote: RemoteArgs,
        #[arg(long)]
        json: bool,
    },
    /// Import a remote device and attach it to the local vhci-hcd.
    Attach {
        #[command(flatten)]
        remote: RemoteArgs,
        /// Busid on the server, e.g. 1-2 or 1-2.3.
        busid: String,
        /// Use a specific vhci port instead of the first free one.
        #[arg(long)]
        port: Option<u32>,
        /// Keep retrying for this many seconds while the device is unavailable.
        #[arg(long, default_value_t = 0)]
        retry: u64,
    },
    /// Detach a local vhci port.
    Detach {
        /// vhci port number shown by `usbflow status`.
        port: u32,
    },
    /// Show local vhci ports.
    Status {
        /// Also show free ports.
        #[arg(long)]
        all: bool,
        #[arg(long)]
        json: bool,
    },
    /// Show local USB devices and their export state.
    Local {
        #[arg(long)]
        json: bool,
    },
    /// Bind a local device to usbip-host (server side, low level).
    Bind {
        busid: String,
        #[arg(long)]
        no_modprobe: bool,
    },
    /// Unbind a local device from usbip-host and restore its driver.
    Unbind {
        busid: String,
        /// Driver to restore (default: let the USB core probe one).
        #[arg(long)]
        driver: Option<String>,
    },
    /// Diagnose the local environment.
    Doctor {
        /// Optional server config to validate too.
        #[arg(short, long, default_value = DEFAULT_CONFIG_PATH)]
        config: PathBuf,
    },
}

#[derive(Args, Debug, Clone)]
struct RemoteArgs {
    /// host, host:port, or [IPv6]:port. Default port is 3240.
    host: String,
    /// Shared secret (prefer --token-file or USBFLOW_TOKEN).
    #[arg(long, env = "USBFLOW_TOKEN")]
    token: Option<String>,
    /// Read the shared secret from a file.
    #[arg(long)]
    token_file: Option<PathBuf>,
    /// Network/handshake timeout in seconds.
    #[arg(long, default_value_t = 10)]
    timeout: u64,
}

#[derive(Serialize)]
struct RemoteRow {
    busid: String,
    vid_pid: String,
    speed: String,
    busnum: u32,
    devnum: u32,
    interfaces: usize,
}

#[derive(Serialize)]
struct PortRow {
    hub: String,
    port: u32,
    status: String,
    speed: String,
    devid: String,
    sockfd: u32,
    busid: String,
}

fn main() -> ExitCode {
    match real_main() {
        Ok(code) => code,
        Err(err) => {
            eprintln!("usbflow: error: {err:#}");
            if let Some(io) = err.downcast_ref::<std::io::Error>() {
                if let Some(hint) = client::explain_io(io) {
                    eprintln!("hint: {hint}");
                }
            }
            ExitCode::FAILURE
        }
    }
}

fn real_main() -> Result<ExitCode> {
    let cli = Cli::parse();
    usbflow::init_tracing(&cli.log_level);

    match cli.command {
        Command::List { remote, json } => {
            let endpoint = Endpoint::parse(&remote.host)?;
            let token = resolve_token(&remote)?;
            let devices = client::list(
                &endpoint,
                token.as_deref(),
                Duration::from_secs(remote.timeout),
            )?;
            print_remote(&devices, json)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Attach {
            remote,
            busid,
            port,
            retry,
        } => {
            let endpoint = Endpoint::parse(&remote.host)?;
            let token = resolve_token(&remote)?;
            let deadline = Instant::now() + Duration::from_secs(retry);
            loop {
                let attempt = client::attach(
                    &endpoint,
                    &busid,
                    token.as_deref(),
                    Duration::from_secs(remote.timeout),
                    port,
                    Path::new("/sys"),
                    true,
                );
                match attempt {
                    Ok(result) => {
                        println!(
                            "attached {} ({}, {}) to vhci port {}",
                            result.device.busid,
                            result.device.vid_pid(),
                            result.device.speed_name(),
                            result.port.port
                        );
                        println!("state: {}", result.port.status_name());
                        println!("detach with: usbflow detach {}", result.port.port);
                        return Ok(ExitCode::SUCCESS);
                    }
                    Err(err) if Instant::now() < deadline => {
                        eprintln!("retrying {busid}: {err:#}");
                        std::thread::sleep(Duration::from_secs(1));
                    }
                    Err(err) => return Err(err),
                }
            }
        }
        Command::Detach { port } => {
            client::detach(port, Path::new("/sys"), true)?;
            println!("detached vhci port {port}");
            Ok(ExitCode::SUCCESS)
        }
        Command::Status { all, json } => {
            let Some(vhci) = Vhci::locate(Path::new("/sys"))? else {
                bail!("vhci-hcd is not loaded; run `modprobe vhci-hcd`");
            };
            let mut ports = vhci.ports()?;
            if !all {
                ports.retain(|p| p.is_used());
            }
            let rows: Vec<PortRow> = ports
                .iter()
                .map(|p| PortRow {
                    hub: p.hub.clone(),
                    port: p.port,
                    status: p.status_name().to_string(),
                    speed: usbip_proto::speed_name(p.speed).to_string(),
                    devid: format!("{:08x}", p.devid),
                    sockfd: p.sockfd,
                    busid: p.busid.clone(),
                })
                .collect();
            if json {
                println!("{}", serde_json::to_string_pretty(&rows)?);
            } else if rows.is_empty() {
                println!("no attached devices (use --all to show every port)");
            } else {
                let table: Vec<Vec<String>> = rows
                    .iter()
                    .map(|r| {
                        vec![
                            r.hub.clone(),
                            r.port.to_string(),
                            r.status.clone(),
                            r.speed.clone(),
                            r.devid.clone(),
                            r.busid.clone(),
                        ]
                    })
                    .collect();
                print_table(
                    &["HUB", "PORT", "STATUS", "SPEED", "DEVID", "BUSID"],
                    &table,
                );
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Local { json } => {
            let sysfs = Sysfs::new();
            let views: Vec<_> = sysfs.devices()?.iter().map(|d| d.view()).collect();
            if json {
                println!("{}", serde_json::to_string_pretty(&views)?);
            } else {
                let table: Vec<Vec<String>> = views
                    .iter()
                    .map(|v| {
                        vec![
                            v.busid.clone(),
                            v.vid_pid.clone(),
                            v.speed.clone(),
                            v.driver.clone().unwrap_or_else(|| "-".into()),
                            v.usbip_status.clone().unwrap_or_else(|| "-".into()),
                            v.product.clone().unwrap_or_default(),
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
        Command::Bind { busid, no_modprobe } => {
            let sysfs = Sysfs::new();
            let info = export::bind(&sysfs, &busid, !no_modprobe)?;
            if info.already_bound {
                println!("{busid} is already bound to usbip-host");
            } else {
                println!(
                    "{busid} is now exported (previous driver: {})",
                    info.original_driver.as_deref().unwrap_or("none")
                );
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Unbind { busid, driver } => {
            let sysfs = Sysfs::new();
            let now = export::unbind(&sysfs, &busid, driver.as_deref())?;
            println!(
                "{busid} released; driver is now {}",
                now.as_deref().unwrap_or("none")
            );
            Ok(ExitCode::SUCCESS)
        }
        Command::Doctor { config } => {
            let (cfg, config_error) = match Config::load(&config) {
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
    }
}

fn resolve_token(args: &RemoteArgs) -> Result<Option<String>> {
    match (&args.token, &args.token_file) {
        (Some(_), Some(_)) => bail!("use either --token or --token-file, not both"),
        (Some(token), None) => {
            if token.trim().is_empty() {
                bail!("--token is empty");
            }
            Ok(Some(token.trim().to_string()))
        }
        (None, Some(path)) => {
            let token = fs::read_to_string(path)
                .with_context(|| format!("cannot read token file {}", path.display()))?;
            let token = token.trim();
            if token.is_empty() {
                bail!("token file {} is empty", path.display());
            }
            Ok(Some(token.to_string()))
        }
        (None, None) => Ok(None),
    }
}

fn print_remote(devices: &[ExportableDevice], json: bool) -> Result<()> {
    let rows: Vec<RemoteRow> = devices
        .iter()
        .map(|d| RemoteRow {
            busid: d.device.busid.clone(),
            vid_pid: d.device.vid_pid(),
            speed: d.device.speed_name().to_string(),
            busnum: d.device.busnum,
            devnum: d.device.devnum,
            interfaces: d.interfaces.len(),
        })
        .collect();
    if json {
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(());
    }
    if rows.is_empty() {
        println!("no exportable devices on the server");
        return Ok(());
    }
    let table: Vec<Vec<String>> = rows
        .iter()
        .map(|r| {
            vec![
                r.busid.clone(),
                r.vid_pid.clone(),
                r.speed.clone(),
                r.interfaces.to_string(),
            ]
        })
        .collect();
    print_table(&["BUSID", "VID:PID", "SPEED", "IFACES"], &table);
    println!();
    println!("attach with: usbflow attach <host> <busid>");
    Ok(())
}
