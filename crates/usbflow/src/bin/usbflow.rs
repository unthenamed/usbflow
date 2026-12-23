use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use clap::{Args, Parser, Subcommand};
use serde::Serialize;
use usbflow::client::{self, Endpoint};
use usbflow::client_config::{ClientConfig, DEFAULT_CLIENT_CONFIG};
use usbflow::client_daemon::ClientDaemon;
use usbflow::config::{Config, DEFAULT_CONFIG_PATH};
use usbflow::daemon_state::{load_or_default, NodeState};
use usbflow::doctor::{self, Level};
use usbflow::export;
use usbflow::node::NodeDaemon;
use usbflow::node_config::{NodeConfig, DEFAULT_NODE_CONFIG};
use usbflow::peer::PeerDaemon;
use usbflow::peer_config::{PeerConfig, DEFAULT_PEER_CONFIG};
use usbflow::print_table;
use usbflow::server::Server;
use usbflow::sysfs::Sysfs;
use usbflow::system;
use usbflow::vhci::Vhci;
use usbip_proto::ExportableDevice;

#[derive(Parser, Debug)]
#[command(
    name = "usbflow",
    version,
    about = "Realtime USB forwarding: symmetric peers that can both send and receive ports",
    long_about = None
)]
struct Cli {
    /// Override the configured log level (error|warn|info|debug|trace).
    #[arg(long, global = true)]
    log_level: Option<String>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Run as a symmetric peer: send local USB ports and use peers' ports.
    Peer {
        /// Peer configuration file.
        #[arg(short, long, global = true, default_value = DEFAULT_PEER_CONFIG)]
        config: PathBuf,

        #[command(subcommand)]
        command: Option<PeerCommand>,
    },

    /// Run as a node: expose local USB physical ports to clients.
    Node {
        /// Node configuration file.
        #[arg(short, long, global = true, default_value = DEFAULT_NODE_CONFIG)]
        config: PathBuf,

        #[command(subcommand)]
        command: Option<NodeCommand>,
    },

    /// Run as a client: consume USB ports from registered nodes.
    Client {
        /// Client configuration file.
        #[arg(short, long, global = true, default_value = DEFAULT_CLIENT_CONFIG)]
        config: PathBuf,

        #[command(subcommand)]
        command: Option<ClientCommand>,
    },

    /// Run both the node and client daemons in this process.
    Both {
        /// Node configuration file.
        #[arg(short = 'n', long = "node-config", default_value = DEFAULT_NODE_CONFIG)]
        node_config: PathBuf,

        /// Client configuration file.
        #[arg(short = 'c', long = "client-config", default_value = DEFAULT_CLIENT_CONFIG)]
        client_config: PathBuf,
    },

    /// Interactive terminal UI for peer/node/client status and control.
    Tui {
        /// Symmetric peer dashboard URL (one URL controls both directions).
        #[arg(long)]
        peer_url: Option<String>,
        /// Peer configuration used to derive the dashboard URL.
        #[arg(short = 'p', long = "peer-config")]
        peer_config: Option<PathBuf>,
        /// Node dashboard URL (legacy split node/client mode).
        #[arg(long)]
        node_url: Option<String>,
        /// Client dashboard URL (legacy split node/client mode).
        #[arg(long)]
        client_url: Option<String>,
        /// Node configuration used to derive the dashboard URL.
        #[arg(short = 'n', long = "node-config")]
        node_config: Option<PathBuf>,
        /// Client configuration used to derive the dashboard URL.
        #[arg(short = 'c', long = "client-config")]
        client_config: Option<PathBuf>,
        /// Dashboard refresh interval in milliseconds.
        #[arg(long, default_value_t = 500)]
        refresh_ms: u64,
    },

    /// Classic USB/IP server (formerly usbflowd).
    Server {
        /// Server configuration file.
        #[arg(short, long, global = true, default_value = DEFAULT_CONFIG_PATH)]
        config: PathBuf,

        #[command(subcommand)]
        command: Option<ServerCommand>,
    },

    /// List devices exported by a remote node/server.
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

#[derive(Subcommand, Debug)]
enum PeerCommand {
    /// Run the peer daemon (default).
    Run,
    /// Validate the config and the kernel environment.
    Check,
    /// List local USB ports and whether they are enabled for sending.
    Ports {
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug)]
enum NodeCommand {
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

#[derive(Subcommand, Debug)]
enum ClientCommand {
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

#[derive(Subcommand, Debug)]
enum ServerCommand {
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

#[derive(Serialize)]
struct VhciRow {
    hub: String,
    port: u32,
    status: String,
    speed: u32,
    busid: String,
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

#[derive(Serialize)]
struct NodePortRow {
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
    let log_override = cli.log_level.as_deref();
    match cli.command {
        Command::Peer { config, command } => {
            let cfg = PeerConfig::load(&config)?;
            usbflow::init_tracing(log_override.unwrap_or_else(|| cfg.log_level()));
            match command.unwrap_or(PeerCommand::Run) {
                PeerCommand::Run => {
                    let daemon = PeerDaemon::new(cfg)?;
                    daemon.run()?;
                    Ok(ExitCode::SUCCESS)
                }
                PeerCommand::Check => peer_check(&cfg, &config),
                PeerCommand::Ports { json } => node_ports(&cfg.node_config(), json),
            }
        }
        Command::Node { config, command } => {
            let cfg = NodeConfig::load(&config)?;
            usbflow::init_tracing(log_override.unwrap_or_else(|| cfg.log_level()));
            match command.unwrap_or(NodeCommand::Run) {
                NodeCommand::Run => {
                    let daemon = NodeDaemon::new(cfg)?;
                    daemon.run()?;
                    Ok(ExitCode::SUCCESS)
                }
                NodeCommand::Check => node_check(&cfg, &config),
                NodeCommand::Ports { json } => node_ports(&cfg, json),
            }
        }
        Command::Client { config, command } => {
            let cfg = ClientConfig::load(&config)?;
            usbflow::init_tracing(log_override.unwrap_or_else(|| cfg.log_level()));
            match command.unwrap_or(ClientCommand::Run) {
                ClientCommand::Run => {
                    let daemon = ClientDaemon::new(cfg)?;
                    daemon.run()?;
                    Ok(ExitCode::SUCCESS)
                }
                ClientCommand::Check => client_check(&cfg, &config),
                ClientCommand::Status { json } => client_status(&cfg, json),
            }
        }
        Command::Both {
            node_config,
            client_config,
        } => {
            run_both(&node_config, &client_config, log_override)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Tui {
            peer_url,
            peer_config,
            node_url,
            client_url,
            node_config,
            client_config,
            refresh_ms,
        } => {
            let explicit_split = node_url.is_some()
                || client_url.is_some()
                || node_config.is_some()
                || client_config.is_some();
            let peer_mode = peer_url.is_some()
                || peer_config.is_some()
                || (!explicit_split && Path::new(DEFAULT_PEER_CONFIG).exists());
            let (node_url, client_url, peer) = if peer_mode {
                let base = match peer_url {
                    Some(url) => url,
                    None => {
                        let path =
                            peer_config.unwrap_or_else(|| PathBuf::from(DEFAULT_PEER_CONFIG));
                        usbflow::tui::web_url_from_config(&path, "http://127.0.0.1:8080")?
                    }
                };
                let (send, receive) = usbflow::tui::peer_role_urls(&base);
                (send, receive, true)
            } else {
                let node_config = node_config.unwrap_or_else(|| PathBuf::from(DEFAULT_NODE_CONFIG));
                let client_config =
                    client_config.unwrap_or_else(|| PathBuf::from(DEFAULT_CLIENT_CONFIG));
                let node_url = match node_url {
                    Some(url) => url,
                    None => {
                        usbflow::tui::web_url_from_config(&node_config, "http://127.0.0.1:8080")?
                    }
                };
                let client_url = match client_url {
                    Some(url) => url,
                    None => {
                        usbflow::tui::web_url_from_config(&client_config, "http://127.0.0.1:8081")?
                    }
                };
                (node_url, client_url, false)
            };
            usbflow::tui::run(usbflow::tui::TuiOptions {
                node_url,
                client_url,
                refresh: Duration::from_millis(refresh_ms.max(100)),
                peer,
            })?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Server { config, command } => match command.unwrap_or(ServerCommand::Run) {
            ServerCommand::Run => {
                let cfg = Config::load(&config)?;
                usbflow::init_tracing(log_override.unwrap_or_else(|| cfg.log_level()));
                let server = Server::new(cfg)?;
                server.run()?;
                Ok(ExitCode::SUCCESS)
            }
            ServerCommand::Check => {
                usbflow::init_tracing(log_override.unwrap_or("warn"));
                server_check(&config)
            }
            ServerCommand::Devices { json } => {
                usbflow::init_tracing(log_override.unwrap_or("warn"));
                server_devices(json)
            }
        },
        command => {
            usbflow::init_tracing(log_override.unwrap_or("warn"));
            run_classic(command)
        }
    }
}

fn run_both(node_config: &Path, client_config: &Path, log_override: Option<&str>) -> Result<()> {
    let node_cfg = NodeConfig::load(node_config)?;
    let client_cfg = ClientConfig::load(client_config)?;
    usbflow::init_tracing(log_override.unwrap_or_else(|| node_cfg.log_level()));
    let node = NodeDaemon::new(node_cfg)?;
    let client = ClientDaemon::new(client_cfg)?;
    let node_shutdown = node.shutdown_handle();
    let client_shutdown = client.shutdown_handle();
    let node_thread = thread::Builder::new()
        .name("usbflow-node".into())
        .spawn(move || node.run())?;
    let client_thread = thread::Builder::new()
        .name("usbflow-client".into())
        .spawn(move || client.run())?;

    while !node_thread.is_finished() && !client_thread.is_finished() {
        thread::sleep(Duration::from_millis(100));
    }
    // One role stopped (error or signal): ask the other one to shut down so
    // both device exports and vhci attachments are released cleanly.
    node_shutdown.store(true, Ordering::Relaxed);
    client_shutdown.store(true, Ordering::Relaxed);
    let node_result = node_thread
        .join()
        .map_err(|_| anyhow!("node thread panicked"))?;
    let client_result = client_thread
        .join()
        .map_err(|_| anyhow!("client thread panicked"))?;
    match (node_result, client_result) {
        (Err(err), _) => Err(err),
        (_, Err(err)) => Err(err),
        _ => Ok(()),
    }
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

fn node_check(cfg: &NodeConfig, path: &Path) -> Result<ExitCode> {
    cfg.validate()?;
    if !system::sysfs_available() {
        bail!("/sys/bus/usb is missing");
    }
    if !system::is_root() {
        bail!("node daemon must run as root");
    }
    if !system::ensure_module("usbip-host", cfg.modprobe)? {
        bail!("usbip-host is not available");
    }
    println!("config ok: {}", path.display());
    println!("node_id: {}", cfg.node_id());
    println!("usbip: {}", cfg.usbip_listen);
    println!("web: {}", cfg.web_listen);
    println!("clients: {:?}", cfg.clients);
    Ok(ExitCode::SUCCESS)
}

fn node_ports(cfg: &NodeConfig, json: bool) -> Result<ExitCode> {
    let sysfs = Sysfs::new();
    let ports = sysfs.physical_ports().context("cannot enumerate ports")?;
    let devices = sysfs.devices().unwrap_or_default();
    let state: NodeState = load_or_default(&cfg.state_file)?;
    let rows: Vec<NodePortRow> = ports
        .into_iter()
        .map(|port| {
            let dev = devices.iter().find(|dev| dev.device.busid == port.busid);
            NodePortRow {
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

fn client_check(cfg: &ClientConfig, path: &Path) -> Result<ExitCode> {
    cfg.validate()?;
    if !system::sysfs_available() {
        bail!("/sys/bus/usb is missing");
    }
    if !system::is_root() {
        bail!("client daemon must run as root");
    }
    if !system::ensure_module("vhci-hcd", cfg.modprobe)? {
        bail!("vhci-hcd is not available");
    }
    println!("config ok: {}", path.display());
    println!("control: {}", cfg.listen);
    println!("web: {}", cfg.web_listen);
    println!("auto_approve: {}", cfg.auto_approve);
    println!("auto_attach: {}", cfg.auto_attach);
    Ok(ExitCode::SUCCESS)
}

fn client_status(cfg: &ClientConfig, json: bool) -> Result<ExitCode> {
    let vhci = Vhci::ensure(Path::new("/sys"), cfg.modprobe)?;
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

fn server_check(path: &Path) -> Result<ExitCode> {
    let (cfg, config_error) = match Config::load(path) {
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

fn server_devices(json: bool) -> Result<ExitCode> {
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

fn run_classic(command: Command) -> Result<ExitCode> {
    match command {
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
        _ => unreachable!("role commands are handled before run_classic"),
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
