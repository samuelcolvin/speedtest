//! Reads the state of the current Wi-Fi connection from CoreWLAN and formats it for display.
//!
//! macOS withholds the network name from programs without Location Services permission, so it
//! is not shown.

use objc2_core_wlan::{
    CWChannel, CWChannelBand, CWChannelWidth, CWPHYMode, CWSecurity, CWWiFiClient,
};

/// Upper bounds of "poor", "fair" and "good"; anything at or above the last is "excellent".
type Thresholds = [isize; 3];
const SIGNAL_DBM: Thresholds = [-70, -60, -50];
const SNR_DB: Thresholds = [15, 25, 40];

pub struct Wifi {
    phy: CWPHYMode,
    security: CWSecurity,
    link_mbps: f64,
    signal_dbm: isize,
    noise_dbm: isize,
    channel: Channel,
    /// Channels of the access points in the system's last scan, which can include our own.
    nearby: Vec<Channel>,
}

#[derive(Clone, Copy)]
struct Channel {
    number: isize,
    band: CWChannelBand,
    width: CWChannelWidth,
}

impl From<&CWChannel> for Channel {
    fn from(channel: &CWChannel) -> Self {
        // SAFETY: plain property getters on a live object.
        unsafe {
            Self {
                number: channel.channelNumber(),
                band: channel.channelBand(),
                width: channel.channelWidth(),
            }
        }
    }
}

impl Wifi {
    /// Returns the current connection, or `None` when Wi-Fi is off or not connected, or when
    /// `default_interface` shows that traffic uses another adapter such as Ethernet.
    /// A VPN's `utun` interface doesn't count as another adapter, since it may run over Wi-Fi.
    pub fn current(default_interface: Option<&str>) -> Option<Self> {
        // SAFETY: CoreWLAN getters without preconditions, called on objects retained here.
        unsafe {
            let interface = CWWiFiClient::sharedWiFiClient().interface()?;
            let name = interface.interfaceName()?.to_string();
            if default_interface.is_some_and(|d| d.starts_with("en") && d != name) {
                return None;
            }
            let channel = Channel::from(&*interface.wlanChannel()?);
            let signal_dbm = interface.rssiValue();
            // CoreWLAN reports 0 when the interface is not connected to a network.
            if signal_dbm == 0 {
                return None;
            }
            let nearby = interface
                .cachedScanResults()
                .map_or_else(Vec::new, |found| {
                    found
                        .iter()
                        .filter_map(|network| network.wlanChannel().map(|c| Channel::from(&*c)))
                        .collect()
                });
            Some(Self {
                phy: interface.activePHYMode(),
                security: interface.security(),
                link_mbps: interface.transmitRate(),
                signal_dbm,
                noise_dbm: interface.noiseMeasurement(),
                channel,
                nearby,
            })
        }
    }

    /// The label and text of each output line.
    pub fn lines(&self) -> Vec<(&'static str, String)> {
        let mut lines = vec![
            (
                "Wi-Fi",
                format!("{}   {}", phy_name(self.phy), security_name(self.security)),
            ),
            ("Link rate", format!("{:.0} Mbps", self.link_mbps)),
            ("Channel", self.channel_line()),
            (
                "Signal",
                format!(
                    "{} dBm ({})",
                    self.signal_dbm,
                    rate(self.signal_dbm, SIGNAL_DBM)
                ),
            ),
        ];
        // 0 means CoreWLAN could not measure the noise.
        if self.noise_dbm != 0 {
            let snr = self.signal_dbm - self.noise_dbm;
            lines.push((
                "Noise",
                format!(
                    "{} dBm   SNR {snr} dB ({})",
                    self.noise_dbm,
                    rate(snr, SNR_DB)
                ),
            ));
        }
        lines
    }

    fn channel_line(&self) -> String {
        let Channel {
            number,
            band,
            width,
        } = self.channel;
        let mut line = number.to_string();
        if let Some(band) = band_name(band) {
            line = format!("{line}, {band}");
        }
        if let Some(mhz) = width_mhz(width) {
            line = format!("{line}, {mhz} MHz wide");
        }
        if !self.nearby.is_empty() {
            let sharing = self
                .nearby
                .iter()
                .filter(|c| c.number == number && c.band == band)
                .count();
            line = format!(
                "{line}   ({sharing} of {} access points seen use it)",
                self.nearby.len()
            );
        }
        line
    }
}

fn rate(value: isize, [fair, good, excellent]: Thresholds) -> &'static str {
    if value >= excellent {
        "excellent"
    } else if value >= good {
        "good"
    } else if value >= fair {
        "fair"
    } else {
        "poor"
    }
}

fn phy_name(phy: CWPHYMode) -> &'static str {
    match phy {
        CWPHYMode::Mode11a => "802.11a",
        CWPHYMode::Mode11b => "802.11b",
        CWPHYMode::Mode11g => "802.11g",
        CWPHYMode::Mode11n => "Wi-Fi 4 (802.11n)",
        CWPHYMode::Mode11ac => "Wi-Fi 5 (802.11ac)",
        CWPHYMode::Mode11ax => "Wi-Fi 6 (802.11ax)",
        // kCWPHYMode11be, which this version of the bindings has no name for.
        CWPHYMode(7) => "Wi-Fi 7 (802.11be)",
        _ => "unknown standard",
    }
}

fn security_name(security: CWSecurity) -> &'static str {
    match security {
        CWSecurity::None => "open (not encrypted)",
        CWSecurity::WEP | CWSecurity::DynamicWEP => "WEP (insecure)",
        CWSecurity::WPAPersonal => "WPA Personal (outdated)",
        CWSecurity::WPAPersonalMixed => "WPA/WPA2 Personal",
        CWSecurity::WPA2Personal => "WPA2 Personal",
        CWSecurity::Personal => "WPA Personal",
        CWSecurity::WPAEnterprise => "WPA Enterprise (outdated)",
        CWSecurity::WPAEnterpriseMixed => "WPA/WPA2 Enterprise",
        CWSecurity::WPA2Enterprise => "WPA2 Enterprise",
        CWSecurity::Enterprise => "WPA Enterprise",
        CWSecurity::WPA3Personal => "WPA3 Personal",
        CWSecurity::WPA3Enterprise => "WPA3 Enterprise",
        CWSecurity::WPA3Transition => "WPA2/WPA3 Personal",
        CWSecurity::OWE => "Enhanced Open (encrypted, no password)",
        CWSecurity::OWETransition => "open or Enhanced Open",
        _ => "unknown security",
    }
}

fn band_name(band: CWChannelBand) -> Option<&'static str> {
    match band {
        CWChannelBand::Band2GHz => Some("2.4 GHz"),
        CWChannelBand::Band5GHz => Some("5 GHz"),
        CWChannelBand::Band6GHz => Some("6 GHz"),
        _ => None,
    }
}

fn width_mhz(width: CWChannelWidth) -> Option<u32> {
    match width {
        CWChannelWidth::Width20MHz => Some(20),
        CWChannelWidth::Width40MHz => Some(40),
        CWChannelWidth::Width80MHz => Some(80),
        CWChannelWidth::Width160MHz => Some(160),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn channel(number: isize, band: CWChannelBand) -> Channel {
        Channel {
            number,
            band,
            width: CWChannelWidth::Width80MHz,
        }
    }

    fn wifi() -> Wifi {
        Wifi {
            phy: CWPHYMode::Mode11ac,
            security: CWSecurity::WPA2Personal,
            link_mbps: 866.0,
            signal_dbm: -41,
            noise_dbm: -98,
            channel: channel(36, CWChannelBand::Band5GHz),
            nearby: vec![
                channel(36, CWChannelBand::Band5GHz),
                channel(3, CWChannelBand::Band2GHz),
            ],
        }
    }

    #[test]
    fn lines_describe_the_connection() {
        let expected = [
            ("Wi-Fi", "Wi-Fi 5 (802.11ac)   WPA2 Personal"),
            ("Link rate", "866 Mbps"),
            (
                "Channel",
                "36, 5 GHz, 80 MHz wide   (1 of 2 access points seen use it)",
            ),
            ("Signal", "-41 dBm (excellent)"),
            ("Noise", "-98 dBm   SNR 57 dB (excellent)"),
        ]
        .map(|(label, text)| (label, text.to_owned()));
        assert_eq!(wifi().lines(), expected);
    }

    #[test]
    fn unavailable_readings_are_left_out() {
        let wifi = Wifi {
            noise_dbm: 0,
            nearby: vec![],
            ..wifi()
        };
        let lines = wifi.lines();
        assert!(lines.iter().all(|(label, _)| *label != "Noise"));
        assert_eq!(lines[2].1, "36, 5 GHz, 80 MHz wide");
    }

    #[test]
    fn ratings_change_at_the_thresholds() {
        assert_eq!(rate(-50, SIGNAL_DBM), "excellent");
        assert_eq!(rate(-51, SIGNAL_DBM), "good");
        assert_eq!(rate(-70, SIGNAL_DBM), "fair");
        assert_eq!(rate(-71, SIGNAL_DBM), "poor");
        assert_eq!(rate(40, SNR_DB), "excellent");
        assert_eq!(rate(24, SNR_DB), "fair");
        assert_eq!(rate(14, SNR_DB), "poor");
    }
}
