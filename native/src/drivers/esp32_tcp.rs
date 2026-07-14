use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

use crate::drivers::esp32_serial::format_command;
use crate::drivers::{ChannelLevels, LightDriver};
use crate::error::{Result, SignalLightError};

const DEFAULT_ADDR: &str = "signal-light.local:3888";
const CONNECT_TIMEOUT: Duration = Duration::from_millis(1_500);
const RECONNECT_BACKOFF: Duration = Duration::from_secs(5);

/// Driver for the WiFi transport of `firmware/esp32c3/main.py` (v3+).
///
/// Speaks the same line protocol as the serial driver over TCP. The lamp
/// announces itself via mDNS, so the default address works without knowing
/// its IP; resolution goes through the system resolver on every reconnect,
/// which also covers DHCP address changes.
///
/// The link is treated as best-effort: commands are idempotent absolute
/// states, so while the lamp is unreachable frames are dropped silently and
/// a background backoff keeps retrying. This keeps the display server (and
/// therefore agent hooks) healthy when the lamp is powered off.
///
/// When `SIGNAL_LIGHT_LAMP_MAC` is set and the configured address stops
/// answering (typical after a DHCP renewal moved the lamp), the driver scans
/// the ARP table for that MAC and follows the lamp to its new IP.
pub struct Esp32TcpDriver {
    addr: String,
    lamp_mac: Option<[u8; 6]>,
    stream: Option<TcpStream>,
    next_attempt_at: Instant,
}

impl Esp32TcpDriver {
    pub fn open(configured_addr: Option<String>, lamp_mac: Option<String>) -> Result<Self> {
        let addr = configured_addr.unwrap_or_else(|| DEFAULT_ADDR.to_string());
        let lamp_mac = match lamp_mac.as_deref().map(parse_mac) {
            Some(None) => {
                return Err(SignalLightError::Configuration(format!(
                    "Invalid SIGNAL_LIGHT_LAMP_MAC value: {}",
                    lamp_mac.unwrap_or_default()
                )))
            }
            Some(mac) => mac,
            None => None,
        };
        let mut driver = Self {
            addr,
            lamp_mac,
            stream: None,
            next_attempt_at: Instant::now(),
        };
        if let Err(error) = driver.connect() {
            eprintln!(
                "signal-light: lamp at {} is unreachable ({error}); will keep retrying.",
                driver.addr
            );
        }
        driver.off()?;
        Ok(driver)
    }

    fn connect(&mut self) -> Result<()> {
        let primary_error = match self.try_connect(&self.addr.clone()) {
            Ok(()) => return Ok(()),
            Err(error) => error,
        };
        if let Some(mac) = self.lamp_mac {
            let port = self.addr.rsplit(':').next().unwrap_or("3888").to_string();
            if let Some(ip) = discover_ip_by_arp(mac) {
                let discovered = format!("{ip}:{port}");
                if discovered != self.addr && self.try_connect(&discovered).is_ok() {
                    eprintln!(
                        "signal-light: lamp moved from {} to {discovered} (found via ARP).",
                        self.addr
                    );
                    self.addr = discovered;
                    return Ok(());
                }
            }
        }
        Err(primary_error)
    }

    fn try_connect(&mut self, addr: &str) -> Result<()> {
        let addrs = addr.to_socket_addrs().map_err(|error| {
            SignalLightError::Hardware(format!("Failed to resolve {addr}: {error}"))
        })?;
        let mut last_error = None;
        for socket_addr in addrs {
            match TcpStream::connect_timeout(&socket_addr, CONNECT_TIMEOUT) {
                Ok(stream) => {
                    stream.set_nodelay(true).ok();
                    stream
                        .set_write_timeout(Some(Duration::from_millis(500)))
                        .ok();
                    stream
                        .set_read_timeout(Some(Duration::from_millis(1_500)))
                        .ok();
                    let mut stream = stream;
                    handshake(&mut stream, addr)?;
                    stream.set_read_timeout(Some(Duration::from_millis(1))).ok();
                    self.stream = Some(stream);
                    return Ok(());
                }
                Err(error) => last_error = Some(error),
            }
        }
        Err(SignalLightError::Hardware(match last_error {
            Some(error) => format!("Failed to connect to {addr}: {error}"),
            None => format!("No addresses resolved for {addr}"),
        }))
    }

    fn ensure_connected(&mut self) -> bool {
        if self.stream.is_some() {
            return true;
        }
        if Instant::now() < self.next_attempt_at {
            return false;
        }
        match self.connect() {
            Ok(()) => true,
            Err(_) => {
                self.next_attempt_at = Instant::now() + RECONNECT_BACKOFF;
                false
            }
        }
    }

    fn drain_input(&mut self) {
        // Read timeout is 1ms post-handshake, so this only sweeps buffered
        // "OK" replies without stalling the animation loop.
        if let Some(stream) = self.stream.as_mut() {
            let mut scratch = [0_u8; 256];
            while matches!(stream.read(&mut scratch), Ok(n) if n > 0) {}
        }
    }
}

impl LightDriver for Esp32TcpDriver {
    fn write_levels(&mut self, levels: ChannelLevels) -> Result<()> {
        if !self.ensure_connected() {
            return Ok(()); // lamp offline: drop the frame, keep the server alive
        }
        let command = format_command(levels);
        let failed = match self.stream.as_mut() {
            Some(stream) => stream.write_all(command.as_bytes()).is_err(),
            None => return Ok(()),
        };
        if failed {
            self.stream = None;
            self.next_attempt_at = Instant::now() + RECONNECT_BACKOFF;
            return Ok(());
        }
        self.drain_input();
        Ok(())
    }

    fn supports_brightness(&self) -> bool {
        true
    }
}

impl Drop for Esp32TcpDriver {
    fn drop(&mut self) {
        if let Some(stream) = self.stream.as_mut() {
            let _ = stream.write_all(b"R0Y0G0\n");
        }
    }
}

/// Look the lamp up in the local ARP table by MAC. macOS/Linux `arp -an`
/// prints lines like `? (10.2.23.145) at 14:63:93:b3:3d:b4 on en0 ...`
/// (octets may drop leading zeros, hence numeric comparison).
fn discover_ip_by_arp(mac: [u8; 6]) -> Option<String> {
    let output = std::process::Command::new("arp").arg("-an").output().ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    for line in text.lines() {
        let ip = line
            .split('(')
            .nth(1)
            .and_then(|rest| rest.split(')').next());
        let entry_mac = line
            .split(" at ")
            .nth(1)
            .and_then(|rest| rest.split_whitespace().next())
            .and_then(parse_mac);
        if let (Some(ip), Some(entry_mac)) = (ip, entry_mac) {
            if entry_mac == mac {
                return Some(ip.to_string());
            }
        }
    }
    None
}

fn parse_mac(raw: &str) -> Option<[u8; 6]> {
    let mut octets = [0_u8; 6];
    let mut count = 0;
    for part in raw.trim().split(':') {
        if count == 6 {
            return None;
        }
        octets[count] = u8::from_str_radix(part, 16).ok()?;
        count += 1;
    }
    (count == 6).then_some(octets)
}

fn handshake(stream: &mut TcpStream, addr: &str) -> Result<()> {
    stream.write_all(b"PING\n").map_err(|error| {
        SignalLightError::Hardware(format!("Handshake write to {addr} failed: {error}"))
    })?;
    let mut buffer = Vec::new();
    let deadline = Instant::now() + Duration::from_millis(1_500);
    let mut scratch = [0_u8; 64];
    while Instant::now() < deadline {
        match stream.read(&mut scratch) {
            Ok(0) => break,
            Ok(n) => {
                buffer.extend_from_slice(&scratch[..n]);
                if buffer.windows(4).any(|w| w == b"PONG") {
                    return Ok(());
                }
            }
            Err(_) => break,
        }
    }
    Err(SignalLightError::Hardware(format!(
        "No PONG from the lamp at {addr}. Check that firmware v3+ is flashed and wifi.json is configured."
    )))
}

#[cfg(test)]
mod tests {
    use super::{parse_mac, DEFAULT_ADDR};

    #[test]
    fn default_addr_uses_mdns_hostname() {
        assert_eq!(DEFAULT_ADDR, "signal-light.local:3888");
    }

    #[test]
    fn parse_mac_handles_full_and_zero_dropped_octets() {
        assert_eq!(
            parse_mac("14:63:93:b3:3d:b4"),
            Some([0x14, 0x63, 0x93, 0xb3, 0x3d, 0xb4])
        );
        // macOS arp drops leading zeros: `de:3b:eb:3d:e:f0`
        assert_eq!(
            parse_mac("de:3b:eb:3d:e:f0"),
            Some([0xde, 0x3b, 0xeb, 0x3d, 0x0e, 0xf0])
        );
        assert_eq!(parse_mac("not-a-mac"), None);
        assert_eq!(parse_mac("14:63:93:b3:3d"), None);
    }
}
