//! 16550A UART serial console (COM1 on PIO 0x3F8..=0x3FF, IRQ 4) via `vm-superio`.

use std::collections::VecDeque;
use std::io::{self, Write};
use std::sync::{Arc, Mutex};
use vm_superio::serial::NoEvents;
use vm_superio::{Serial, Trigger};
use vmm_sys_util::eventfd::EventFd;

/// Bridges `vm-superio` UART interrupts to a KVM `irqfd`.
pub struct EventFdTrigger(pub EventFd);

impl Trigger for EventFdTrigger {
    type E = io::Error;

    fn trigger(&self) -> Result<(), Self::E> {
        self.0.write(1)
    }
}

/// Output sink for the guest serial console (`ttyS0`).
pub struct SerialOutput {
    /// Optional live writer (e.g., host stdout in `run` mode, or stderr in `--verbose` build mode).
    live_writer: Option<Box<dyn Write + Send>>,
    /// Ring buffer capturing the last N bytes of serial output for diagnostics / tests.
    capture: Arc<Mutex<VecDeque<u8>>>,
    max_capture: usize,
}

impl SerialOutput {
    pub fn new(
        live_writer: Option<Box<dyn Write + Send>>,
        capture: Arc<Mutex<VecDeque<u8>>>,
        max_capture: usize,
    ) -> Self {
        Self {
            live_writer,
            capture,
            max_capture,
        }
    }
}

impl Write for SerialOutput {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if let Some(ref mut writer) = self.live_writer {
            let _ = writer.write_all(buf);
            let _ = writer.flush();
        }
        if let Ok(mut cap) = self.capture.lock() {
            for &b in buf {
                if cap.len() >= self.max_capture {
                    cap.pop_front();
                }
                cap.push_back(b);
            }
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Some(ref mut writer) = self.live_writer {
            let _ = writer.flush();
        }
        Ok(())
    }
}

/// Thread-safe COM1 16550A UART controller.
pub struct SerialConsole {
    inner: Arc<Mutex<Serial<EventFdTrigger, NoEvents, SerialOutput>>>,
    capture: Arc<Mutex<VecDeque<u8>>>,
}

impl SerialConsole {
    /// Create a new COM1 serial console backed by `irq_evt` (bound to IRQ 4).
    pub fn new(irq_evt: EventFd, live_writer: Option<Box<dyn Write + Send>>) -> Self {
        let capture = Arc::new(Mutex::new(VecDeque::with_capacity(64 * 1024)));
        let out = SerialOutput::new(live_writer, Arc::clone(&capture), 64 * 1024);
        let serial = Serial::new(EventFdTrigger(irq_evt), out);
        Self {
            inner: Arc::new(Mutex::new(serial)),
            capture,
        }
    }

    /// Handle a PIO read from `0x3F8 + offset`.
    pub fn pio_read(&self, offset: u8, data: &mut [u8]) {
        if let Ok(mut serial) = self.inner.lock() {
            if let Some(first) = data.first_mut() {
                *first = serial.read(offset);
            }
        }
    }

    /// Handle a PIO write to `0x3F8 + offset`.
    pub fn pio_write(&self, offset: u8, data: &[u8]) {
        if let Ok(mut serial) = self.inner.lock() {
            if let Some(&byte) = data.first() {
                let _ = serial.write(offset, byte);
            }
        }
    }

    /// Enqueue host input bytes into the UART RX FIFO (triggers IRQ 4).
    pub fn enqueue_input(&self, bytes: &[u8]) {
        if let Ok(mut serial) = self.inner.lock() {
            let _ = serial.enqueue_raw_bytes(bytes);
        }
    }

    /// Clone a lightweight handle for an external stdin-forwarding thread.
    pub fn input_handle(&self) -> SerialInputHandle {
        SerialInputHandle {
            inner: Arc::clone(&self.inner),
        }
    }

    /// Return all captured serial output as a UTF-8 lossy string.
    pub fn captured_output(&self) -> String {
        if let Ok(cap) = self.capture.lock() {
            let bytes: Vec<u8> = cap.iter().copied().collect();
            String::from_utf8_lossy(&bytes).into_owned()
        } else {
            String::new()
        }
    }
}

/// Handle allowing a background stdin thread to push bytes into the guest UART.
#[derive(Clone)]
pub struct SerialInputHandle {
    inner: Arc<Mutex<Serial<EventFdTrigger, NoEvents, SerialOutput>>>,
}

impl SerialInputHandle {
    pub fn enqueue(&self, bytes: &[u8]) {
        if let Ok(mut serial) = self.inner.lock() {
            let _ = serial.enqueue_raw_bytes(bytes);
        }
    }
}
