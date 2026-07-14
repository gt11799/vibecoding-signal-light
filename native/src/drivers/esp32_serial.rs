use crate::drivers::{ChannelLevels, LightDriver};
use crate::error::{Result, SignalLightError};

/// Driver for the ESP32-C3 traffic-lamp firmware in `firmware/esp32c3/main.py`.
///
/// Speaks a line protocol over the board's native USB Serial/JTAG port:
/// `R<0-100>Y<0-100>G<0-100>\n` sets absolute brightness percent per channel,
/// `PING\n` answers `PONG <version>`. Pin mapping and polarity live in the
/// firmware, so `SIGNAL_LIGHT_*_PIN` and `SIGNAL_LIGHT_ACTIVE_LOW` do not apply.
pub struct Esp32SerialDriver {
    #[cfg(unix)]
    port: unix_serial::SerialPort,
}

pub fn format_command(levels: ChannelLevels) -> String {
    format!(
        "R{}Y{}G{}\n",
        percent(levels.red),
        percent(levels.yellow),
        percent(levels.green)
    )
}

fn percent(level: f32) -> u8 {
    (level.clamp(0.0, 1.0) * 100.0).round() as u8
}

impl Esp32SerialDriver {
    pub fn open(configured_port: Option<String>) -> Result<Self> {
        #[cfg(unix)]
        {
            let path = match configured_port {
                Some(path) => path,
                None => discover_port()?,
            };
            let mut port = unix_serial::SerialPort::open(&path)?;
            handshake(&mut port, &path)?;
            let mut driver = Self { port };
            driver.off()?;
            Ok(driver)
        }
        #[cfg(not(unix))]
        {
            let _ = configured_port;
            Err(SignalLightError::Hardware(
                "The ESP32 serial driver is only supported on Unix platforms.".to_string(),
            ))
        }
    }
}

impl LightDriver for Esp32SerialDriver {
    fn write_levels(&mut self, levels: ChannelLevels) -> Result<()> {
        #[cfg(unix)]
        {
            self.port.write_all(format_command(levels).as_bytes())?;
            self.port.drain_input();
            Ok(())
        }
        #[cfg(not(unix))]
        {
            let _ = levels;
            Err(SignalLightError::Hardware(
                "The ESP32 serial driver is only supported on Unix platforms.".to_string(),
            ))
        }
    }

    fn supports_brightness(&self) -> bool {
        true
    }
}

#[cfg(unix)]
impl Drop for Esp32SerialDriver {
    fn drop(&mut self) {
        let _ = self.port.write_all(b"R0Y0G0\n");
    }
}

#[cfg(unix)]
fn handshake(port: &mut unix_serial::SerialPort, path: &str) -> Result<()> {
    use std::time::{Duration, Instant};

    // Opening the port can reset the board (~2s boot incl. the firmware's
    // self-test), so retry the ping across a generous window.
    const ATTEMPTS: u32 = 4;
    for attempt in 1..=ATTEMPTS {
        port.drain_input();
        port.write_all(b"PING\n")?;
        let deadline = Instant::now() + Duration::from_millis(1_500);
        while let Some(line) = port.read_line(deadline) {
            if line.starts_with("PONG") {
                return Ok(());
            }
        }
        if attempt < ATTEMPTS {
            std::thread::sleep(Duration::from_millis(250));
        }
    }
    Err(SignalLightError::Hardware(format!(
        "No PONG response from the ESP32 lamp firmware on {path}. \
         Check that firmware/esp32c3/main.py is flashed and nothing else holds the port."
    )))
}

#[cfg(unix)]
fn discover_port() -> Result<String> {
    let prefix = if cfg!(target_os = "macos") {
        "cu.usbmodem"
    } else {
        "ttyACM"
    };
    let mut matches = Vec::new();
    for entry in std::fs::read_dir("/dev")? {
        let entry = entry?;
        if let Some(name) = entry.file_name().to_str() {
            if name.starts_with(prefix) {
                matches.push(format!("/dev/{name}"));
            }
        }
    }
    matches.sort();
    match matches.as_slice() {
        [only] => Ok(only.clone()),
        [] => Err(SignalLightError::Configuration(format!(
            "No /dev/{prefix}* serial device found. Plug in the lamp or set SIGNAL_LIGHT_SERIAL_PORT."
        ))),
        many => Err(SignalLightError::Configuration(format!(
            "Multiple candidate serial devices found ({}). Set SIGNAL_LIGHT_SERIAL_PORT to pick one.",
            many.join(", ")
        ))),
    }
}

#[cfg(unix)]
mod unix_serial {
    use std::ffi::CString;
    use std::fs::File;
    use std::io::{Read, Write};
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::time::Instant;

    use crate::error::{Result, SignalLightError};

    pub struct SerialPort {
        file: File,
        pending: Vec<u8>,
    }

    impl SerialPort {
        pub fn open(path: &str) -> Result<Self> {
            let c_path = CString::new(path).map_err(|_| {
                SignalLightError::Configuration(format!("Invalid serial port path: {path}"))
            })?;
            // O_NONBLOCK so open() does not wait for a carrier; cleared again
            // below because reads are paced with poll() instead.
            let fd = unsafe {
                libc::open(
                    c_path.as_ptr(),
                    libc::O_RDWR | libc::O_NOCTTY | libc::O_NONBLOCK,
                )
            };
            if fd < 0 {
                return Err(SignalLightError::Hardware(format!(
                    "Failed to open serial port {path}: {}",
                    std::io::Error::last_os_error()
                )));
            }
            let file = unsafe { File::from_raw_fd(fd) };

            let mut termios = std::mem::MaybeUninit::<libc::termios>::uninit();
            if unsafe { libc::tcgetattr(fd, termios.as_mut_ptr()) } != 0 {
                return Err(SignalLightError::Hardware(format!(
                    "Failed to read serial settings for {path}: {}",
                    std::io::Error::last_os_error()
                )));
            }
            let mut termios = unsafe { termios.assume_init() };
            unsafe { libc::cfmakeraw(&mut termios) };
            termios.c_cflag |= libc::CLOCAL | libc::CREAD;
            termios.c_cc[libc::VMIN] = 0;
            termios.c_cc[libc::VTIME] = 0;
            if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &termios) } != 0 {
                return Err(SignalLightError::Hardware(format!(
                    "Failed to apply serial settings for {path}: {}",
                    std::io::Error::last_os_error()
                )));
            }
            if unsafe { libc::fcntl(fd, libc::F_SETFL, 0) } != 0 {
                return Err(SignalLightError::Hardware(format!(
                    "Failed to restore blocking mode for {path}: {}",
                    std::io::Error::last_os_error()
                )));
            }
            Ok(Self {
                file,
                pending: Vec::new(),
            })
        }

        pub fn write_all(&mut self, bytes: &[u8]) -> Result<()> {
            self.file.write_all(bytes).map_err(|error| {
                SignalLightError::Hardware(format!("Serial write failed: {error}"))
            })?;
            Ok(())
        }

        /// Discard whatever input is already buffered without waiting.
        pub fn drain_input(&mut self) {
            self.pending.clear();
            let mut scratch = [0_u8; 256];
            while self.poll_readable(0) {
                match self.file.read(&mut scratch) {
                    Ok(n) if n > 0 => {}
                    _ => break,
                }
            }
        }

        /// Read one `\n`-terminated line, waiting until `deadline` at most.
        pub fn read_line(&mut self, deadline: Instant) -> Option<String> {
            loop {
                if let Some(position) = self.pending.iter().position(|byte| *byte == b'\n') {
                    let line: Vec<u8> = self.pending.drain(..=position).collect();
                    return Some(String::from_utf8_lossy(&line).trim().to_string());
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() || !self.poll_readable(remaining.as_millis() as i32) {
                    return None;
                }
                let mut scratch = [0_u8; 256];
                match self.file.read(&mut scratch) {
                    Ok(n) if n > 0 => self.pending.extend_from_slice(&scratch[..n]),
                    _ => return None,
                }
            }
        }

        fn poll_readable(&self, timeout_millis: i32) -> bool {
            let mut poll_fd = libc::pollfd {
                fd: self.file.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let ready = unsafe { libc::poll(&mut poll_fd, 1, timeout_millis) };
            ready > 0 && (poll_fd.revents & libc::POLLIN) != 0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::format_command;
    use crate::drivers::ChannelLevels;

    #[test]
    fn formats_full_and_off_levels_as_percentages() {
        let all_on = ChannelLevels {
            green: 1.0,
            yellow: 1.0,
            red: 1.0,
        };
        assert_eq!(format_command(all_on), "R100Y100G100\n");
        assert_eq!(format_command(ChannelLevels::off()), "R0Y0G0\n");
    }

    #[test]
    fn clamps_out_of_range_levels_and_rounds_fractions() {
        let levels = ChannelLevels {
            green: 1.5,
            yellow: -0.25,
            red: 0.304,
        };
        assert_eq!(format_command(levels), "R30Y0G100\n");
    }
}
