use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use serde::Serialize;
use usbflow::daemon_state::{load_or_default, NodeState};
use usbflow::peer::PeerDaemon;
use usbflow::peer_config::{PeerConfig, DEFAULT_PEER_CONFIG};
use usbflow::print_table;
use usbflow::sysfs::Sysfs;
use usbflow::system;
use usbflow::tui::TuiOptions;

#[derive(Parser, Debug)]
#[command(
    name = "usbflow",
    version,
    about = "Realtime USB forwarding: every instance can send and receive USB ports",
    long_about = "usbflow runs a symmetric peer that can export local USB physical ports and attach \
ports advertised by other peers at the same time. Run without a subcommand to start the \
two-way peer daemon, or run `usbflow tui` to configure and manage it."
)]
struct Cli {
    /// Peer configuration file.
    #[arg(
        short,
        long,
        global = true,
        env = "USBFLOW_CONFIG",
        default_value = DEFAULT_PEER_CONFIG
    )]
    config: PathBuf,

    /// Override the configured log level (error|warn|info|debug|trace).
    #[arg(long, global = true)]
    log_level: Option<String>,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Interactive TUI: configure settings, then monitor and control the peer.
    Tui {
        /// Dashboard base URL (default: derived from `web_listen` in the config).
        #[arg(long)]
        url: Option<String>,
        /// Dashboard refresh interval in milliseconds.
        #[arg(long, default_value_t = 500)]
        refresh_ms: u64,
    },
    /// Validate the config and the kernel environment.
    Check,
    /// List local USB ports and whether they are enabled for sending.
    Ports {
        #[arg(long)]
        json: bool,
    },
}

#[derive(Serialize)]
struct PeerPortRow {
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
            eprintln!("usbflow: error: {err:#}");
            ExitCode::FAILURE
        }
    }
}

fn real_main() -> Result<ExitCode> {
    let cli = Cli::parse();
    let log_override = cli.log_level.as_deref();
    match cli.command {
        None => {
            let cfg = load_config(&cli.config)?;
            usbflow::init_tracing(log_override.unwrap_or_else(|| cfg.log_level()));
            let daemon = PeerDaemon::new(cfg)?;
            daemon.run()?;
            Ok(ExitCode::SUCCESS)
        }
        Some(Command::Check) => {
            let cfg = load_config(&cli.config)?;
            usbflow::init_tracing(log_override.unwrap_or_else(|| cfg.log_level()));
            peer_check(&cfg, &cli.config)
        }
        Some(Command::Ports { json }) => {
            let cfg = load_config(&cli.config)?;
            usbflow::init_tracing(log_override.unwrap_or_else(|| cfg.log_level()));
            peer_ports(&cfg, json)
        }
        Some(Command::Tui { url, refresh_ms }) => {
            let base = match url {
                Some(url) => url,
                None => usbflow::tui::web_url_from_config(&cli.config, "http://127.0.0.1:8080")
                    .unwrap_or_else(|_| "http://127.0.0.1:8080".to_string()),
            };
            let (send, receive) = usbflow::tui::peer_role_urls(&base);
            usbflow::tui::run(TuiOptions {
                node_url: send,
                client_url: receive,
                refresh: Duration::from_millis(refresh_ms.max(100)),
                config_path: cli.config,
            })?;
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn load_config(path: &Path) -> Result<PeerConfig> {
    if !path.exists() {
        bail!(
            "config {} belum ada; jalankan `usbflow tui --config {}` untuk mengatur semua setelan lalu simpan (tekan s)",
            path.display(),
            path.display()
        );
    }
    PeerConfig::load(path).with_context(|| format!("cannot load config {}", path.display()))
}

fn peer_check(cfg: &PeerConfig, path: &Path) -> Result<ExitCode> {
    cfg.validate()?;
    if !system::sysfs_available() {
        bail!("/sys/bus/usb is missing");
    }
    if !system::is_root() {
        bail!("peer daemon must run as root");
    }
    if !system::ensure_module("usbip-host", cfg.modprobe)? {
        bail!("usbip-host is not available");
    }
    if !system::ensure_module("vhci-hcd", cfg.modprobe)? {
        bail!("vhci-hcd is not available");
    }
    println!("config ok: {}", path.display());
    println!("peer_id: {}", cfg.peer_id());
    println!("usbip: {}", cfg.usbip_listen);
    println!("control: {}", cfg.control_listen);
    println!("web: {}", cfg.web_listen);
    println!("peers: {:?}", cfg.peers);
    Ok(ExitCode::SUCCESS)
}

fn peer_ports(cfg: &PeerConfig, json: bool) -> Result<ExitCode> {
    let sysfs = Sysfs::new();
    let ports = sysfs.physical_ports().context("cannot enumerate ports")?;
    let devices = sysfs.devices().unwrap_or_default();
    let state_path = cfg.node_config().state_file;
    let state: NodeState = load_or_default(&state_path)?;
    let rows: Vec<PeerPortRow> = ports
        .into_iter()
        .map(|port| {
            let dev = devices.iter().find(|dev| dev.device.busid == port.busid);
            PeerPortRow {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_invocation_defaults_to_peer_daemon() {
        let cli = Cli::try_parse_from(["usbflow"]).unwrap();
        assert!(cli.command.is_none());
        assert_eq!(cli.config, PathBuf::from(DEFAULT_PEER_CONFIG));
    }

    #[test]
    fn only_peer_oriented_subcommands_are_accepted() {
        let cli = Cli::try_parse_from([
            "usbflow",
            "tui",
            "--config",
            "/tmp/peer.toml",
            "--url",
            "http://127.0.0.1:8080",
            "--refresh-ms",
            "250",
        ])
        .unwrap();
        assert_eq!(cli.config, PathBuf::from("/tmp/peer.toml"));
        match cli.command {
            Some(Command::Tui { url, refresh_ms }) => {
                assert_eq!(url.as_deref(), Some("http://127.0.0.1:8080"));
                assert_eq!(refresh_ms, 250);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = Cli::try_parse_from(["usbflow", "ports", "--json"]).unwrap();
        assert!(matches!(cli.command, Some(Command::Ports { json: true })));
        let cli = Cli::try_parse_from(["usbflow", "check"]).unwrap();
        assert!(matches!(cli.command, Some(Command::Check)));

        for legacy in [
            "peer", "node", "client", "both", "server", "doctor", "list", "attach", "detach",
            "status", "local", "bind", "unbind",
        ] {
            assert!(
                Cli::try_parse_from(["usbflow", legacy]).is_err(),
                "legacy subcommand `{legacy}` must be removed"
            );
        }
    }

    #[test]
    fn legacy_connection_flags_are_rejected() {
        let cases: &[&[&str]] = &[
            &["usbflow", "--peer-url", "http://127.0.0.1:8080"],
            &["usbflow", "--node-url", "http://127.0.0.1:8080"],
            &["usbflow", "--client-url", "http://127.0.0.1:8080"],
            &["usbflow", "tui", "--node-url", "http://127.0.0.1:8080"],
            &["usbflow", "tui", "--client-url", "http://127.0.0.1:8080"],
            &["usbflow", "--peer-config", "/tmp/peer.toml"],
        ];
        for args in cases {
            assert!(
                Cli::try_parse_from(*args).is_err(),
                "legacy flag must be rejected: {args:?}"
            );
        }
    }
}
