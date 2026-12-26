//! Keeping a paired phone connected without the user opening Smart Connect on it.
//!
//! In the background the phone app runs no LAN listener and never starts a reconnect to a
//! Windows-class PC itself (only to Lenovo-cloud pairs, or once when its UI comes back to the
//! foreground). So the PC has to reach out: `discovery::connect_now` tries the phone's
//! `/readyfor/mdns` (app open) and then wakes it over Bluetooth LE (app in the background), as the
//! genuine Windows PC does. This module decides *when*:
//! - `run`: the reconnect loop. Backoff 2/5/15/30/60 s, then every 5 min — but at most a minute
//!   (for the first `EAGER_ATTEMPTS`) while the phone answers on the LAN, since then it's almost
//!   certainly in Bluetooth range too and only a missed advert stood in the way. Between attempts
//!   it probes the phone's last LAN address every 30 s and tries at once when the phone comes back
//!   on Wi-Fi. `Daemon::nudge_reconnect` also cuts the wait short.
//! - `watch_system`: nudges the loop after a resume from suspend or a LAN address change, and
//!   keeps the invite addresses current.
//! - `ble_connect::watch_adapter`: nudges it when the PC's Bluetooth is turned on.

use std::io::ErrorKind;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use tokio::net::TcpStream;
use tokio::time::{Instant, sleep_until, timeout};
use tracing::{debug, info};

use crate::server::Daemon;

/// Waits before attempt N (0-based). The last value repeats forever.
const BACKOFF_S: [u64; 6] = [2, 5, 15, 30, 60, 300];
/// While the phone is on the LAN, retry at least once a minute for this many attempts.
const EAGER_ATTEMPTS: usize = 15;
const EAGER_CAP: Duration = Duration::from_secs(60);
/// How often to check, between attempts, whether the phone is back on the LAN.
const PROBE_EVERY: Duration = Duration::from_secs(30);
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
/// Any closed port will do: a present phone answers a SYN with a reset.
const PROBE_PORT: u16 = 11000;
const WATCH_EVERY: Duration = Duration::from_secs(5);
/// Suspend shows up as boot-time clock running ahead of the monotonic clock.
const SUSPEND_THRESHOLD: Duration = Duration::from_secs(10);

pub fn backoff(attempt: usize, phone_on_lan: bool) -> Duration {
    let wait = Duration::from_secs(BACKOFF_S[attempt.min(BACKOFF_S.len() - 1)]);
    if phone_on_lan && attempt < EAGER_ATTEMPTS { wait.min(EAGER_CAP) } else { wait }
}

/// Whether the phone is on the LAN, from a TCP connect to its last address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Presence {
    /// It answered (connected, or refused: its kernel is there, the port just isn't open).
    Present,
    /// No answer, or no route: off Wi-Fi, out of range, or switched off.
    Absent,
    /// Couldn't tell (e.g. this PC has no network either).
    Unknown,
}

pub fn classify(result: &std::io::Result<()>) -> Presence {
    match result {
        Ok(()) => Presence::Present,
        Err(e) => match e.kind() {
            ErrorKind::ConnectionRefused | ErrorKind::ConnectionReset => Presence::Present,
            ErrorKind::TimedOut | ErrorKind::HostUnreachable => Presence::Absent,
            _ => Presence::Unknown,
        },
    }
}

/// One TCP SYN to the phone; costs nothing on the radio, unlike a Bluetooth scan.
pub async fn probe(ip: IpAddr) -> Presence {
    let addr = SocketAddr::new(ip, PROBE_PORT);
    match timeout(PROBE_TIMEOUT, TcpStream::connect(addr)).await {
        Ok(r) => classify(&r.map(drop)),
        Err(_) => Presence::Absent,
    }
}

/// Why the loop stopped waiting.
#[derive(Debug, PartialEq, Eq)]
enum Wake {
    Backoff,
    Nudged,
    PhoneBack,
}

/// The reconnect loop (one at a time, see `Daemon::spawn_auto_reconnect`). Runs until connected,
/// the user disconnects, or there's no paired phone.
pub async fn run(daemon: Arc<Daemon>, reason: &'static str) {
    info!("auto-reconnect ({reason})");
    let mut attempt = 0usize;
    let mut presence = Presence::Unknown;
    loop {
        if attempt > 0 {
            presence = probe_endpoints(&daemon).await;
        }
        let wake = wait(&daemon, backoff(attempt, presence == Presence::Present), &mut presence).await;
        if !daemon.should_dial_back() || daemon.pairing.lock().unwrap().is_empty() {
            break;
        }
        if wake != Wake::Backoff {
            debug!(?wake, "auto-reconnect: woken early; backoff restarts");
            attempt = 0;
        }
        let started = Instant::now();
        let (ok, msg) = crate::discovery::connect_now(&daemon).await;
        info!(attempt, ok, took_ms = started.elapsed().as_millis() as u64, "auto-reconnect: {msg}");
        if ok {
            // The phone dials back on its own; give it a moment before deciding.
            if daemon.wait_connected(Duration::from_secs(5)).await {
                break;
            }
        }
        attempt += 1;
    }
}

async fn probe_endpoints(daemon: &Daemon) -> Presence {
    let mut best = Presence::Unknown;
    for (_, ip) in daemon.phone_ips_to_probe() {
        match probe(ip).await {
            Presence::Present => return Presence::Present,
            Presence::Absent if best == Presence::Unknown => best = Presence::Absent,
            _ => {}
        }
    }
    best
}

/// Sleeps for `delay`, probing the phone's LAN/USB presence every `PROBE_EVERY`; returns early on a
/// nudge or when the phone goes from absent to present.
async fn wait(daemon: &Daemon, delay: Duration, presence: &mut Presence) -> Wake {
    let deadline = Instant::now() + delay;
    loop {
        let next = deadline.min(Instant::now() + PROBE_EVERY);
        tokio::select! {
            _ = sleep_until(next) => {}
            _ = daemon.reconnect_nudged() => return Wake::Nudged,
        }
        if Instant::now() >= deadline {
            return Wake::Backoff;
        }
        if daemon.phone_ips_to_probe().is_empty() {
            continue;
        }
        let now = probe_endpoints(daemon).await;
        let was = std::mem::replace(presence, now);
        debug!(?was, ?now, "auto-reconnect: presence probe");
        if was == Presence::Absent && now == Presence::Present {
            info!("auto-reconnect: the phone is reachable");
            return Wake::PhoneBack;
        }
    }
}

/// Private IPv4 addresses on physical-looking interfaces, ordering wired USB NICs before Wi-Fi/LAN.
/// Container bridges and VPN tunnels are skipped because the phone would try (and time out on) every listed IP.
pub fn detect_lan_ips() -> Result<Vec<IpAddr>> {
    detect_lan_ips_with_links(&crate::usb::detect_usb_links())
}

/// Like [`detect_lan_ips`] but reuses an existing USB scan (so periodic watchers don't run the
/// platform's USB inspection twice per tick).
pub fn detect_lan_ips_with_links(usb_links: &[crate::usb::UsbLink]) -> Result<Vec<IpAddr>> {
    let raw: Vec<(String, IpAddr)> = if_addrs::get_if_addrs()?
        .into_iter()
        .filter_map(|i| match i.ip() {
            IpAddr::V4(v4) if v4.is_private() => Some((i.name, IpAddr::V4(v4))),
            _ => None,
        })
        .collect();
    Ok(order_lan_ips(&raw, usb_links))
}

/// Pure testable ordering/filtering of interface IPv4 addresses: skips virtual interfaces and
/// places USB NIC IPv4s first (in [`crate::usb::UsbLink`] priority order), followed by sorted Wi-Fi/LAN IPs.
pub fn order_lan_ips(raw: &[(String, IpAddr)], usb_links: &[crate::usb::UsbLink]) -> Vec<IpAddr> {
    const SKIP: &[&str] = &[
        "lo", "docker", "br-", "veth", "virbr", "tun", "tap", "wg", "tailscale", // Linux
        "utun", "awdl", "llw", "bridge", "ap", "anpi", "gif", "stf", // macOS
    ];
    let mut usb = Vec::new();
    let mut other = Vec::new();
    for (name, ip) in raw {
        if SKIP.iter().any(|p| name.starts_with(p)) {
            continue;
        }
        let IpAddr::V4(v4) = *ip else { continue };
        if !v4.is_private() {
            continue;
        }
        if usb_links.iter().any(|l| l.iface == *name || l.local_ip == v4) {
            usb.push(*ip);
        } else {
            other.push(*ip);
        }
    }
    other.sort();
    other.dedup();
    let mut out = Vec::new();
    for ip in usb.into_iter().chain(other) {
        if !out.contains(&ip) {
            out.push(ip);
        }
    }
    out
}

/// Whether the LAN came up or gained an address since the last look (a reason to retry now).
pub fn gained_address(before: &[IpAddr], now: &[IpAddr]) -> bool {
    now.iter().any(|ip| !before.contains(ip))
}

/// How long the system was suspended between two readings of (boot-time, monotonic) clocks.
pub fn slept_for(before: (Duration, Duration), now: (Duration, Duration)) -> Duration {
    let boot = now.0.saturating_sub(before.0);
    let mono = now.1.saturating_sub(before.1);
    boot.saturating_sub(mono)
}

#[cfg(target_os = "linux")]
fn clocks() -> (Duration, Duration) {
    fn read(clock: libc::clockid_t) -> Duration {
        let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        // SAFETY: clock_gettime only writes the timespec we pass; both clocks exist on Linux.
        if unsafe { libc::clock_gettime(clock, &mut ts) } != 0 {
            return Duration::ZERO;
        }
        Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32)
    }
    (read(libc::CLOCK_BOOTTIME), read(libc::CLOCK_MONOTONIC))
}

/// macOS has no `CLOCK_BOOTTIME`; the wall clock keeps running through sleep while `Instant`
/// stops, so the difference is exactly the time spent suspended.
#[cfg(target_os = "macos")]
fn clocks() -> (Duration, Duration) {
    use std::sync::OnceLock;
    static START: OnceLock<std::time::Instant> = OnceLock::new();
    let start = START.get_or_init(std::time::Instant::now);
    let wall = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    (wall, start.elapsed())
}

/// Watches for resume from suspend, LAN address changes, and USB interface attach/detach. With
/// `refresh_ips` (no `--ip`), the invite addresses follow the PC's current LAN/USB addresses.
pub async fn watch_system(daemon: Arc<Daemon>, refresh_ips: bool) {
    let mut last_clocks = clocks();
    let links = tokio::task::spawn_blocking(crate::usb::detect_usb_links).await.unwrap_or_default();
    daemon.apply_usb_links(links.clone());
    let mut last_ips = detect_lan_ips_with_links(&links).unwrap_or_default();
    let mut tick = tokio::time::interval(WATCH_EVERY);
    tick.tick().await;
    let mut usb_neighbor_retries: u8 = if daemon.has_unresolved_usb_neighbor() { 6 } else { 0 };
    let mut usb_neighbor_deadline = (usb_neighbor_retries > 0).then(|| Instant::now() + Duration::from_millis(500));
    loop {
        let usb_probe_fired = tokio::select! {
            _ = tick.tick() => false,
            _ = async {
                match usb_neighbor_deadline {
                    Some(d) => sleep_until(d).await,
                    None => std::future::pending::<()>().await,
                }
            } => true,
        };
        let now_clocks = clocks();
        let slept = slept_for(last_clocks, now_clocks);
        last_clocks = now_clocks;
        if slept > SUSPEND_THRESHOLD {
            info!(slept_s = slept.as_secs(), "this PC resumed from suspend");
            daemon.nudge_reconnect("resumed from suspend");
        }
        let links = tokio::task::spawn_blocking(crate::usb::detect_usb_links).await.unwrap_or_default();
        let usb_change = daemon.apply_usb_links(links.clone());
        if !daemon.has_unresolved_usb_neighbor() {
            usb_neighbor_retries = 0;
            usb_neighbor_deadline = None;
        } else if usb_change.plugged_in {
            usb_neighbor_retries = 6;
            usb_neighbor_deadline = Some(Instant::now() + Duration::from_millis(500));
        } else if usb_probe_fired {
            usb_neighbor_retries = usb_neighbor_retries.saturating_sub(1);
            usb_neighbor_deadline = (usb_neighbor_retries > 0).then(|| Instant::now() + Duration::from_millis(500));
        }
        let Ok(ips) = detect_lan_ips_with_links(&links) else { continue };
        let ips_changed = ips != last_ips;
        if !ips_changed && !usb_change.changed {
            continue;
        }
        let gained = gained_address(&last_ips, &ips);
        last_ips = ips.clone();
        // Keep the old addresses while offline: an empty policy list makes the phone ignore invites.
        if refresh_ips && !ips.is_empty() {
            daemon.set_ips(ips);
        }
        if usb_change.unplugged_active_usb {
            info!("USB network disconnected while active; closing USB session for failover");
            daemon.drop_active_for_switch();
            daemon.nudge_reconnect("USB unplugged; failing over to Wi-Fi");
        } else if usb_change.plugged_in {
            daemon.nudge_reconnect("USB network interface attached");
        } else if gained {
            daemon.nudge_reconnect("the network came up or changed");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_grows_then_settles_at_five_minutes() {
        let s: Vec<u64> = (0..8).map(|a| backoff(a, false).as_secs()).collect();
        assert_eq!(s, [2, 5, 15, 30, 60, 300, 300, 300]);
    }

    #[test]
    fn backoff_stays_eager_while_the_phone_is_on_the_lan() {
        let s: Vec<u64> = (0..8).map(|a| backoff(a, true).as_secs()).collect();
        assert_eq!(s, [2, 5, 15, 30, 60, 60, 60, 60]);
        assert_eq!(backoff(EAGER_ATTEMPTS, true).as_secs(), 300);
    }

    #[test]
    fn a_refusing_phone_is_present() {
        let e = |k| Err(std::io::Error::from(k));
        assert_eq!(classify(&Ok(())), Presence::Present);
        assert_eq!(classify(&e(ErrorKind::ConnectionRefused)), Presence::Present);
        assert_eq!(classify(&e(ErrorKind::TimedOut)), Presence::Absent);
        assert_eq!(classify(&e(ErrorKind::HostUnreachable)), Presence::Absent);
        assert_eq!(classify(&e(ErrorKind::NetworkUnreachable)), Presence::Unknown);
    }

    #[test]
    fn suspend_is_boot_time_running_ahead() {
        let s = |x| Duration::from_secs(x);
        assert_eq!(slept_for((s(100), s(100)), (s(105), s(105))), s(0));
        assert_eq!(slept_for((s(100), s(100)), (s(705), s(105))), s(600));
        assert_eq!(slept_for((s(100), s(100)), (s(90), s(105))), s(0));
    }

    #[test]
    fn only_new_addresses_count_as_the_network_coming_up() {
        let a: IpAddr = "192.168.1.20".parse().unwrap();
        let b: IpAddr = "10.0.0.5".parse().unwrap();
        assert!(gained_address(&[], &[a]));
        assert!(gained_address(&[a], &[a, b]));
        assert!(!gained_address(&[a, b], &[a]));
        assert!(!gained_address(&[a], &[]));
    }

    #[test]
    fn usb_interfaces_sort_ahead_of_wifi_lan() {
        let link = crate::usb::UsbLink {
            iface: "en10".into(),
            local_ip: std::net::Ipv4Addr::new(192, 168, 201, 162),
            prefix_len: 24,
            gateway_ip: None,
            neighbor_ip: Some(std::net::Ipv4Addr::new(192, 168, 201, 161)),
            driver: Some("AppleUSBNCM".into()),
            vendor_id: Some(crate::usb::VID_MOTOROLA),
            speed_mbps: Some(480),
            carrier: true,
        };
        let raw = vec![
            ("en0".into(), "10.60.248.150".parse().unwrap()),
            ("en10".into(), "192.168.201.162".parse().unwrap()),
            ("utun0".into(), "172.16.0.1".parse().unwrap()),
        ];
        assert_eq!(
            order_lan_ips(&raw, &[link]),
            vec![
                "192.168.201.162".parse::<IpAddr>().unwrap(),
                "10.60.248.150".parse::<IpAddr>().unwrap(),
            ]
        );
    }
}
