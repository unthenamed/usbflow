//! usbflow — realtime USB forwarding between Linux machines.
//!
//! The control plane is implemented in Rust (USB/IP v1.1.1 handshake, ACL,
//! authentication, device lifecycle); the data plane is the in-kernel
//! `usbip-host` + `vhci-hcd` pair, which is what makes the remote device look
//! like a native USB device to every application.

pub mod auth;
pub mod client;
pub mod client_config;
pub mod client_daemon;
pub mod config;
pub mod control;
pub mod daemon_state;
pub mod doctor;
pub mod export;
pub mod node;
pub mod node_config;
pub mod patterns;
pub mod peer;
pub mod peer_config;
pub mod ports;
pub mod server;
pub mod state;
pub mod sysfs;
pub mod system;
pub mod tui;
pub mod uevent;
pub mod vhci;
pub mod web;

pub use config::Config;

/// Initialise stderr logging. `RUST_LOG` overrides the configured level.
pub fn init_tracing(level: &str) {
    use tracing_subscriber::EnvFilter;
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(format!("usbflow={level},usbip_proto={level}")));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .with_writer(std::io::stderr)
        .try_init();
}

/// Format a table with simple two-space padding.
pub fn print_table(headers: &[&str], rows: &[Vec<String>]) {
    let mut widths: Vec<usize> = headers.iter().map(|h| h.len()).collect();
    for row in rows {
        for (i, cell) in row.iter().enumerate() {
            if i < widths.len() {
                widths[i] = widths[i].max(cell.len());
            }
        }
    }
    let mut line = String::new();
    for (i, h) in headers.iter().enumerate() {
        if i > 0 {
            line.push_str("  ");
        }
        line.push_str(&format!("{h:<width$}", width = widths[i]));
    }
    println!("{}", line.trim_end());
    for row in rows {
        let mut line = String::new();
        for (i, cell) in row.iter().enumerate() {
            if i > 0 {
                line.push_str("  ");
            }
            line.push_str(&format!("{cell:<width$}", width = widths[i]));
        }
        println!("{}", line.trim_end());
    }
}
