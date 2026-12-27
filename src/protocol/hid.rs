//! Real keyboards over hidapi: the config collection (feature reports) and the notify collection (travel stream).

use super::{
    is_supported_vid, parse_travel_report, parse_vendor_report, Transport, VendorEvent,
    CONFIG_USAGE, CONFIG_USAGE_PAGE, NOTIFY_USAGE, REPORT_SIZE,
};
use anyhow::{anyhow, Context, Result};
use hidapi::{HidApi, HidDevice};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

pub struct HidTransport {
    dev: HidDevice,
    #[allow(dead_code)]
    product: String,
}

/// Whether a MonsGeek config collection is plugged in (refreshes the device list first).
pub fn keyboard_present(api: &mut HidApi) -> bool {
    if api.refresh_devices().is_err() {
        return true; // Unknown: don't treat it as unplugged.
    }
    let found = api
        .device_list()
        .any(|d| is_supported_vid(d.vendor_id()) && d.usage_page() == CONFIG_USAGE_PAGE && d.usage() == CONFIG_USAGE);
    found
}

/// USB Vendor ID used by Wooting / Wootility-compatible custom firmwares (e.g. fun60pro_cfw).
pub const WOOTING_VID: u16 = 0x31E3;
/// Wootility WebHID / raw command collection usage page.
pub const WOOTING_CMD_USAGE_PAGE: u16 = 0xFF55;
/// RongYuan / MonsGeek AT32F405 IAP bootloader HID usage page.
pub const BOOTLOADER_USAGE_PAGE: u16 = 0xFF01;
/// RongYuan / MonsGeek AT32F405 IAP bootloader USB Product ID.
pub const BOOTLOADER_PID: u16 = 0x502A;

/// Pick a specific, actionable error message when no MonsGeek config collection is present.
pub(crate) fn missing_device_message(devices: &[(u16, u16, u16)]) -> String {
    if let Some(&(vid, pid, _)) = devices.iter().find(|&&(vid, pid, up)| {
        is_supported_vid(vid) && (pid == BOOTLOADER_PID || up == BOOTLOADER_USAGE_PAGE)
    }) {
        return format!(
            "A MonsGeek/Akko keyboard is in Bootloader mode ({vid:04X}:{pid:04X}). Finish flashing firmware or replug the USB cable."
        );
    }
    if let Some(&(vid, pid, _)) = devices
        .iter()
        .find(|&&(vid, _, up)| vid == WOOTING_VID && up == WOOTING_CMD_USAGE_PAGE)
    {
        return format!(
            "Wootility-protocol keyboard detected ({vid:04X}:{pid:04X}). Monsgeek App only supports MonsGeek/Akko firmware (3151/38EE). Configure this firmware in Wootility (https://wootility.io), or flash MonsGeek firmware to use Monsgeek App."
        );
    }
    "No MonsGeek keyboard found. Plug it in with the USB cable and try again.".to_string()
}

impl HidTransport {
    /// Open the first MonsGeek/Akko config collection (VID 0x3151 / 0x38EE, usage page 0xFFFF, usage 2).
    pub fn open(api: &HidApi) -> Result<Self> {
        let info = api
            .device_list()
            .find(|d| {
                is_supported_vid(d.vendor_id())
                    && d.usage_page() == CONFIG_USAGE_PAGE
                    && d.usage() == CONFIG_USAGE
            })
            .ok_or_else(|| {
                let seen: Vec<(u16, u16, u16)> = api
                    .device_list()
                    .map(|d| (d.vendor_id(), d.product_id(), d.usage_page()))
                    .collect();
                anyhow!("{}", missing_device_message(&seen))
            })?;
        let product = info
            .product_string()
            .unwrap_or("MonsGeek keyboard")
            .to_string();
        let dev = info
            .open_device(api)
            .context("Couldn't open the keyboard. Close the official driver and try again.")?;
        Ok(Self { dev, product })
    }
}

impl Transport for HidTransport {
    fn send_feature(&mut self, data: &[u8; REPORT_SIZE]) -> Result<()> {
        let mut buf = [0u8; REPORT_SIZE + 1];
        buf[1..].copy_from_slice(data);
        self.dev
            .send_feature_report(&buf)
            .context("Sending to the keyboard failed")?;
        Ok(())
    }

    fn receive_feature(&mut self) -> Result<[u8; REPORT_SIZE]> {
        let mut buf = [0u8; REPORT_SIZE + 1];
        let n = self
            .dev
            .get_feature_report(&mut buf)
            .context("Reading from the keyboard failed")?;
        let mut out = [0u8; REPORT_SIZE];
        // Windows returns the report id first; skip it when present.
        let src = match n {
            n if n == REPORT_SIZE + 1 => &buf[1..],
            REPORT_SIZE => &buf[..REPORT_SIZE],
            _ => return Err(anyhow!("Incomplete keyboard reply: {n} bytes")),
        };
        out.copy_from_slice(src);
        Ok(out)
    }

    fn name(&self) -> String {
        self.product.clone()
    }
}

/// Locks a mutex, recovering the data if a panicking thread poisoned it.
pub fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Latest travel per matrix key in raw steps, filled by a stream reader.
pub type TravelBuffer = Arc<Mutex<Vec<u16>>>;

/// Reads the notify collection on a background thread for the whole connection:
/// `[5, 27, lo, hi, index]` travel reports fill the buffers (the caller turns the stream on and
/// off with `KeyboardClient::set_travel_stream`); other notifications go to `events`.
pub struct TravelStream {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    pub buffer: TravelBuffer,
    pub peaks: TravelBuffer,
    /// Reports received since start (for rate display).
    pub count: Arc<Mutex<u64>>,
}

impl TravelStream {
    pub fn open(api: &HidApi, events: async_channel::Sender<VendorEvent>) -> Result<Self> {
        let info = api
            .device_list()
            .find(|d| {
                is_supported_vid(d.vendor_id())
                    && d.usage_page() == CONFIG_USAGE_PAGE
                    && d.usage() == NOTIFY_USAGE
            })
            .ok_or_else(|| anyhow!("The keyboard's notify collection wasn't found"))?;
        let dev = info
            .open_device(api)
            .context("Couldn't open the keyboard's notify collection")?;
        Ok(Self::spawn(
            move |buf| dev.read_timeout(buf, 50).map_err(|e| anyhow!(e)),
            Some(events),
        ))
    }

    /// Run a reader over any source of input reports (the mock uses this too).
    pub fn spawn(
        mut read: impl FnMut(&mut [u8]) -> Result<usize> + Send + 'static,
        events: Option<async_channel::Sender<VendorEvent>>,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let buffer: TravelBuffer = Arc::new(Mutex::new(vec![0; super::MATRIX_KEYS]));
        let peaks: TravelBuffer = Arc::new(Mutex::new(vec![0; super::MATRIX_KEYS]));
        let count = Arc::new(Mutex::new(0u64));
        let (s, b, c) = (stop.clone(), buffer.clone(), count.clone());
        let p = peaks.clone();
        let thread = std::thread::spawn(move || {
            let mut buf = [0u8; REPORT_SIZE + 1];
            // Report a failing read once per run of errors, so the app can check for an unplug.
            let mut failing = false;
            while !s.load(Ordering::Relaxed) {
                match read(&mut buf) {
                    Ok(0) => failing = false,
                    Ok(n) => {
                        failing = false;
                        if let Some((i, v)) = parse_travel_report(&buf[..n]) {
                            // A poisoned lock only means another reader panicked mid-update;
                            // the u16 values are still usable.
                            lock(&b)[i] = v;
                            let mut peaks = lock(&p);
                            peaks[i] = peaks[i].max(v);
                            *lock(&c) += 1;
                        } else if let (Some(e), Some(tx)) = (parse_vendor_report(&buf[..n]), &events) {
                            let _ = tx.try_send(e);
                        }
                    }
                    Err(_) => {
                        if !std::mem::replace(&mut failing, true) {
                            if let Some(tx) = &events {
                                let _ = tx.try_send(VendorEvent::Lost);
                            }
                        }
                        std::thread::sleep(std::time::Duration::from_millis(100))
                    }
                }
            }
        });
        Self {
            stop,
            thread: Some(thread),
            buffer,
            peaks,
            count,
        }
    }
}

impl Drop for TravelStream {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn peaks_keep_reports_between_ui_frames() {
        let (done, received) = mpsc::channel();
        let mut report = 0;
        let stream = TravelStream::spawn(
            move |buf| {
            report += 1;
            match report {
                1 => {
                    buf[..5].copy_from_slice(&[5, 27, 94, 1, 14]);
                    Ok(5)
                }
                2 => {
                    buf[..5].copy_from_slice(&[5, 27, 0, 0, 14]);
                    Ok(5)
                }
                _ => {
                    if report == 3 {
                        done.send(()).unwrap();
                    }
                    std::thread::sleep(Duration::from_millis(2));
                    Ok(0)
                }
            }
        },
            None,
        );
        received.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(stream.buffer.lock().unwrap()[14], 0);
        assert_eq!(stream.peaks.lock().unwrap()[14], 350);
        assert_eq!(*stream.count.lock().unwrap(), 2);
    }

    #[test]
    fn failing_reads_report_lost_once_per_run_of_errors() {
        let (tx, rx) = async_channel::unbounded();
        let mut call = 0;
        let stream = TravelStream::spawn(
            move |_buf| {
                call += 1;
                match call {
                    // Two failures in a row, a good read, then failures again.
                    1 | 2 | 4 | 5 => Err(anyhow!("device gone")),
                    3 => Ok(0),
                    _ => {
                        std::thread::sleep(Duration::from_millis(5));
                        Ok(0)
                    }
                }
            },
            Some(tx),
        );
        let first = rx.recv_blocking().unwrap();
        let second = rx.recv_blocking().unwrap();
        drop(stream);
        assert_eq!((first, second), (VendorEvent::Lost, VendorEvent::Lost));
        assert!(rx.try_recv().is_err(), "one report per run of errors");
    }

    #[test]
    fn missing_device_message_identifies_bootloader_and_wootility_cfw() {
        let empty = missing_device_message(&[]);
        assert!(empty.contains("No MonsGeek keyboard found"), "{empty}");

        let boot = missing_device_message(&[(0x3151, 0x502A, 0xFF01)]);
        assert!(boot.contains("Bootloader mode"), "{boot}");
        assert!(boot.contains("3151:502A"), "{boot}");

        let woot = missing_device_message(&[(0x31E3, 0x1221, 0xFF55)]);
        assert!(woot.contains("Wootility"), "{woot}");
        assert!(woot.contains("31E3:1221"), "{woot}");
    }
}
