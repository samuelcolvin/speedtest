//! Finds the default gateway and times round trips to it, which isolates the local (Wi-Fi) hop.

use std::io::ErrorKind;
use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::net::TcpStream;

/// Ports tried in order: the router's web UI, then its DNS server.
const PORTS: [u16; 3] = [80, 443, 53];
const FIND_TIMEOUT: Duration = Duration::from_secs(1);
/// Longer than the kernel's 1 s SYN retransmit, so one lost packet is a slow sample, not an error.
const PROBE_TIMEOUT: Duration = Duration::from_secs(3);

/// Returns the first address on `gateway` that answers a TCP connection attempt.
pub async fn locate(gateway: Ipv4Addr) -> Result<SocketAddr> {
    for port in PORTS {
        let addr = SocketAddr::from((gateway, port));
        if connect(addr, FIND_TIMEOUT).await.is_ok() {
            return Ok(addr);
        }
    }
    bail!("no reply from {gateway}")
}

/// Makes one round trip to the router by opening a TCP connection and closing it.
pub async fn probe(addr: SocketAddr) -> Result<()> {
    connect(addr, PROBE_TIMEOUT).await
}

/// A refused connection is a success: the RST packet took the same round trip as a SYN-ACK.
async fn connect(addr: SocketAddr, timeout: Duration) -> Result<()> {
    match tokio::time::timeout(timeout, TcpStream::connect(addr)).await {
        Ok(Err(e)) if e.kind() != ErrorKind::ConnectionRefused => {
            Err(e).with_context(|| format!("connecting to {addr}"))
        }
        Ok(_) => Ok(()),
        Err(_) => bail!("no reply from {addr}"),
    }
}

/// The IPv4 address of the default gateway, or `None` if there isn't one or it can't be read.
#[cfg(target_os = "macos")]
pub fn default_gateway() -> Option<Ipv4Addr> {
    // A VPN's default route has no gateway address, so parsing fails and there is no router.
    route_get_field(&route_get_default()?, "gateway")?
        .parse()
        .ok()
}

/// The name of the network interface that carries the default route, such as `en0`.
#[cfg(all(target_os = "macos", feature = "wifi"))]
pub fn default_interface() -> Option<String> {
    route_get_field(&route_get_default()?, "interface").map(str::to_owned)
}

#[cfg(target_os = "macos")]
fn route_get_default() -> Option<String> {
    let output = std::process::Command::new("/sbin/route")
        .args(["-n", "get", "default"])
        .output()
        .ok()?;
    Some(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(target_os = "linux")]
pub fn default_gateway() -> Option<Ipv4Addr> {
    parse_proc_route(&std::fs::read_to_string("/proc/net/route").ok()?)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn default_gateway() -> Option<Ipv4Addr> {
    None
}

/// Returns the value of a `name: value` line in the output of `route -n get default`.
#[cfg(any(target_os = "macos", test))]
fn route_get_field<'a>(output: &'a str, name: &str) -> Option<&'a str> {
    output.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        (key.trim() == name).then(|| value.trim())
    })
}

/// Parses `/proc/net/route`, where addresses are network-order bytes printed as a native integer.
#[cfg(any(target_os = "linux", test))]
fn parse_proc_route(table: &str) -> Option<Ipv4Addr> {
    table.lines().skip(1).find_map(|line| {
        let mut fields = line.split_whitespace().skip(1);
        let destination = fields.next()?;
        let gateway = u32::from_str_radix(fields.next()?, 16).ok()?;
        (destination == "00000000" && gateway != 0).then(|| Ipv4Addr::from(gateway.to_ne_bytes()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_macos_route() {
        let output = "   route to: default\n    gateway: 192.168.1.254\n  interface: en0\n";
        assert_eq!(route_get_field(output, "gateway"), Some("192.168.1.254"));
        assert_eq!(route_get_field(output, "interface"), Some("en0"));
        assert_eq!(route_get_field("  interface: utun4\n", "gateway"), None);
    }

    #[cfg(target_endian = "little")]
    #[test]
    fn parses_linux_route() {
        let table = "Iface\tDestination\tGateway\tFlags\n\
                     wlan0\t0001A8C0\t00000000\t0001\n\
                     wlan0\t00000000\tFE01A8C0\t0003\n";
        assert_eq!(
            parse_proc_route(table),
            Some(Ipv4Addr::new(192, 168, 1, 254))
        );
        assert_eq!(parse_proc_route("Iface\tDestination\tGateway\n"), None);
    }

    #[tokio::test]
    async fn refused_connection_counts_as_a_reply() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        probe(addr).await.unwrap();
        drop(listener);
        probe(addr).await.unwrap();
    }
}
