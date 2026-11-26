//! USB transport for the RR-60 using Linux usbfs (through `nusb`, no libusb needed).

use crate::driver::Transport;
use futures_lite::future::{block_on, or};
use nusb::transfer::{Direction, EndpointType, RequestBuffer};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

/// Epson's USB vendor id.
pub const EPSON_VID: u16 = 0x04B8;
/// RR-60 product id (ES022F.plist `ESProductID`).
pub const RR60_PID: u16 = 0x018C;

#[derive(Clone, Debug, PartialEq)]
pub struct FoundDevice {
    pub vendor: u16,
    pub product: u16,
    pub bus: u8,
    pub address: u8,
    pub name: String,
    pub serial: Option<String>,
    pub is_rr60: bool,
}

impl FoundDevice {
    pub fn label(&self) -> String {
        format!(
            "{} (USB {:04x}:{:04x}, bus {} device {})",
            self.name, self.vendor, self.product, self.bus, self.address
        )
    }
}

/// List Epson devices on the USB bus; the RR-60 first.
pub fn find_devices() -> Vec<FoundDevice> {
    let Ok(list) = nusb::list_devices() else { return vec![] };
    let mut out: Vec<FoundDevice> = list
        .filter(|d| d.vendor_id() == EPSON_VID)
        .map(|d| {
            let is_rr60 = d.product_id() == RR60_PID;
            let name = d
                .product_string()
                .map(|s| s.to_string())
                .unwrap_or_else(|| if is_rr60 { "EPSON RR-60".into() } else { "Epson device".into() });
            FoundDevice {
                vendor: d.vendor_id(),
                product: d.product_id(),
                bus: d.bus_number(),
                address: d.device_address(),
                name,
                serial: d.serial_number().map(|s| s.to_string()),
                is_rr60,
            }
        })
        .collect();
    out.sort_by_key(|d| !d.is_rr60);
    out
}

pub struct UsbTransport {
    iface: nusb::Interface,
    ep_in: u8,
    ep_out: u8,
    max_packet: usize,
    timeout: Duration,
}

impl UsbTransport {
    pub fn open(dev: &FoundDevice) -> Result<Self, String> {
        let info = nusb::list_devices()
            .map_err(|e| format!("cannot list USB devices: {e}"))?
            .find(|d| d.bus_number() == dev.bus && d.device_address() == dev.address)
            .ok_or("the scanner was unplugged")?;
        let device = info.open().map_err(|e| permission_hint(e.to_string()))?;
        let config = device
            .active_configuration()
            .map_err(|e| format!("cannot read USB configuration: {e}"))?;
        let mut ep_in = None;
        let mut ep_out = None;
        let mut iface_no = 0u8;
        let mut max_packet = 512usize;
        'outer: for group in config.interfaces() {
            for alt in group.alt_settings() {
                let mut i = None;
                let mut o = None;
                for ep in alt.endpoints() {
                    if ep.transfer_type() == EndpointType::Bulk {
                        match ep.direction() {
                            Direction::In => {
                                i = Some(ep.address());
                                max_packet = ep.max_packet_size().max(64);
                            }
                            Direction::Out => o = Some(ep.address()),
                        }
                    }
                }
                if let (Some(i), Some(o)) = (i, o) {
                    ep_in = Some(i);
                    ep_out = Some(o);
                    iface_no = alt.interface_number();
                    break 'outer;
                }
            }
        }
        let (Some(ep_in), Some(ep_out)) = (ep_in, ep_out) else {
            return Err("the scanner has no bulk endpoints".into());
        };
        let iface = device
            .detach_and_claim_interface(iface_no)
            .map_err(|e| permission_hint(format!("cannot claim the scanner: {e}")))?;
        let _ = iface.clear_halt(ep_in);
        let _ = iface.clear_halt(ep_out);
        Ok(Self { iface, ep_in, ep_out, max_packet, timeout: Duration::from_secs(30) })
    }
}

fn permission_hint(msg: String) -> String {
    if msg.contains("ermission") || msg.contains("denied") || msg.contains("EACCES") {
        format!(
            "{msg}. Linux needs permission to use the scanner: run the included \
             linux/install-udev-rule.sh once with sudo, then unplug and replug the RR-60."
        )
    } else {
        msg
    }
}

/// A future that becomes ready after a delay (simple timer for transfer timeouts).
struct Delay {
    state: Arc<Mutex<(bool, Option<Waker>)>>,
}

impl Delay {
    fn new(d: Duration) -> Self {
        let state = Arc::new(Mutex::new((false, None::<Waker>)));
        let s2 = state.clone();
        std::thread::spawn(move || {
            std::thread::sleep(d);
            let mut g = s2.lock().unwrap();
            g.0 = true;
            if let Some(w) = g.1.take() {
                w.wake();
            }
        });
        Self { state }
    }
}

impl Future for Delay {
    type Output = ();
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let mut g = self.state.lock().unwrap();
        if g.0 {
            Poll::Ready(())
        } else {
            g.1 = Some(cx.waker().clone());
            Poll::Pending
        }
    }
}

impl Transport for UsbTransport {
    fn write(&mut self, data: &[u8]) -> Result<(), String> {
        let fut = async { Some(self.iface.bulk_out(self.ep_out, data.to_vec()).await) };
        let timeout = async {
            Delay::new(self.timeout).await;
            None
        };
        match block_on(or(fut, timeout)) {
            Some(c) => c.status.map_err(|e| format!("USB write failed: {e}")),
            None => Err("the scanner did not accept data (timeout)".into()),
        }
    }

    fn read(&mut self, len: usize) -> Result<Vec<u8>, String> {
        let mut out = Vec::with_capacity(len);
        while out.len() < len {
            let want = len - out.len();
            // Ask in whole packets so the kernel never sees an overflow.
            let ask = want.div_ceil(self.max_packet) * self.max_packet;
            let ep = self.ep_in;
            let fut = async { Some(self.iface.bulk_in(ep, RequestBuffer::new(ask)).await) };
            let timeout = async {
                Delay::new(self.timeout).await;
                None
            };
            let c = block_on(or(fut, timeout)).ok_or("the scanner stopped answering (timeout)")?;
            let data = c.into_result().map_err(|e| format!("USB read failed: {e}"))?;
            if data.is_empty() {
                continue;
            }
            out.extend_from_slice(&data);
        }
        out.truncate(len);
        Ok(out)
    }

    fn describe(&self) -> String {
        format!("USB bulk in 0x{:02x} / out 0x{:02x}", self.ep_in, self.ep_out)
    }
}
