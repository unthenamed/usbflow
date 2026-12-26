//! Client-side protocol tests against a fake USB/IP server.
//!
//! These do not touch sysfs or the kernel; they verify the Rust USB/IP control
//! plane (devlist, import) over a real TCP socket without authentication.

use std::net::TcpListener;
use std::thread;
use std::time::Duration;

use usbflow::client::{self, Endpoint};
use usbip_proto::{
    self, ExportableDevice, UsbDevice, UsbInterface, OP_REP_IMPORT, OP_REQ_DEVLIST, OP_REQ_IMPORT,
    ST_DEV_BUSY, USB_SPEED_HIGH,
};

fn device() -> UsbDevice {
    UsbDevice {
        path: "/sys/devices/platform/vhci_hcd.0/usb3/3-1".into(),
        busid: "3-1".into(),
        busnum: 3,
        devnum: 1,
        speed: USB_SPEED_HIGH,
        id_vendor: 0x0627,
        id_product: 0x0001,
        bcd_device: 0x0001,
        b_device_class: 0,
        b_device_subclass: 0,
        b_device_protocol: 0,
        b_configuration_value: 1,
        b_num_configurations: 1,
        b_num_interfaces: 1,
    }
}

fn exported() -> ExportableDevice {
    ExportableDevice {
        device: device(),
        interfaces: vec![UsbInterface {
            class: 3,
            subclass: 1,
            protocol: 1,
        }],
    }
}

fn listener() -> (TcpListener, Endpoint) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    (
        listener,
        Endpoint {
            host: "127.0.0.1".into(),
            port: addr.port(),
        },
    )
}

#[test]
fn list_reads_a_devlist() {
    let (listener, endpoint) = listener();
    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let header = usbip_proto::recv_op(&mut stream).unwrap();
        assert_eq!(header.code, OP_REQ_DEVLIST);
        usbip_proto::send_devlist(&mut stream, &[exported()]).unwrap();
    });

    let devices = client::list(&endpoint, Duration::from_secs(2)).unwrap();
    assert_eq!(devices, vec![exported()]);
    handle.join().unwrap();
}

#[test]
fn import_returns_device_and_busid() {
    let (listener, endpoint) = listener();
    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let header = usbip_proto::recv_op(&mut stream).unwrap();
        assert_eq!(header.code, OP_REQ_IMPORT);
        let busid = usbip_proto::recv_busid(&mut stream).unwrap();
        assert_eq!(busid, "3-1");
        usbip_proto::send_import_reply(&mut stream, &device()).unwrap();
        // Keep the socket open until the client has read the reply.
        thread::sleep(Duration::from_millis(50));
    });

    let imported = client::import(&endpoint, "3-1", Duration::from_secs(2)).unwrap();
    assert_eq!(imported.device, device());
    assert_eq!(imported.device.devid(), (3 << 16) | 1);
    drop(imported);
    handle.join().unwrap();
}

#[test]
fn import_reports_busy() {
    let (listener, endpoint) = listener();
    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let header = usbip_proto::recv_op(&mut stream).unwrap();
        assert_eq!(header.code, OP_REQ_IMPORT);
        let _ = usbip_proto::recv_busid(&mut stream).unwrap();
        usbip_proto::send_op(&mut stream, OP_REP_IMPORT, ST_DEV_BUSY).unwrap();
    });

    let err = client::import(&endpoint, "3-1", Duration::from_secs(2)).unwrap_err();
    assert!(format!("{err:#}").contains("busy"));
    handle.join().unwrap();
}
