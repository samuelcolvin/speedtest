# speedtest

A terminal speed test: the state of your Wi-Fi connection, ping to your router, then internet download, upload and ping.
`speedtest trace` shows where on the route to the server the delay is.

```
Wi-Fi          Wi-Fi 5 (802.11ac)   WPA2 Personal
Link rate      866 Mbps
Channel        36, 5 GHz, 80 MHz wide   (13 of 26 access points seen use it)
Signal         -41 dBm (excellent)
Noise          -98 dBm   SNR 57 dB (excellent)
Router Ping    min 2.9 ms   mean 4.6 ms   max 11.2 ms   (20 samples)
Server         Dallas, US
Download       ▰▰▰▰▰▰▰▰▰▰▰▰▰▰▰▰▰▰▰▰▰▰▰▰▰▰▰▰▰▰▰▰▰▰▰▰▰▰▰▰▰▱▱▱▱▱▱▱▱▱    412.5 Mbps  (0–500)
Upload         ▰▰▰▰▰▱▱▱▱▱▱▱▱▱▱▱▱▱▱▱▱▱▱▱▱▱▱▱▱▱▱▱▱▱▱▱▱▱▱▱▱▱▱▱▱▱▱▱▱▱     47.3 Mbps  (0–500)
Ping           min 12.3 ms   mean 14.1 ms   max 19.8 ms   (20 samples)
```

In a terminal, every bar cell is the same `▰` glyph, white for the lit part and gray for the rest.
The bar redraws in place while the phase runs and stays at the overall average when it ends.
The scale starts at 0–10 Mbps and grows to the next of 20, 50, 100, 200, 500, 1000 and so on as the speed exceeds it.
Download and upload share one scale: upload starts on the scale download ended on, and if upload outgrows it, the
download bar is redrawn on the larger scale.
When stdout is not a terminal, only the finished lines are printed.

## Install

```
cargo install --path . --locked
```

or `make install-cli`.

Steps that the operating system doesn't support are skipped, and the internet tests always run.
Two cargo features have macOS-only dependencies. Both are on by default and have no effect on other systems:

- `wifi` shows the Wi-Fi details, using the CoreWLAN bindings.
- `trace` adds the `speedtest trace` command, using `socket2` and `libc`.

To build without them:

```
cargo install --path . --locked --no-default-features
```

## Usage

```
speedtest                  # nearest M-Lab server, 10 s per throughput phase, 2 s per ping phase
speedtest --cloudflare     # Cloudflare's speed test endpoints instead
speedtest --duration 5     # shorter download and upload phases
speedtest trace            # find the slow hop on the route to the server (macOS only)
```

| Flag              | Default | Meaning                                                                          |
| ----------------- | ------- | -------------------------------------------------------------------------------- |
| `--mlab`          | on      | Measure against the nearest [M-Lab](https://www.measurementlab.net/) NDT7 server |
| `--cloudflare`    | off     | Measure against `speed.cloudflare.com` instead                                   |
| `--duration SECS` | 10      | Length of each throughput phase; M-Lab servers end the test at 10 s              |
| `--connections N` | 4       | Parallel streams for Cloudflare; NDT7 is one stream by design                    |
| `--pings N`       | 10      | Minimum samples per ping phase, which also lasts at least 2 seconds              |

## How it measures

**Wi-Fi** details come from CoreWLAN and are shown on macOS only.
They are read once at the start, and left out when Wi-Fi is not connected or the default route uses another adapter.
The network name is not shown, because macOS withholds it from programs without Location Services permission.

- Link rate is the speed the radio has negotiated. It is an upper limit, and real throughput is lower.
- Channel counts the access points in the system's last scan that use the same primary channel. The scan may be out of
  date, can include your own router, and lists a router once per network it broadcasts.
- Signal is rated excellent from -50 dBm, good from -60 dBm, fair from -70 dBm and poor below that.
- SNR is signal minus noise, rated excellent from 40 dB, good from 25 dB, fair from 15 dB and poor below that.

**M-Lab** runs the servers behind the speed test in Google Search and Google Fiber.
The CLI asks `locate.measurementlab.net` for the nearest server, which is the location on the `Server` line, then runs
the [NDT7 protocol](https://github.com/m-lab/ndt-server/blob/main/spec/ndt7-protocol.md) over WebSockets.
Download counts the bytes the server streams for up to ten seconds.
Upload sends binary frames, starting at 8 KiB and doubling up to 16 MiB as the spec describes, until the deadline or the
server closes the socket.

**Cloudflare** uses the same endpoints as the test at `speed.cloudflare.com`: GET `__down?bytes=N` and POST `__up`.
Each of the parallel connections requests 25 MB at a time until the deadline.
Cloudflare returns 403 for larger requests and 429 after roughly an hour of heavy use from one address, with a
`Retry-After` header saying when the limit clears.
That is why M-Lab is the default.

**Ping** is an HTTP round trip to the chosen server, repeated on one warm connection after a discarded warm-up request.
It is not ICMP, so it needs no privileges.

**Router Ping** is the time to open a TCP connection to the default gateway, which covers only the local network.
It uses the first of ports 80, 443 and 53 to answer, and a refused connection counts as an answer.
The gateway comes from `route` on macOS and `/proc/net/route` on Linux.
If there is no gateway address, as with some VPNs, or on other systems, this step is skipped.
If the router doesn't answer, the line says so and the exit status is still 0.

Both ping phases start a sample every 100 ms, or when the previous one finishes if that is later.
They run for at least two seconds and at least `--pings` samples.
If the first five samples take more than four seconds in total, sampling stops at five.

The download and upload bars show the average speed since the first byte arrived, the same figure M-Lab's own
NDT7 clients show.
Connection setup is excluded, which matters on high-latency links where opening a connection can take seconds.
The figure settles as the phase runs and ends on the final result, so the bar does not jump when it stops.
For upload the count is bytes accepted by the socket.
The socket buffer fills quickly at the start, so early upload readings run high and fall as the test goes on.
At the deadline the upload waits for the server to finish the exchange, and the bar keeps updating while it does.

## Finding the slow hop

`speedtest trace` shows each router between you and the test server, and how much delay each one adds:

```
Server         London, GB

Hop  Delay added by this hop        Round trip  Router
  1  ▰                       +4 ms      4.3 ms  your router (192.168.1.254)
  2  ▰▰▰▰▰▰▰▰▰▰▰▰▰▰▰▰▰▰▰   +208 ms    215.6 ms  private address (172.16.0.1)  ◀ slowest
  3  no reply
  4                          +0 ms    219.5 ms  British Telecommunications (62.172.102.228)
  5                          +0 ms    212.4 ms  test server, London, GB (195.89.146.24)

Slowest step   +208 ms between your router (192.168.1.254) and private address (172.16.0.1), usually your broadband line
Packet loss    0% of 52 probes to the server
```

In a terminal the table updates while the trace runs, which takes 15 seconds.
Press Ctrl+C to stop sooner and keep the results so far.

A full-width bar is the latency of the whole route, so a bar's length is the share of it that the hop adds.
The slowest step is red if it adds at least 10 ms.
Round trip is the median time for a probe to reach that hop and return.
Add `--cloudflare` to trace the route to Cloudflare instead of M-Lab.

The command sends four rounds of ICMP probes per second, with increasing TTLs, to the server's IPv4 address.
A probe without a reply after two seconds is counted as lost.
It is macOS only, where this needs no root.
Routers often answer probes slowly, or not at all, while forwarding traffic at full speed.
Added delay is therefore counted only if every later hop shows it too, and packet loss is measured only at the server.
Times are round trips, so they don't show whether the delay is in the upload or the download direction.

Owner names come from [Team Cymru's IP-to-ASN service](https://www.team-cymru.com/ip-asn-mapping), queried over DNS with
the first three octets of each public hop address.
Hostnames come from reverse DNS and are shown when they say more than the address.

## Certificates

HTTPS and WebSocket connections trust the operating system's certificate store, and no certificates are compiled in.
On Linux this needs the CA certificates package, usually `ca-certificates`, which minimal containers often leave out.
Set `SSL_CERT_FILE` or `SSL_CERT_DIR` to use other certificates instead of the system's.

## Development

```
make format     # rustfmt
make check      # clippy with the pedantic group as errors
make test       # unit tests
make install-dev  # build and install pre-commit hooks
```
