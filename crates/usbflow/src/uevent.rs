//! NETLINK_KOBJECT_UEVENT listener.
//!
//! Polling sysfs every few hundred milliseconds can miss a USB device that
//! only exists briefly (DFU/bootloader modes). The kernel publishes device
//! add/remove events immediately; the node uses them to re-scan at once.

use std::io;
use std::mem::size_of;
use std::os::fd::RawFd;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result};

/// Spawn a listener that sends `()` for every USB-related uevent. The thread
/// exits when the receiver is dropped.
pub fn spawn(tx: mpsc::Sender<()>) -> Result<()> {
    let fd = open_socket().context("cannot open NETLINK_KOBJECT_UEVENT socket")?;
    thread::Builder::new()
        .name("usbflow-uevent".into())
        .spawn(move || {
            let mut buf = [0u8; 16 * 1024];
            loop {
                let n = unsafe {
                    libc::recv(
                        fd,
                        buf.as_mut_ptr().cast::<libc::c_void>(),
                        buf.len(),
                        libc::MSG_TRUNC,
                    )
                };
                if n < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    tracing::warn!(error = %err, "uevent listener stopped");
                    break;
                }
                if n == 0 {
                    thread::sleep(Duration::from_millis(10));
                    continue;
                }
                let len = n as usize;
                if len > buf.len() {
                    // Truncated datagram: trigger a full rescan rather than
                    // parsing a partial message that may miss SUBSYSTEM=usb.
                    let _ = tx.send(());
                    continue;
                }
                let msg = String::from_utf8_lossy(&buf[..len]);
                if relevant(&msg) && tx.send(()).is_err() {
                    break;
                }
            }
            unsafe { libc::close(fd) };
        })?;
    Ok(())
}

fn open_socket() -> Result<RawFd> {
    let fd = unsafe {
        libc::socket(
            libc::AF_NETLINK,
            libc::SOCK_DGRAM | libc::SOCK_CLOEXEC,
            libc::NETLINK_KOBJECT_UEVENT,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error().into());
    }
    let mut addr: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
    addr.nl_family = libc::AF_NETLINK as u16;
    addr.nl_groups = 1; // kernel events
    let rc = unsafe {
        libc::bind(
            fd,
            (&addr as *const libc::sockaddr_nl).cast::<libc::sockaddr>(),
            size_of::<libc::sockaddr_nl>() as libc::socklen_t,
        )
    };
    if rc < 0 {
        let err = io::Error::last_os_error();
        unsafe { libc::close(fd) };
        return Err(err.into());
    }
    Ok(fd)
}

fn relevant(msg: &str) -> bool {
    msg.contains("SUBSYSTEM=usb")
        || msg.contains("DRIVER=usbip-host")
        || (msg.contains("@/devices/") && msg.contains("/usb"))
}
