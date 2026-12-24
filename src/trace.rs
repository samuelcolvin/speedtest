//! Traces the route to the test server and shows how much latency each hop adds.
//!
//! Sends ICMP echo requests with increasing TTLs, so each router on the way replies with "time
//! exceeded". macOS allows this on an unprivileged datagram socket, so it needs no root.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::UdpSocket;
use tokio::process::Command;
use tokio::task::JoinSet;
use tokio::time::{Instant, timeout, timeout_at};

use crate::bar::{CELL, LABEL_WIDTH, RESET};
use crate::block::LiveBlock;

const MAX_HOPS: usize = 30;
/// With `REPLY_WAIT`, makes the trace last 15 seconds.
const ROUNDS: usize = 52;
const ROUND_INTERVAL: Duration = Duration::from_millis(250);
/// Pause between probes in a round, so they don't arrive at the first routers in one burst.
const PROBE_GAP: Duration = Duration::from_millis(5);
/// A probe without a reply after this long counts as lost, unless the reply still arrives.
const REPLY_WAIT: Duration = Duration::from_secs(2);
const REDRAW_INTERVAL: Duration = Duration::from_millis(100);
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(3);

const BAR_WIDTH: usize = 20;
const RED: &str = "\x1b[31m";
/// A step adding less than this is not reported as the slowest one.
const NOTABLE_MS: f64 = 10.0;

#[derive(Default)]
struct Hop {
    addr: Option<Ipv4Addr>,
    rtts_ms: Vec<f64>,
}

impl Hop {
    fn median(&self) -> Option<f64> {
        let mut sorted = self.rtts_ms.clone();
        sorted.sort_by(f64::total_cmp);
        sorted.get(sorted.len() / 2).copied()
    }
}

struct Probe {
    sent_at: Instant,
    /// Index of the hop it was sent to, which is its TTL minus one.
    hop: usize,
    answered: bool,
}

/// The probes sent and replies received so far.
struct Progress {
    /// Indexed by ICMP sequence number.
    probes: Vec<Probe>,
    hops: Vec<Hop>,
    /// Number of hops to the server, once it has replied. Later rounds stop there.
    distance: Option<usize>,
}

impl Progress {
    fn new() -> Self {
        Self {
            probes: Vec::with_capacity(MAX_HOPS * ROUNDS),
            hops: (0..MAX_HOPS).map(|_| Hop::default()).collect(),
            distance: None,
        }
    }

    fn record(&mut self, from: Ipv4Addr, reply: &Reply, ident: u16) {
        // The socket can also receive replies to other programs' probes.
        let Some(probe) = self.probes.get_mut(usize::from(reply.seq)) else {
            return;
        };
        if reply.ident != ident || probe.answered {
            return;
        }
        probe.answered = true;
        let index = probe.hop;
        let hop = &mut self.hops[index];
        hop.addr.get_or_insert(from);
        hop.rtts_ms
            .push(probe.sent_at.elapsed().as_secs_f64() * 1000.0);
        if reply.from_target {
            self.distance = Some(self.distance.map_or(index + 1, |d| d.min(index + 1)));
        }
    }

    /// The hops up to the server, or up to the last router that replied.
    fn route(&self) -> &[Hop] {
        let len = self.distance.unwrap_or_else(|| {
            let last = self.hops.iter().rposition(|hop| hop.addr.is_some());
            last.map_or(0, |i| i + 1)
        });
        &self.hops[..len]
    }

    /// The probes to one hop that were answered or have timed out by `now`, as (lost, total).
    fn loss(&self, hop: usize, now: Instant) -> (usize, usize) {
        let settled = self
            .probes
            .iter()
            .filter(|p| p.hop == hop && (p.answered || now - p.sent_at >= REPLY_WAIT));
        settled.fold((0, 0), |(lost, total), p| {
            (lost + usize::from(!p.answered), total + 1)
        })
    }

    fn snapshot(&self, name: impl Fn(Ipv4Addr) -> String, gateway: Option<Ipv4Addr>) -> Route {
        let now = Instant::now();
        let hops = self.route();
        Route {
            rows: hops
                .iter()
                .enumerate()
                .map(|(i, hop)| Row {
                    median: hop.median(),
                    name: hop.addr.map_or_default(&name),
                    waiting: self.loss(i, now).1 == 0,
                })
                .collect(),
            router: hops
                .iter()
                .position(|hop| gateway.is_some() && hop.addr == gateway),
            loss: self
                .distance
                .map(|d| self.loss(d - 1, now))
                .filter(|(_, total)| *total > 0),
        }
    }
}

/// One hop as displayed.
struct Row {
    median: Option<f64>,
    name: String,
    /// It is too early to say that the hop doesn't reply.
    waiting: bool,
}

/// The state of the trace at one moment.
struct Route {
    rows: Vec<Row>,
    /// Index of the default gateway in `rows`.
    router: Option<usize>,
    /// Lost and total probes to the server; `None` if it hasn't replied.
    loss: Option<(usize, usize)>,
}

/// Returns the IPv4 address of the server.
pub async fn resolve(host: &str) -> Result<Ipv4Addr> {
    tokio::net::lookup_host((host, 0))
        .await
        .with_context(|| format!("resolving {host}"))?
        .find_map(|addr| match addr.ip() {
            IpAddr::V4(ip) => Some(ip),
            IpAddr::V6(_) => None,
        })
        .context("the server has no IPv4 address to trace")
}

/// Traces the route to `target`, redrawing the results until 15 seconds have passed or the user
/// presses Ctrl+C, and leaves the final results on screen. `server` describes the target.
pub async fn run(target: Ipv4Addr, server: &str) -> Result<()> {
    let gateway = crate::router::default_gateway();
    let progress = Arc::new(Mutex::new(Progress::new()));
    let mut names: HashMap<Ipv4Addr, String> = HashMap::new();
    let mut lookups = JoinSet::new();
    let mut block = LiveBlock::new();

    let end = Instant::now() + ROUND_INTERVAL * u32::try_from(ROUNDS)? + REPLY_WAIT;
    let mut probing = tokio::spawn(probe(target, progress.clone()));
    let mut ctrl_c = std::pin::pin!(tokio::signal::ctrl_c());
    let mut tick = tokio::time::interval(REDRAW_INTERVAL);
    let snapshot = |names: &HashMap<Ipv4Addr, String>| {
        // Until its lookup finishes, a router is shown by address.
        let name = |ip| names.get(&ip).cloned().unwrap_or_else(|| ip.to_string());
        let progress = progress.lock().expect("trace progress lock");
        progress.snapshot(name, gateway)
    };
    loop {
        tokio::select! {
            _ = tick.tick() => {
                let found: Vec<Ipv4Addr> = {
                    let progress = progress.lock().expect("trace progress lock");
                    progress.route().iter().filter_map(|hop| hop.addr).collect()
                };
                for ip in found {
                    if names.contains_key(&ip) {
                        continue;
                    }
                    let name = if ip == target {
                        format!("test server, {server} ({ip})")
                    } else if Some(ip) == gateway {
                        format!("your router ({ip})")
                    } else if ip.is_private() {
                        format!("private address ({ip})")
                    } else {
                        lookups.spawn(async move { (ip, lookup_name(ip).await) });
                        ip.to_string()
                    };
                    names.insert(ip, name);
                }
                let mut lines = snapshot(&names).lines(block.is_tty());
                let left = end.saturating_duration_since(Instant::now()).as_secs() + 1;
                lines.push(String::new());
                lines.push(format!("Tracing for {left} more seconds, press Ctrl+C to stop"));
                block.update(&lines);
            }
            Some(Ok((ip, name))) = lookups.join_next() => {
                names.insert(ip, name);
            }
            result = &mut probing => {
                result??;
                break;
            }
            _ = &mut ctrl_c => {
                probing.abort();
                break;
            }
        }
    }
    let route = snapshot(&names);
    block.finish(&route.lines(block.is_tty()));
    if route.rows.is_empty() {
        bail!("no replies from any hop");
    }
    Ok(())
}

/// Sends `ROUNDS` probes to each hop and records the replies in `progress`.
async fn probe(target: Ipv4Addr, progress: Arc<Mutex<Progress>>) -> Result<()> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::ICMPV4))
        .context("opening ICMP socket")?;
    socket.set_nonblocking(true).context("ICMP socket")?;
    let socket = UdpSocket::from_std(socket.into()).context("ICMP socket")?;
    let ident = u16::try_from(std::process::id() % (1 << 16))?;
    let mut seq = 0u16;

    for _ in 0..ROUNDS {
        let round_end = Instant::now() + ROUND_INTERVAL;
        for hop in 0..MAX_HOPS {
            {
                let mut progress = progress.lock().expect("trace progress lock");
                if progress.distance.is_some_and(|d| hop >= d) {
                    break;
                }
                progress.probes.push(Probe {
                    sent_at: Instant::now(),
                    hop,
                    answered: false,
                });
            }
            socket.set_ttl(u32::try_from(hop + 1)?)?;
            // A failed send is counted as a lost probe.
            let _ = socket
                .send_to(&echo_request(ident, seq), SocketAddr::from((target, 0)))
                .await;
            seq += 1;
            receive(&socket, ident, Instant::now() + PROBE_GAP, &progress).await;
        }
        receive(&socket, ident, round_end, &progress).await;
    }
    receive(&socket, ident, Instant::now() + REPLY_WAIT, &progress).await;
    Ok(())
}

/// Records the ICMP replies that arrive before `until`.
async fn receive(socket: &UdpSocket, ident: u16, until: Instant, progress: &Mutex<Progress>) {
    let mut buf = [0u8; 1500];
    while let Ok(received) = timeout_at(until, socket.recv_from(&mut buf)).await {
        // An error here reports an earlier send that failed, so keep listening.
        let Ok((len, from)) = received else { continue };
        if let (IpAddr::V4(from), Some(reply)) = (from.ip(), parse_reply(&buf[..len])) {
            let mut progress = progress.lock().expect("trace progress lock");
            progress.record(from, &reply, ident);
        }
    }
}

fn echo_request(ident: u16, seq: u16) -> [u8; 32] {
    let mut packet = [0u8; 32];
    packet[0] = 8;
    packet[4..6].copy_from_slice(&ident.to_be_bytes());
    packet[6..8].copy_from_slice(&seq.to_be_bytes());
    let checksum = checksum(&packet);
    packet[2..4].copy_from_slice(&checksum.to_be_bytes());
    packet
}

/// The Internet checksum (RFC 1071) of a packet with an even number of bytes.
fn checksum(packet: &[u8]) -> u16 {
    let sum = packet.as_chunks().0.iter().fold(0u16, |sum, pair| {
        let (sum, carry) = sum.overflowing_add(u16::from_be_bytes(*pair));
        sum + u16::from(carry)
    });
    !sum
}

#[derive(Debug, PartialEq)]
struct Reply {
    ident: u16,
    seq: u16,
    /// An echo reply, as opposed to "time exceeded" from a router on the way.
    from_target: bool,
}

/// Parses an IPv4 packet holding an echo reply, or a "time exceeded" that quotes our request.
fn parse_reply(packet: &[u8]) -> Option<Reply> {
    let icmp = ip_payload(packet)?;
    let (echo, from_target) = match icmp.first()? {
        0 => (icmp, true),
        11 => {
            let quoted = icmp.get(8..)?;
            let request = ip_payload(quoted)?;
            // Protocol 1 is ICMP and type 8 is an echo request.
            if quoted[9] != 1 || *request.first()? != 8 {
                return None;
            }
            (request, false)
        }
        _ => return None,
    };
    let field = |at: usize| Some(u16::from_be_bytes([*echo.get(at)?, *echo.get(at + 1)?]));
    Some(Reply {
        ident: field(4)?,
        seq: field(6)?,
        from_target,
    })
}

fn ip_payload(packet: &[u8]) -> Option<&[u8]> {
    let header_len = usize::from(packet.first()? & 0x0f) * 4;
    if header_len < 20 {
        return None;
    }
    packet.get(header_len..)
}

/// The owner of a public address and its hostname, falling back to the address alone.
async fn lookup_name(ip: Ipv4Addr) -> String {
    let address = ip.to_string();
    let reverse = ["-x", &address];
    let (owner, hostname) = tokio::join!(
        timeout(LOOKUP_TIMEOUT, lookup_owner(ip)),
        timeout(LOOKUP_TIMEOUT, dig(&reverse)),
    );
    let [a, b, c, d] = ip.octets();
    let detail = hostname
        .ok()
        .flatten()
        .map(|name| name.trim_end_matches('.').to_owned())
        // A hostname made from the address says nothing the address doesn't.
        .filter(|name| !name.contains(&format!("{a}-{b}-{c}-{d}")))
        .unwrap_or(address);
    match owner.ok().flatten() {
        Some(owner) => format!("{owner} ({detail})"),
        None => detail,
    }
}

/// Asks Team Cymru's IP-to-ASN service, over DNS, which network announces the address.
/// Only the first three octets are sent, which is the smallest block announced on the internet.
async fn lookup_owner(ip: Ipv4Addr) -> Option<String> {
    let [a, b, c, _] = ip.octets();
    let origin = dig(&["TXT", &format!("0.{c}.{b}.{a}.origin.asn.cymru.com")]).await?;
    let asn: String = origin.chars().take_while(char::is_ascii_digit).collect();
    if asn.is_empty() {
        return None;
    }
    let network = dig(&["TXT", &format!("AS{asn}.asn.cymru.com")]).await?;
    Some(owner_name(&network))
}

/// Runs `dig` and returns the first record, without quotes.
async fn dig(query: &[&str]) -> Option<String> {
    let output = Command::new("/usr/bin/dig")
        .args(["+short", "+time=1", "+tries=2"])
        .args(query)
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    // DNS data is untrusted, so drop control characters that could be terminal escapes.
    // `dig` reports errors on lines starting with a semicolon.
    let first = text.lines().find(|line| !line.starts_with(';'))?;
    let clean: String = first
        .chars()
        .filter(|c| !c.is_control() && *c != '"')
        .collect();
    (!clean.is_empty()).then_some(clean)
}

/// Extracts the company from an AS record, such as `Cloudflare` from
/// `13335 | US | arin | 2010-07-14 | CLOUDFLARENET - Cloudflare, Inc., US`.
fn owner_name(record: &str) -> String {
    let description = record.rsplit(" | ").next().unwrap_or(record);
    let name = description
        .split_once(" - ")
        .map_or(description, |(_, name)| name);
    let mut name = name.rsplit_once(", ").map_or(name, |(name, _country)| name);
    for suffix in [", Inc.", ", LLC", " Limited", " Ltd", " Inc."] {
        name = name.strip_suffix(suffix).unwrap_or(name);
    }
    name.to_owned()
}

/// Latency up to and including one hop, split into what earlier hops account for and the rest.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Step {
    before: f64,
    total: f64,
}

impl Step {
    fn added(self) -> f64 {
        self.total - self.before
    }
}

/// Works out what each hop adds, given the median of each hop that replied.
///
/// Routers often delay their own replies without delaying the traffic they forward, so a hop's
/// total is the lowest median from that hop onwards: only latency that persists is counted.
fn steps(medians: &[Option<f64>]) -> Vec<Option<Step>> {
    let mut lowest = f64::INFINITY;
    let mut totals: Vec<Option<f64>> = medians
        .iter()
        .rev()
        .map(|median| {
            median.map(|m| {
                lowest = lowest.min(m);
                lowest
            })
        })
        .collect();
    totals.reverse();
    let mut before = 0.0;
    totals
        .into_iter()
        .map(|total| {
            total.map(|total| {
                let step = Step { before, total };
                before = total;
                step
            })
        })
        .collect()
}

impl Route {
    /// All the output lines: a blank line, the table, a blank line and the summary.
    fn lines(&self, tty: bool) -> Vec<String> {
        let mut lines = vec![String::new()];
        lines.extend(self.render_table(tty));
        lines.push(String::new());
        for (label, text) in self.summary() {
            lines.push(format!("{label:<LABEL_WIDTH$} {text}"));
        }
        lines
    }

    /// A header row and one row per hop.
    fn render_table(&self, tty: bool) -> Vec<String> {
        let steps = self.steps();
        let slowest = slowest(&steps);
        let scale = steps.iter().flatten().last().map_or(0.0, |s| s.total);

        let mut rows = vec![format!(
            "Hop  {:<width$}  Round trip  Router",
            "Delay added by this hop",
            width = BAR_WIDTH + 9
        )];
        for (i, (hop, step)) in self.rows.iter().zip(&steps).enumerate() {
            let mut row = format!("{:>3}  ", i + 1);
            if let (Some(median), Some(step)) = (hop.median, step) {
                let is_slowest = slowest == Some(i);
                let bar = added_bar(step.added(), scale);
                let added = format!("+{:.0} ms", step.added());
                let (color, reset) = if tty && is_slowest {
                    (RED, RESET)
                } else {
                    ("", "")
                };
                let _ = write!(
                    row,
                    "{color}{bar} {added:>8}{reset}  {median:>7.1} ms  {}",
                    hop.name
                );
                if is_slowest {
                    let _ = write!(row, "  {color}◀ slowest{reset}");
                }
            } else {
                row.push_str(if hop.waiting { "waiting" } else { "no reply" });
            }
            rows.push(row);
        }
        rows
    }

    /// Labelled lines giving the slowest step and the packet loss.
    fn summary(&self) -> [(&'static str, String); 2] {
        let loss = self.loss.map_or_else(
            || "unknown, no reply from the server".to_owned(),
            |(lost, total)| {
                let percent = 100.0 * lost as f64 / total as f64;
                format!("{percent:.0}% of {total} probes to the server")
            },
        );
        [
            ("Slowest step", self.describe_slowest()),
            ("Packet loss", loss),
        ]
    }

    fn steps(&self) -> Vec<Option<Step>> {
        let medians: Vec<_> = self.rows.iter().map(|row| row.median).collect();
        steps(&medians)
    }

    fn describe_slowest(&self) -> String {
        let steps = self.steps();
        let Some((index, step)) = slowest(&steps).and_then(|i| Some((i, steps[i]?))) else {
            return format!("none, no hop adds {NOTABLE_MS:.0} ms or more");
        };
        // The nearest earlier hop that replied; this computer if there is none.
        let from = steps[..index].iter().rposition(Option::is_some);
        let hint = if self.router.is_some() && from == self.router {
            ", usually your broadband line"
        } else if self.router == Some(index) {
            ", your local network"
        } else {
            ""
        };
        format!(
            "+{:.0} ms between {} and {}{hint}",
            step.added(),
            from.map_or("this computer", |i| &self.rows[i].name),
            self.rows[index].name
        )
    }
}

/// The index of the hop that adds the most, if that is at least `NOTABLE_MS`.
fn slowest(steps: &[Option<Step>]) -> Option<usize> {
    steps
        .iter()
        .enumerate()
        .filter_map(|(i, step)| Some((i, (*step)?.added())))
        .filter(|(_, added)| *added >= NOTABLE_MS)
        .max_by(|(_, a), (_, b)| a.total_cmp(b))
        .map(|(i, _)| i)
}

/// A bar for the share of the whole route's latency that one hop adds, padded to `BAR_WIDTH`.
/// Any hop that adds at least 1 ms gets a cell, so that it is visible next to a much slower one.
fn added_bar(added: f64, scale: f64) -> String {
    // Clamped to 0..=BAR_WIDTH, so the conversion is exact.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let cells = (added / scale * BAR_WIDTH as f64)
        .round()
        .clamp(0.0, BAR_WIDTH as f64) as usize;
    let cells = cells.max(usize::from(added >= 1.0));
    format!("{}{}", CELL.repeat(cells), " ".repeat(BAR_WIDTH - cells))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route(medians: &[Option<f64>]) -> Route {
        Route {
            rows: medians
                .iter()
                .enumerate()
                .map(|(i, &median)| Row {
                    median,
                    name: format!("hop{}", i + 1),
                    waiting: false,
                })
                .collect(),
            router: Some(0),
            loss: Some((0, 10)),
        }
    }

    #[test]
    fn unanswered_probes_are_lost_only_after_the_wait() {
        let mut progress = Progress::new();
        let sent_at = Instant::now();
        for _ in 0..3 {
            progress.probes.push(Probe {
                sent_at,
                hop: 0,
                answered: false,
            });
        }
        let reply = |ident| Reply {
            ident,
            seq: 1,
            from_target: true,
        };
        progress.record(Ipv4Addr::LOCALHOST, &reply(8), 7);
        assert_eq!(progress.loss(0, sent_at), (0, 0));
        progress.record(Ipv4Addr::LOCALHOST, &reply(7), 7);
        progress.record(Ipv4Addr::LOCALHOST, &reply(7), 7);
        assert_eq!(progress.distance, Some(1));
        assert_eq!(progress.loss(0, sent_at), (0, 1));
        assert_eq!(progress.loss(0, sent_at + REPLY_WAIT), (2, 3));
    }

    #[test]
    fn only_latency_that_persists_is_counted() {
        // Hop 2 replies slowly but forwards quickly, and hop 3 doesn't reply.
        let steps = steps(&[Some(4.0), Some(90.0), None, Some(20.0), Some(24.0)]);
        let step = |before, total| Some(Step { before, total });
        assert_eq!(
            steps,
            [
                step(0.0, 4.0),
                step(4.0, 20.0),
                None,
                step(20.0, 20.0),
                step(20.0, 24.0)
            ]
        );
    }

    #[test]
    fn slow_step_is_drawn_and_named() {
        let route = route(&[Some(4.0), Some(400.0), None, Some(400.0)]);
        let blank = " ".repeat(19);
        assert_eq!(
            route.render_table(false),
            [
                "Hop  Delay added by this hop        Round trip  Router".to_owned(),
                format!("  1  ▰{blank}    +4 ms      4.0 ms  hop1"),
                format!(
                    "  2  {}  +396 ms    400.0 ms  hop2  ◀ slowest",
                    "▰".repeat(20)
                ),
                "  3  no reply".to_owned(),
                format!("  4   {blank}    +0 ms    400.0 ms  hop4"),
            ]
        );
        assert_eq!(
            route.summary()[0].1,
            "+396 ms between hop1 and hop2, usually your broadband line"
        );
    }

    #[test]
    fn fast_route_has_no_slowest_step() {
        let route = route(&[Some(3.0), Some(9.0)]);
        assert_eq!(route.summary()[0].1, "none, no hop adds 10 ms or more");
        assert!(!route.render_table(false).concat().contains("slowest"));
    }

    #[test]
    fn parses_echo_reply_and_time_exceeded() {
        let mut header = [0u8; 20];
        header[0] = 0x45;
        header[9] = 1;
        let request = echo_request(7, 300);
        assert_eq!(checksum(&request), 0);

        let mut echo = [&header[..], &request].concat();
        echo[20] = 0;
        let reply = |from_target| Reply {
            ident: 7,
            seq: 300,
            from_target,
        };
        assert_eq!(parse_reply(&echo), Some(reply(true)));

        let exceeded = [&header[..], &[11, 0, 0, 0, 0, 0, 0, 0], &header, &request].concat();
        assert_eq!(parse_reply(&exceeded), Some(reply(false)));
        for len in 0..exceeded.len() - 24 {
            assert_eq!(parse_reply(&exceeded[..len]), None);
        }
    }

    #[test]
    fn owner_is_shortened() {
        let name = |s| owner_name(&format!("1 | GB | ripencc | 1993-12-22 | {s}"));
        assert_eq!(
            name("BT-UK-AS - British Telecommunications Limited, GB"),
            "British Telecommunications"
        );
        assert_eq!(name("CLOUDFLARENET - Cloudflare, Inc., US"), "Cloudflare");
        assert_eq!(name("GOOGLE, US"), "GOOGLE");
    }
}
