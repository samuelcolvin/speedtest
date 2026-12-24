mod bar;
#[cfg(all(target_os = "macos", feature = "trace"))]
mod block;
mod cloudflare;
mod mlab;
mod router;
#[cfg(all(target_os = "macos", feature = "trace"))]
mod trace;
#[cfg(all(target_os = "macos", feature = "wifi"))]
mod wifi;

use std::future::Future;
use std::io::{IsTerminal, Write};
use std::net::Ipv4Addr;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use clap::Parser;
use futures_util::FutureExt;
use futures_util::future::BoxFuture;
use reqwest::Client;
#[cfg(all(target_os = "macos", feature = "trace"))]
use tokio::task::JoinHandle;
use tokio::task::JoinSet;
use tokio::time::MissedTickBehavior;

use bar::{Finished, HiddenCursor, LABEL_WIDTH, LiveLine, SpeedBar, Spinner};

/// Show the Wi-Fi connection and router ping, then measure internet download, upload and ping.
#[derive(Parser, Debug)]
#[command(version, about, args_conflicts_with_subcommands = true)]
struct Args {
    /// Test against the nearest M-Lab NDT7 server, the platform behind Google's speed test (default).
    #[arg(long, global = true, conflicts_with = "cloudflare")]
    mlab: bool,
    /// Test against Cloudflare's speed test endpoints instead of M-Lab.
    #[arg(long, global = true)]
    cloudflare: bool,
    /// Seconds to run each of the download and upload phases (M-Lab servers stop at 10).
    #[arg(long, default_value_t = 10)]
    duration: u64,
    /// Number of parallel connections per phase (Cloudflare only; NDT7 is a single stream).
    #[arg(long, default_value_t = 4)]
    connections: usize,
    /// Minimum latency samples per ping phase; each phase also runs for at least 2 seconds.
    #[arg(long, default_value_t = 10)]
    pings: usize,
    #[cfg(all(target_os = "macos", feature = "trace"))]
    #[command(subcommand)]
    command: Option<Command>,
}

#[cfg(all(target_os = "macos", feature = "trace"))]
#[derive(clap::Subcommand, Debug)]
enum Command {
    /// Show each hop on the route to the test server and the delay it adds, instead of testing speed.
    Trace,
}

/// Cloudflare's own speed test runs in the browser, so present the same kind of client it
/// expects; a bespoke user agent is more likely to be rate-limited or blocked.
const BROWSER_USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 \
                                  (KHTML, like Gecko) Chrome/143.0.0.0 Safari/537.36";

/// M-Lab asks clients to identify themselves, so there we say who we are.
const HONEST_USER_AGENT: &str = concat!(env!("CARGO_PKG_NAME"), "/", env!("CARGO_PKG_VERSION"));

enum Backend {
    Mlab(mlab::Server),
    Cloudflare(cloudflare::Server),
}

impl Backend {
    async fn locate(client: &Client, use_cloudflare: bool) -> Result<Self> {
        Ok(if use_cloudflare {
            Self::Cloudflare(cloudflare::locate(client).await?)
        } else {
            Self::Mlab(mlab::locate(client).await?)
        })
    }

    fn describe(&self) -> String {
        match self {
            Self::Mlab(s) => format!("{}, {}", s.city, s.country),
            Self::Cloudflare(s) => format!("Cloudflare {}", s.colo),
        }
    }

    fn ping_url(&self) -> String {
        match self {
            Self::Mlab(s) => s.ping_url.clone(),
            Self::Cloudflare(_) => cloudflare::PING_URL.to_owned(),
        }
    }

    fn max_duration(&self, requested: Duration) -> Duration {
        match self {
            Self::Mlab(_) => requested.min(Duration::from_secs(10)),
            Self::Cloudflare(_) => requested,
        }
    }

    fn download(
        &self,
        client: &Client,
        connections: usize,
        deadline: Instant,
        counter: &Arc<AtomicU64>,
    ) -> JoinSet<Result<()>> {
        match self {
            Self::Mlab(s) => mlab::download(s.download_url.clone(), deadline, counter),
            Self::Cloudflare(_) => cloudflare::download(client, connections, deadline, counter),
        }
    }

    fn upload(
        &self,
        client: &Client,
        connections: usize,
        deadline: Instant,
        counter: &Arc<AtomicU64>,
    ) -> JoinSet<Result<()>> {
        match self {
            Self::Mlab(s) => mlab::upload(s.upload_url.clone(), deadline, counter),
            Self::Cloudflare(_) => cloudflare::upload(client, connections, deadline, counter),
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    // Restored when this guard drops, which covers normal exit and errors; Ctrl-C bypasses
    // drop, so a signal handler restores it explicitly before exiting.
    let _cursor = HiddenCursor::new();
    #[cfg_attr(
        not(all(target_os = "macos", feature = "trace")),
        allow(unused_variables)
    )]
    let exit_on_ctrl_c = tokio::spawn(async {
        if tokio::signal::ctrl_c().await.is_ok() {
            if std::io::stdout().is_terminal() {
                // The cursor is at the start of a live line: step past it and the blank line below.
                print!("\n\n{}", bar::SHOW_CURSOR);
                let _ = std::io::stdout().flush();
            }
            std::process::exit(130);
        }
    });

    #[cfg(all(target_os = "macos", feature = "trace"))]
    if let Some(Command::Trace) = args.command {
        return run_trace(args.cloudflare, &exit_on_ctrl_c).await;
    }

    #[cfg(all(target_os = "macos", feature = "wifi"))]
    if let Some(wifi) = wifi::Wifi::current(router::default_interface().as_deref()) {
        for (label, text) in wifi.lines() {
            print_line(label, &text);
        }
    }
    // Skipped where the gateway can't be found, such as on a VPN or an unsupported system. The
    // internet tests don't depend on the router answering, so carry on if it doesn't.
    if let Some(gateway) = router::default_gateway()
        && let Err(e) = run_ping(ROUTER_PING, args.pings, router_probe(gateway)).await
    {
        print_line(ROUTER_PING, &e.to_string());
    }

    let (client, backend) = connect(args.cloudflare).await?;

    let duration = backend.max_duration(Duration::from_secs(args.duration));
    // Download streams are torn down at the deadline; every byte counted has arrived.
    let download = run_phase("Download", None, duration, false, |deadline, counter| {
        backend.download(&client, args.connections, deadline, counter)
    })
    .await?;
    // Upload stops sending at the deadline, then waits for the server to finish the exchange
    // so the average reflects what was accepted rather than what was queued locally.
    run_phase(
        "Upload",
        Some(download),
        duration,
        true,
        |deadline, counter| backend.upload(&client, args.connections, deadline, counter),
    )
    .await?;

    run_ping("Ping", args.pings, http_probe(client, backend.ping_url())).await?;
    Ok(())
}

/// Prints a finished line that needs no live updates.
fn print_line(label: &str, text: &str) {
    println!("{label:<LABEL_WIDTH$} {text}");
}

const ROUTER_PING: &str = "Router Ping";
const LOCATING: &str = "locating nearest server";

/// Builds the HTTP client and finds the server behind a spinner, then prints where the server is.
async fn connect(use_cloudflare: bool) -> Result<(Client, Backend)> {
    // Drawn before building the HTTP client, which can take a moment.
    let mut spinner = Spinner::new("Server");
    spinner.tick(LOCATING);
    let user_agent = if use_cloudflare {
        BROWSER_USER_AGENT
    } else {
        HONEST_USER_AGENT
    };
    let client = Client::builder()
        .user_agent(user_agent)
        .timeout(Duration::from_secs(60))
        .build()
        .context("building HTTP client")?;

    let locate = {
        let client = client.clone();
        async move { Backend::locate(&client, use_cloudflare).await }
    };
    let backend = with_spinner(spinner, LOCATING, locate).await?;
    print_line("Server", &backend.describe());
    Ok((client, backend))
}

/// Finds the server, then traces the route to it. Ctrl+C exits as usual until the trace starts,
/// and then stops the trace and keeps its results.
#[cfg(all(target_os = "macos", feature = "trace"))]
async fn run_trace(use_cloudflare: bool, exit_on_ctrl_c: &JoinHandle<()>) -> Result<()> {
    let (_, backend) = connect(use_cloudflare).await?;
    let url = reqwest::Url::parse(&backend.ping_url()).context("server url")?;
    let target = trace::resolve(url.host_str().context("server url has no host")?).await?;
    exit_on_ctrl_c.abort();
    trace::run(target, &backend.describe()).await
}

/// Animates `spinner` until `work` finishes, then erases it.
async fn with_spinner<T: Send + 'static>(
    mut spinner: Spinner,
    detail: &str,
    work: impl Future<Output = Result<T>> + Send + 'static,
) -> Result<T> {
    let mut task = tokio::spawn(work);
    let mut tick = tokio::time::interval(Duration::from_millis(80));
    let result = loop {
        tokio::select! {
            _ = tick.tick() => spinner.tick(detail),
            res = &mut task => break res?,
        }
    };
    spinner.clear();
    result
}

/// Each ping phase samples for at least this long, starting a sample every `PING_INTERVAL`.
const MIN_PING_DURATION: Duration = Duration::from_secs(2);
const PING_INTERVAL: Duration = Duration::from_millis(100);

/// After this many samples, stop early if sampling has already taken longer than
/// `SLOW_PING_BUDGET`: a slow link doesn't need ten round trips to characterise it.
const SLOW_PING_CUTOFF: usize = 5;
const SLOW_PING_BUDGET: Duration = Duration::from_secs(4);

/// Makes a discarded warm-up request, then returns a probe that sends a GET on the same connection.
async fn http_probe(
    client: Client,
    url: String,
) -> Result<impl Fn() -> BoxFuture<'static, Result<()>> + Send + Sync + 'static> {
    let get = move || {
        let request = client.get(&url);
        async move {
            let resp = request.send().await.context("ping request")?;
            resp.bytes().await.context("ping response body")?;
            Ok(())
        }
        .boxed()
    };
    get().await.context("warm-up request")?;
    Ok(get)
}

/// Finds a port the router answers on, then returns a probe that opens a TCP connection to it.
async fn router_probe(
    gateway: Ipv4Addr,
) -> Result<impl Fn() -> BoxFuture<'static, Result<()>> + Send + Sync + 'static> {
    let addr = router::locate(gateway).await?;
    Ok(move || router::probe(addr).boxed())
}

/// Times `probe` until there are `count` samples and `MIN_PING_DURATION` has passed.
/// Each sample is pushed to `samples` as it completes so the caller can show running stats.
async fn sample_pings<P, F>(
    probe: P,
    count: usize,
    samples: Arc<Mutex<Vec<Duration>>>,
) -> Result<()>
where
    P: Fn() -> F,
    F: Future<Output = Result<()>>,
{
    let sampling_started = Instant::now();
    let mut interval = tokio::time::interval(PING_INTERVAL);
    interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut taken = 0;
    while taken < count || sampling_started.elapsed() < MIN_PING_DURATION {
        interval.tick().await;
        let start = Instant::now();
        probe().await?;
        let elapsed = start.elapsed();
        samples.lock().expect("ping samples lock").push(elapsed);
        taken += 1;
        if taken == SLOW_PING_CUTOFF && sampling_started.elapsed() > SLOW_PING_BUDGET {
            break;
        }
    }
    Ok(())
}

/// The result line of a ping phase for the samples so far.
fn ping_line(label: &str, samples: &[Duration]) -> String {
    let ms = |d: &Duration| d.as_secs_f64() * 1000.0;
    let min = samples.iter().min().map_or(0.0, ms);
    let max = samples.iter().max().map_or(0.0, ms);
    let mean = samples.iter().map(ms).sum::<f64>() / samples.len().max(1) as f64;
    let plural = if samples.len() == 1 { "" } else { "s" };
    format!(
        "{label:<LABEL_WIDTH$} min {min:.1} ms   mean {mean:.1} ms   max {max:.1} ms   ({} sample{plural})",
        samples.len()
    )
}

/// Runs a ping phase: a spinner while `setup` prepares the probe and until the first sample,
/// then the min/mean/max line redrawn as each further sample arrives.
async fn run_ping<S, P, F>(label: &'static str, count: usize, setup: S) -> Result<()>
where
    S: Future<Output = Result<P>> + Send + 'static,
    P: Fn() -> F + Send + Sync + 'static,
    F: Future<Output = Result<()>> + Send,
{
    let samples = Arc::new(Mutex::new(Vec::with_capacity(count)));
    let mut spinner = Spinner::new(label);
    let line = LiveLine::new();
    spinner.tick("");

    let mut task = tokio::spawn({
        let samples = samples.clone();
        async move { sample_pings(setup.await?, count, samples).await }
    });
    let mut tick = tokio::time::interval(Duration::from_millis(80));
    let result = loop {
        tokio::select! {
            _ = tick.tick() => {
                let samples = samples.lock().expect("ping samples lock");
                if samples.is_empty() {
                    spinner.tick("");
                } else {
                    line.update(&ping_line(label, &samples));
                }
            }
            res = &mut task => break res?,
        }
    };
    let samples = samples.lock().expect("ping samples lock");
    if samples.is_empty() {
        spinner.clear();
        return result;
    }
    line.finish(&ping_line(label, &samples));
    result
}

/// Runs a throughput phase: spawns the workers and drives the live bar with the average speed
/// so far until the deadline or until the workers finish (an NDT7 server ends the test itself).
/// The bar ends on the same average, so it doesn't jump when the phase finishes. With `drain`
/// the workers may finish their final exchange (bounded) before the average is taken.
async fn run_phase<F>(
    label: &'static str,
    above: Option<Finished>,
    duration: Duration,
    drain: bool,
    spawn: F,
) -> Result<Finished>
where
    F: FnOnce(Instant, &Arc<AtomicU64>) -> JoinSet<Result<()>>,
{
    let counter = Arc::new(AtomicU64::new(0));
    let start = Instant::now();
    let deadline = start + duration;
    let mut set = spawn(deadline, &counter);
    let mut bar = SpeedBar::new(label, above);
    bar.update(0.0);

    // The average is timed from the first byte, so connection setup (several seconds on a
    // high-latency link) doesn't count as time spent transferring.
    let mut first_byte: Option<Instant> = None;
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    loop {
        tokio::select! {
            _ = tick.tick() => {
                let now = Instant::now();
                let total = counter.load(Ordering::Relaxed);
                if first_byte.is_none() && total > 0 {
                    first_byte = Some(now);
                }
                bar.update(average_mbps(total, first_byte, now));
                if now >= deadline {
                    break;
                }
            }
            res = set.join_next() => match res {
                Some(Ok(Err(e))) => { set.abort_all(); bar.finish(0.0); return Err(e); }
                Some(Err(e)) if !e.is_cancelled() => { set.abort_all(); bar.finish(0.0); return Err(e.into()); }
                Some(_) => {}
                None => break,
            }
        }
    }
    if drain {
        // Keep redrawing while the last exchange finishes: the average falls as time passes
        // without new bytes, and showing that avoids a jump when the bar is frozen.
        let drain_deadline = Instant::now() + Duration::from_secs(10);
        loop {
            tokio::select! {
                _ = tick.tick() => {
                    let now = Instant::now();
                    bar.update(average_mbps(counter.load(Ordering::Relaxed), first_byte, now));
                    if now >= drain_deadline {
                        break;
                    }
                }
                res = set.join_next() => if res.is_none() { break },
            }
        }
    }
    set.abort_all();
    Ok(bar.finish(average_mbps(
        counter.load(Ordering::Relaxed),
        first_byte,
        Instant::now(),
    )))
}

/// Average speed in Mbps over the time since the first byte; zero until there is one.
fn average_mbps(bytes: u64, first_byte: Option<Instant>, now: Instant) -> f64 {
    let secs = first_byte.map_or(0.0, |t| now.duration_since(t).as_secs_f64());
    if secs > 0.0 {
        bytes as f64 * 8.0 / secs / 1_000_000.0
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn average_is_timed_from_first_byte() {
        let t0 = Instant::now();
        assert_eq!(average_mbps(0, None, t0), 0.0);
        assert_eq!(average_mbps(1_000, Some(t0), t0), 0.0);
        // 2.5 MB over 2 s is 10 Mbps
        let mbps = average_mbps(2_500_000, Some(t0), t0 + Duration::from_secs(2));
        assert!((mbps - 10.0).abs() < 1e-9, "{mbps}");
    }

    #[test]
    fn ping_line_counts_samples() {
        let one = [Duration::from_millis(12)];
        assert_eq!(
            ping_line("Ping", &one),
            "Ping           min 12.0 ms   mean 12.0 ms   max 12.0 ms   (1 sample)"
        );
        let three = [
            Duration::from_millis(10),
            Duration::from_millis(20),
            Duration::from_millis(30),
        ];
        assert_eq!(
            ping_line(ROUTER_PING, &three),
            "Router Ping    min 10.0 ms   mean 20.0 ms   max 30.0 ms   (3 samples)"
        );
    }
}
