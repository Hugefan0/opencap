//! A serial line without a serial port: a pair of pseudo terminals. The driver under test opens [`SerialBus::path`] like
//! `/dev/ttyUSB0`, and every simulated device that is attached hears what the driver sends, as on an RS-485 bus.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use tokio::io::{split, AsyncReadExt, AsyncWriteExt, DuplexStream, WriteHalf};
use tokio::sync::Mutex as AsyncMutex;
use tokio::task::JoinHandle;
use tokio_serial::{SerialPort, SerialStream};

use crate::lock;

/// A line, for as long as this lives.
pub struct SerialBus {
    path: PathBuf,
    /// Held open, or the line would end whenever the driver closes its side.
    _driver_side: std::fs::File,
    line: Arc<AsyncMutex<WriteHalf<SerialStream>>>,
    devices: Arc<AsyncMutex<Vec<WriteHalf<DuplexStream>>>>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
}

impl Drop for SerialBus {
    fn drop(&mut self) {
        lock(&self.tasks).iter().for_each(JoinHandle::abort);
    }
}

impl SerialBus {
    /// `echo`: the driver hears itself, as over an adapter for two wires that does not hold the echo back.
    pub fn open(echo: bool) -> std::io::Result<Self> {
        let (devices_side, driver_side) = SerialStream::pair()?;
        let path: PathBuf =
            driver_side.name().ok_or_else(|| std::io::Error::other("the pseudo terminal has no name"))?.into();
        // a plain file in its place: a `SerialStream` keeps the lock that the driver wants
        let held = std::fs::OpenOptions::new().read(true).write(true).open(&path)?;
        drop(driver_side);
        let (mut from_driver, to_driver) = split(devices_side);
        let line = Arc::new(AsyncMutex::new(to_driver));
        let devices: Arc<AsyncMutex<Vec<WriteHalf<DuplexStream>>>> = Arc::default();
        let (all, back) = (devices.clone(), line.clone());
        let task = tokio::spawn(async move {
            let mut buf = [0u8; 1024];
            while let Ok(n @ 1..) = from_driver.read(&mut buf).await {
                if echo {
                    let _ = back.lock().await.write_all(&buf[..n]).await;
                }
                for device in all.lock().await.iter_mut() {
                    let _ = device.write_all(&buf[..n]).await; // a device that is gone does not hear it
                }
            }
        });
        Ok(Self { path, _driver_side: held, line, devices, tasks: Mutex::new(vec![task]) })
    }

    /// The port the driver opens.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The end of the line for one more device.
    pub async fn attach(&self) -> DuplexStream {
        let (device, bus) = tokio::io::duplex(64 * 1024);
        let (mut from_device, to_device) = split(bus);
        self.devices.lock().await.push(to_device);
        let line = self.line.clone();
        lock(&self.tasks).push(tokio::spawn(async move {
            let mut buf = [0u8; 1024];
            while let Ok(n @ 1..) = from_device.read(&mut buf).await {
                if line.lock().await.write_all(&buf[..n]).await.is_err() {
                    return;
                }
            }
        }));
        device
    }
}
