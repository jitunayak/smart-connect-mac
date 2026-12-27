//! Control WebSocket server: TLS, `/readyfor/` upgrade, MANAGER handshake, then a
//! logging loop for everything the phone sends.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, watch};
use tokio::time::timeout;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::{self, ServerConfig};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::http::StatusCode;
use tracing::{info, warn};

use crate::clipboard::{self, LocalClipboard};
use crate::discovery;
use crate::notifications::{self, Notifier, PhoneCommand};
use crate::status::StatusHub;
use crate::identity::{self, Identity};
use crate::invite::{self, Invite};
use crate::pairing::PairingStore;
use crate::proto::{self, Hello, SERVICE_MANAGER, WsMsg};

const CONTROL_PATH: &str = "/readyfor/";
/// Windows sets a 40 s read deadline for the first frame after the upgrade.
const FIRST_MESSAGE_TIMEOUT: Duration = Duration::from_secs(40);
const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
const PING_INTERVAL: Duration = Duration::from_secs(20);
/// A session that hasn't produced a single frame (the phone answers our pings) for this long is
/// dead — the phone left Wi-Fi, or this PC slept — and is dropped so the reconnect loop can run.
/// Without it a dead TCP link looks "connected" until the kernel gives up (~15 min).
const PEER_SILENCE_LIMIT: Duration = Duration::from_secs(70);

/// A WebRTC control WebSocket carries only tiny control frames; the peer should drain them
/// within milliseconds. If a write to the phone takes longer than this the phone's TCP read
/// side has wedged: without the timeout the whole connection task hangs here forever (observed
/// on the wire: the phone stopped reading mid "Mobile desktop" session, every `->` log line
/// disappeared, the desktop's bearings (`cmd 9`) starved, and the video froze with no error
/// anywhere). Dropping the link lets the phone reconnect and both sides rebuild.
const WS_SEND_TIMEOUT: Duration = Duration::from_secs(5);

/// Preferred or active link transport between this PC and the phone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transport {
    Auto,
    Usb,
    Wifi,
}

impl Transport {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Usb => "usb",
            Self::Wifi => "wifi",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "" | "auto" => Some(Self::Auto),
            "usb" | "cable" => Some(Self::Usb),
            "wifi" | "wi-fi" | "wlan" | "lan" => Some(Self::Wifi),
            _ => None,
        }
    }
}

/// Summary of what changed after re-scanning host USB interfaces.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UsbChange {
    pub changed: bool,
    pub plugged_in: bool,
    pub unplugged_active_usb: bool,
}

struct ActiveSession {
    id: u64,
    transport: Transport,
    local_ip: Option<IpAddr>,
    kick: Arc<tokio::sync::Notify>,
}

pub struct QrOutput {
    pub invert: bool,
    pub svg_path: PathBuf,
}

pub struct Daemon {
    pub identity: Identity,
    pub pairing: Mutex<PairingStore>,
    pub invite: Mutex<Option<Invite>>,
    pub ws_port: u16,
    /// LAN addresses put in invites; refreshed by `reconnect::watch_system` when not pinned by `--ip`.
    ips: Mutex<Vec<IpAddr>>,
    /// Active USB NCM/RNDIS links (`usb::detect_usb_links`), kept separate from persisted Wi-Fi state.
    usb_links: Mutex<Vec<crate::usb::UsbLink>>,
    /// When USB interfaces were last rescanned on demand (throttles per-connection refreshes).
    usb_scan_at: Mutex<Option<Instant>>,
    pub token_ttl: Duration,
    pub qr: QrOutput,
    pub session_dir: PathBuf,
    /// The PC's Bluetooth MAC to advertise in the QR's `bleAddress` (None if BLE is off).
    pub ble_address: Option<String>,
    pub clipboard: Arc<LocalClipboard>,
    invite_notify: tokio::sync::Notify,
    /// Phone photo gallery over File Station service 168 (NFSv3 + custom gallery procedures).
    pub gallery: crate::gallery::GalleryHub,
    receive_dir: Mutex<PathBuf>,
    receive_dir_config: PathBuf,
    /// Do Not Disturb: phone notifications are stopped at the phone (svc 25 `cmd 6`).
    dnd: AtomicBool,
    dnd_config: PathBuf,
    active_sessions: AtomicUsize,
    next_session_id: AtomicU64,
    active_session: Mutex<Option<ActiveSession>>,
    connected_tx: watch::Sender<bool>,
    /// Last seen Wi-Fi `/readyfor/mdns` endpoint per paired phone (persisted in `phone-endpoints.json`).
    phone_mdns: Mutex<HashMap<String, SocketAddr>>,
    /// Ephemeral USB `/readyfor/mdns` endpoint per paired phone (never persisted to disk).
    phone_usb_mdns: Mutex<HashMap<String, SocketAddr>>,
    endpoints_path: PathBuf,
    /// When the phone last closed a session itself (e.g. the user tapped Disconnect).
    /// Set by an explicit Disconnect (phone `cmd 6` or desktop); cleared by any Connect. While set,
    /// the daemon doesn't reconnect on its own.
    user_disconnected: std::sync::atomic::AtomicBool,
    /// The phone sent svc 0 `cmd 6` ("I'm disconnecting") on the current session.
    phone_said_bye: std::sync::atomic::AtomicBool,
    reconnecting: std::sync::atomic::AtomicBool,
    /// Wakes the reconnect loop early (network change, resume, Bluetooth on, phone back on Wi-Fi).
    reconnect_nudge: tokio::sync::Notify,
    /// One connect attempt at a time (desktop button, CLI and the loop share BlueZ).
    pub(crate) connect_lock: tokio::sync::Mutex<()>,
    /// Set while an explicit transport switch is closing the old session so its teardown does not
    /// start a competing auto-reconnect loop; consumed by `end_session` or `begin_session`.
    suppress_auto_reconnect: std::sync::atomic::AtomicBool,
    /// Whether Connect may wake a backgrounded phone over Bluetooth LE (`--no-ble-wake` turns it off).
    ble_wake: std::sync::atomic::AtomicBool,
    /// The paired phone's last Wi-Fi LAN address (never overwritten by transient USB IPs).
    phone_ip: Mutex<Option<IpAddr>>,
    /// The paired phone's last USB address while tethered, for USB presence probes.
    usb_phone_ip: Mutex<Option<IpAddr>>,
    pub status: StatusHub,
    /// Messages for the phone from desktop-side features (notification clicks…).
    pub to_phone: broadcast::Sender<PhoneCommand>,
    /// Every frame from the phone as (serviceId, data), for desktop clients (`watch`), e.g. the
    /// mirror viewer relaying WebRTC signalling.
    pub from_phone: broadcast::Sender<PhoneCommand>,
    pub notifier: std::sync::OnceLock<Arc<Notifier>>,
    /// Per-service svc 25 `cap` flags set by helpers (e.g. cross control's in-use bit), merged over
    /// `proto::device_status_caps()` so the phone always gets the full tile map.
    pub cap_overrides: Mutex<serde_json::Map<String, Value>>,
}

impl Daemon {
    pub fn new(
        identity: Identity,
        pairing: PairingStore,
        ws_port: u16,
        ips: Vec<IpAddr>,
        token_ttl: Duration,
        qr: QrOutput,
        session_dir: PathBuf,
        ble_address: Option<String>,
    ) -> Self {
        // Last known /readyfor/mdns endpoint per phone, kept across restarts.
        let endpoints_path = session_dir.with_file_name("phone-endpoints.json");
        let mut endpoints: HashMap<String, SocketAddr> =
            std::fs::read(&endpoints_path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        // Older builds misclassified USB sessions as Wi-Fi and saved an address on the stock USB
        // subnet. Drop those stale entries instead of dialing them as Wi-Fi/Bluetooth after unplug.
        let stored_endpoints = endpoints.len();
        endpoints.retain(|_, addr| !crate::usb::is_stock_usb_subnet(addr.ip()));
        if endpoints.len() != stored_endpoints {
            if let Ok(json) = serde_json::to_vec_pretty(&endpoints) {
                let _ = crate::identity::write_private(&endpoints_path, &json);
            }
            warn!(removed = stored_endpoints - endpoints.len(), "dropped stale USB-subnet endpoints from phone-endpoints.json");
        }
        let receive_dir_config = session_dir.with_file_name("receive-dir");
        let receive_dir = std::fs::read_to_string(&receive_dir_config)
            .ok()
            .map(|s| PathBuf::from(s.trim()))
            .filter(|p| p.is_absolute())
            .unwrap_or_else(crate::platform::default_receive_dir);
        let dnd_config = session_dir.with_file_name("dnd");
        let dnd = std::fs::read_to_string(&dnd_config).is_ok_and(|s| matches!(s.trim(), "1" | "true"));
        let status = StatusHub::new(!pairing.is_empty(), Some(qr.svg_path.display().to_string()), None);
        status.set_receive_dir(&receive_dir);
        status.set_dnd(dnd);
        let phone_ip = endpoints.values().next().map(SocketAddr::ip);
        Self {
            identity,
            pairing: Mutex::new(pairing),
            invite: Mutex::new(None),
            ws_port,
            ips: Mutex::new(ips),
            usb_links: Mutex::new(Vec::new()),
            usb_scan_at: Mutex::new(None),
            token_ttl,
            qr,
            session_dir,
            ble_address,
            clipboard: LocalClipboard::new(),
            invite_notify: tokio::sync::Notify::new(),
            gallery: crate::gallery::GalleryHub::default(),
            receive_dir: Mutex::new(receive_dir),
            receive_dir_config,
            dnd: AtomicBool::new(dnd),
            dnd_config,
            active_sessions: AtomicUsize::new(0),
            next_session_id: AtomicU64::new(0),
            active_session: Mutex::new(None),
            connected_tx: watch::channel(false).0,
            phone_mdns: Mutex::new(endpoints),
            phone_usb_mdns: Mutex::new(HashMap::new()),
            endpoints_path,
            user_disconnected: std::sync::atomic::AtomicBool::new(false),
            phone_said_bye: std::sync::atomic::AtomicBool::new(false),
            reconnecting: std::sync::atomic::AtomicBool::new(false),
            reconnect_nudge: tokio::sync::Notify::new(),
            connect_lock: tokio::sync::Mutex::new(()),
            suppress_auto_reconnect: std::sync::atomic::AtomicBool::new(false),
            ble_wake: std::sync::atomic::AtomicBool::new(true),
            phone_ip: Mutex::new(phone_ip),
            usb_phone_ip: Mutex::new(None),
            status,
            to_phone: broadcast::channel(32).0,
            from_phone: broadcast::channel(256).0,
            notifier: std::sync::OnceLock::new(),
            cap_overrides: Mutex::default(),
        }
    }

    /// Svc 25 `cmd 1` carrying the full tile map (base caps + helper overrides).
    pub fn device_status(&self) -> Value {
        let overrides = self.cap_overrides.lock().unwrap().clone();
        proto::device_status_msg(&self.identity.device_name, pc_battery(), &overrides)
    }

    /// Keeps a valid invite on screen while no phone is connected. Windows uses a 60 s
    /// token; the TTL here is configurable because only the PC enforces it.
    pub async fn invite_loop(self: Arc<Self>) {
        loop {
            let next_expiry = {
                let mut slot = self.invite.lock().unwrap();
                let idle = self.active_sessions.load(Ordering::SeqCst) == 0;
                let needs_new = match slot.as_ref() {
                    None => idle,
                    Some(inv) => Instant::now() >= inv.expires,
                };
                if needs_new {
                    let inv = self.new_invite(self.token_ttl);
                    if let Err(e) = self.show_qr(&inv) {
                        warn!("rendering QR failed: {e:#}");
                    }
                    *slot = Some(inv);
                }
                slot.as_ref().map(|inv| inv.expires.saturating_duration_since(Instant::now()))
            };
            match next_expiry {
                Some(wait) => {
                    tokio::select! {
                        _ = tokio::time::sleep(wait) => {}
                        _ = self.invite_notify.notified() => {}
                    }
                }
                None => self.invite_notify.notified().await,
            }
        }
    }

    fn show_qr(&self, inv: &Invite) -> Result<()> {
        let payload = inv.qr_payload(&self.identity, self.ble_address.as_deref());
        invite::write_svg(&payload, &self.qr.svg_path)?;
        self.status.update(|s| s.pairing_payload = Some(payload.clone()));
        println!("{}", invite::render_terminal(&payload, self.qr.invert)?);
        info!(
            ttl_s = self.token_ttl.as_secs(),
            svg = %self.qr.svg_path.display(),
            bytes = payload.len(),
            "scan this QR in Smart Connect on the phone"
        );
        Ok(())
    }

    /// Whether any phone currently holds a control session.
    pub fn is_connected(&self) -> bool {
        self.active_sessions.load(Ordering::SeqCst) > 0
    }

    /// Waits up to `max_wait` for a phone session to become active; returns current state.
    pub(crate) async fn wait_connected(&self, max_wait: Duration) -> bool {
        if self.is_connected() {
            return true;
        }
        let mut rx = self.connected_tx.subscribe();
        let _ = tokio::time::timeout(max_wait, rx.wait_for(|&c| c)).await;
        self.is_connected()
    }

    /// Whether the daemon may reconnect on its own: not connected, and the user didn't disconnect.
    pub fn should_dial_back(&self) -> bool {
        !self.is_connected() && !self.user_disconnected.load(Ordering::SeqCst)
    }

    /// Desktop-side Disconnect: close the session; stay disconnected until the user connects again.
    pub fn disconnect(&self) -> bool {
        let kick = self.active_session.lock().unwrap().as_ref().map(|s| s.kick.clone());
        let Some(kick) = kick else {
            return false;
        };
        self.user_disconnected.store(true, Ordering::SeqCst);
        kick.notify_waiters();
        true
    }

    /// Ends any active session so the reconnect loop can bring up another link (e.g. after a USB
    /// unplug), without marking the session as user-disconnected.
    pub fn drop_active_for_switch(&self) -> bool {
        self.drop_active(false)
    }

    /// Ends the active session for an explicit `connect`/`switch_transport` attempt. The caller
    /// owns the follow-up dial, so the old session's teardown must not start a competing
    /// auto-reconnect loop of its own.
    pub fn drop_active_for_manual_switch(&self) -> bool {
        self.drop_active(true)
    }

    fn drop_active(&self, manual_switch: bool) -> bool {
        let guard = self.active_session.lock().unwrap();
        let Some(kick) = guard.as_ref().map(|s| s.kick.clone()) else {
            return false;
        };
        if manual_switch {
            self.suppress_auto_reconnect.store(true, Ordering::SeqCst);
        }
        // Notify while still holding the lock so `end_session` can't consume the suppression flag
        // before we set it.
        kick.notify_waiters();
        true
    }

    pub fn active_transport(&self) -> Option<Transport> {
        self.active_session.lock().unwrap().as_ref().map(|s| s.transport)
    }

    /// Refreshes USB links on demand when a peer/local address doesn't match the cached links, so
    /// a connection or mDNS advert that races the periodic scan is still classified as USB (and
    /// never persisted as a Wi-Fi endpoint). Throttled to avoid spawning a scan per packet.
    pub async fn ensure_usb_links_for(&self, local_ip: Option<IpAddr>, peer_ip: IpAddr) {
        {
            let links = self.usb_links.lock().unwrap();
            if crate::usb::is_usb_ip(peer_ip, &links)
                || local_ip.is_some_and(|ip| crate::usb::is_usb_ip(ip, &links))
            {
                return;
            }
        }
        {
            let now = Instant::now();
            let mut last = self.usb_scan_at.lock().unwrap();
            if last.is_some_and(|t| now.saturating_duration_since(t) < Duration::from_secs(1)) {
                return;
            }
            *last = Some(now);
        }
        let Ok(links) = tokio::task::spawn_blocking(crate::usb::detect_usb_links).await else { return };
        self.apply_usb_links(links);
    }

    fn begin_session(&self, transport: Transport, local_ip: Option<IpAddr>) -> (u64, Arc<tokio::sync::Notify>) {
        let id = self.next_session_id.fetch_add(1, Ordering::SeqCst) + 1;
        let kick = Arc::new(tokio::sync::Notify::new());
        // A new session supersedes any pending manual-switch suppression from the old one.
        self.suppress_auto_reconnect.store(false, Ordering::SeqCst);
        let prev = self.active_session.lock().unwrap().replace(ActiveSession {
            id,
            transport,
            local_ip,
            kick: kick.clone(),
        });
        if let Some(old) = prev {
            old.kick.notify_waiters();
        }
        if self.active_sessions.fetch_add(1, Ordering::SeqCst) == 0 {
            let _ = self.connected_tx.send(true);
        }
        (id, kick)
    }

    fn end_session(self: &Arc<Self>, id: u64, peer: SocketAddr) {
        let remaining = self.active_sessions.fetch_sub(1, Ordering::SeqCst).saturating_sub(1);
        let was_current = {
            let mut guard = self.active_session.lock().unwrap();
            let matches = guard.as_ref().is_some_and(|s| s.id == id);
            if matches {
                *guard = None;
            }
            matches
        };
        if was_current && remaining == 0 {
            let _ = self.connected_tx.send(false);
            self.invite_notify.notify_one();
            self.status.update(|s| {
                s.connected = false;
                s.transport = None;
                s.transport_generation = s.transport_generation.saturating_add(1);
            });
            crate::gallery::on_session_ended(self);
            if self.phone_said_bye.load(Ordering::SeqCst) {
                // svc 0 cmd 6: the user tapped Disconnect on the phone.
                self.user_disconnected.store(true, Ordering::SeqCst);
                info!(%peer, "phone disconnected on the user's request; not reconnecting");
            } else if self.should_dial_back()
                && !self.suppress_auto_reconnect.swap(false, Ordering::SeqCst)
            {
                self.spawn_auto_reconnect("session dropped");
            }
            // Clear any stale suppression even if a bye left it set.
            self.suppress_auto_reconnect.store(false, Ordering::SeqCst);
        }
    }

    /// Keeps the link up: after an unexpected drop (or at startup) retry Connect — Wi-Fi, then
    /// Bluetooth so it works with the phone app in the background — with backoff, until connected
    /// or the user disconnects. Only one loop runs at a time; see `reconnect::run`.
    pub fn spawn_auto_reconnect(self: &Arc<Self>, reason: &'static str) {
        if self.reconnecting.swap(true, Ordering::SeqCst) {
            return;
        }
        let daemon = self.clone();
        tokio::spawn(async move {
            crate::reconnect::run(daemon.clone(), reason).await;
            daemon.reconnecting.store(false, Ordering::SeqCst);
        });
    }

    /// Something changed that makes a reconnect worth trying now (network up, resume, Bluetooth on):
    /// cut the running loop's backoff short, or start the loop.
    pub fn nudge_reconnect(self: &Arc<Self>, why: &'static str) {
        if !self.should_dial_back() || self.pairing.lock().unwrap().is_empty() {
            return;
        }
        info!("reconnect: {why}; trying now");
        if self.reconnecting.load(Ordering::SeqCst) {
            self.reconnect_nudge.notify_one();
        } else {
            self.spawn_auto_reconnect(why);
        }
    }

    /// Resolves when `nudge_reconnect` asks the running loop to try now.
    pub(crate) async fn reconnect_nudged(&self) {
        self.reconnect_nudge.notified().await
    }

    /// Invite addresses filtered by transport policy (`Usb` = only USB NICs, `Wifi` = only non-USB
    /// LAN IPs, `Auto` = USB IPs first followed by Wi-Fi/LAN IPs).
    pub fn ips_for_transport(&self, transport: Transport) -> Vec<IpAddr> {
        let links = self.usb_links.lock().unwrap().clone();
        let all_ips = self.ips.lock().unwrap().clone();
        let usb_ips: Vec<IpAddr> = links.iter().map(|l| IpAddr::V4(l.local_ip)).collect();
        let is_usb_addr = |ip: &IpAddr| crate::usb::is_usb_ip(*ip, &links);
        let mut out = Vec::new();
        let mut push_uniq = |ip: IpAddr| {
            if !out.contains(&ip) {
                out.push(ip);
            }
        };
        match transport {
            Transport::Usb => {
                for ip in usb_ips {
                    push_uniq(ip);
                }
            }
            Transport::Wifi => {
                for ip in all_ips {
                    if !is_usb_addr(&ip) {
                        push_uniq(ip);
                    }
                }
            }
            Transport::Auto => {
                for ip in usb_ips {
                    push_uniq(ip);
                }
                for ip in all_ips {
                    push_uniq(ip);
                }
            }
        }
        out
    }

    /// Splits current local IPs into `(wifi_ips, usb_ips)` scoped to `transport`.
    pub fn policy_ips(&self, transport: Transport) -> (Vec<IpAddr>, Vec<IpAddr>) {
        let links = self.usb_links.lock().unwrap().clone();
        let all_ips = self.ips.lock().unwrap().clone();
        let mut usb_ips = Vec::new();
        for link in &links {
            let ip = IpAddr::V4(link.local_ip);
            if !usb_ips.contains(&ip) {
                usb_ips.push(ip);
            }
        }
        let mut wifi_ips = Vec::new();
        for ip in all_ips {
            if !crate::usb::is_usb_ip(ip, &links) && !wifi_ips.contains(&ip) {
                wifi_ips.push(ip);
            }
        }
        match transport {
            Transport::Usb => (Vec::new(), usb_ips),
            Transport::Wifi => (wifi_ips, Vec::new()),
            Transport::Auto => (wifi_ips, usb_ips),
        }
    }

    fn new_invite(&self, ttl: Duration) -> Invite {
        let (wifi_ips, usb_ips) = self.policy_ips(Transport::Auto);
        Invite::new(self.ws_port, wifi_ips, ttl).with_usb_ips(usb_ips)
    }

    pub fn usb_links(&self) -> Vec<crate::usb::UsbLink> {
        self.usb_links.lock().unwrap().clone()
    }

    /// Updates detected USB links and status fields; detects fresh plug-in or active-USB unplug.
    pub fn apply_usb_links(&self, links: Vec<crate::usb::UsbLink>) -> UsbChange {
        let prev = {
            let mut guard = self.usb_links.lock().unwrap();
            if *guard == links {
                return UsbChange::default();
            }
            std::mem::replace(&mut *guard, links.clone())
        };
        let now_avail = !links.is_empty();
        // Compare only the USB local IPv4 addresses (what invite `policies` actually carries) so a
        // neighbor/speed refresh doesn't invalidate a QR the user may be scanning right now.
        let prev_addrs: Vec<_> = {
            let mut v: Vec<_> = prev.iter().map(|l| l.local_ip).collect();
            v.sort();
            v.dedup();
            v
        };
        let next_addrs: Vec<_> = {
            let mut v: Vec<_> = links.iter().map(|l| l.local_ip).collect();
            v.sort();
            v.dedup();
            v
        };
        let policy_changed = prev_addrs != next_addrs;
        let plugged_in = links.iter().any(|l| !prev.iter().any(|p| p.local_ip == l.local_ip));
        if links.is_empty() {
            self.phone_usb_mdns.lock().unwrap().clear();
            *self.usb_phone_ip.lock().unwrap() = None;
        } else {
            self.phone_usb_mdns.lock().unwrap().retain(|_, a| crate::usb::is_usb_ip(a.ip(), &links));
            // If a saved "Wi-Fi" endpoint now falls on a detected USB link, move/remove it so it is
            // never dialed as Wi-Fi after the cable is unplugged.
            let mut persisted = self.phone_mdns.lock().unwrap();
            let before = persisted.len();
            persisted.retain(|_, a| !crate::usb::is_usb_ip(a.ip(), &links));
            if persisted.len() != before {
                if let Ok(json) = serde_json::to_vec_pretty(&*persisted) {
                    let _ = crate::identity::write_private(&self.endpoints_path, &json);
                }
            }
            let mut usb_ip = self.usb_phone_ip.lock().unwrap();
            if usb_ip.is_some_and(|ip| !crate::usb::is_usb_ip(ip, &links)) {
                *usb_ip = None;
            }
        }
        let active_usb_lost = {
            let guard = self.active_session.lock().unwrap();
            match guard.as_ref() {
                Some(s) if s.transport == Transport::Usb => match s.local_ip {
                    Some(ip) => !crate::usb::is_usb_ip(ip, &links),
                    None => !now_avail,
                },
                _ => false,
            }
        };
        let best = crate::usb::best_link(&links);
        let iface = best.map(|l| l.iface.clone());
        let pc_addr = best.map(|l| l.local_ip.to_string());
        // Keep the peer IP learned from a real session/advert if it is still on a USB link, rather
        // than letting a periodic scan fall back to a generic subnet candidate and flicker.
        let learned_phone = self.usb_phone_ip.lock().unwrap().filter(|ip| crate::usb::is_usb_ip(*ip, &links));
        let phone_addr = learned_phone
            .map(|ip| ip.to_string())
            .or_else(|| best.and_then(|l| l.candidate_phone_ips().into_iter().next().map(|ip| ip.to_string())));
        let speed = best.and_then(|l| l.speed_mbps);
        self.status.update_if(|s| {
            let diff = s.usb_available != now_avail
                || s.usb_interface != iface
                || s.usb_pc_address != pc_addr
                || s.usb_phone_address != phone_addr
                || s.usb_speed_mbps != speed;
            if diff {
                s.usb_available = now_avail;
                s.usb_interface = iface;
                s.usb_pc_address = pc_addr;
                s.usb_phone_address = phone_addr;
                s.usb_speed_mbps = speed;
            }
            diff
        });
        // A pending QR/invite embeds the policy list, so refresh it when USB addresses change.
        if policy_changed && !self.is_connected() {
            let invalidated = self.invite.lock().unwrap().take().is_some();
            if invalidated {
                self.invite_notify.notify_one();
            }
        }
        UsbChange {
            changed: true,
            plugged_in,
            unplugged_active_usb: active_usb_lost,
        }
    }

    pub fn classify_session_transport(&self, local_ip: Option<IpAddr>, peer_ip: IpAddr) -> Transport {
        let links = self.usb_links.lock().unwrap();
        if crate::usb::is_usb_ip(peer_ip, &links)
            || local_ip.is_some_and(|ip| crate::usb::is_usb_ip(ip, &links))
        {
            Transport::Usb
        } else {
            Transport::Wifi
        }
    }

    /// LAN addresses for invites (USB IPs prioritized first when present).
    pub fn ips(&self) -> Vec<IpAddr> {
        let out = self.ips_for_transport(Transport::Auto);
        if out.is_empty() {
            self.ips.lock().unwrap().clone()
        } else {
            out
        }
    }

    /// Replaces the invite addresses (the PC moved networks); returns whether they changed. A
    /// pending QR invite with the old addresses is dropped so the next one carries the new ones.
    pub fn set_ips(&self, ips: Vec<IpAddr>) -> bool {
        let mut cur = self.ips.lock().unwrap();
        if *cur == ips {
            return false;
        }
        info!(old = ?*cur, new = ?ips, "LAN addresses changed");
        *cur = ips;
        drop(cur);
        if !self.is_connected() {
            *self.invite.lock().unwrap() = None;
            self.invite_notify.notify_one();
        }
        true
    }

    pub fn set_ble_wake(&self, on: bool) {
        self.ble_wake.store(on, Ordering::SeqCst);
    }

    pub fn ble_wake(&self) -> bool {
        self.ble_wake.load(Ordering::SeqCst)
    }

    /// The paired phone's last known LAN address (USB preferred when active).
    pub fn phone_ip(&self) -> Option<IpAddr> {
        self.usb_phone_ip.lock().unwrap().or_else(|| *self.phone_ip.lock().unwrap())
    }

    /// Candidate phone IPs for periodic reachability checks, paired with their transport.
    pub fn phone_ips_to_probe(&self) -> Vec<(Transport, IpAddr)> {
        let mut out = Vec::new();
        let links = self.usb_links.lock().unwrap().clone();
        if let Some(ip) = *self.usb_phone_ip.lock().unwrap() {
            if crate::usb::is_usb_ip(ip, &links) {
                out.push((Transport::Usb, ip));
            }
        }
        for link in &links {
            for candidate in link.candidate_phone_ips() {
                let ip = IpAddr::V4(candidate);
                if !out.iter().any(|(_, existing)| *existing == ip) {
                    out.push((Transport::Usb, ip));
                }
            }
        }
        if let Some(ip) = *self.phone_ip.lock().unwrap() {
            if !out.iter().any(|(_, existing)| *existing == ip) {
                out.push((Transport::Wifi, ip));
            }
        }
        out
    }

    pub fn has_unresolved_usb_neighbor(&self) -> bool {
        self.usb_links.lock().unwrap().iter().any(|l| l.neighbor_ip.is_none())
    }

    /// The folder files sent from the phone are saved into.
    pub fn receive_dir(&self) -> PathBuf {
        self.receive_dir.lock().unwrap().clone()
    }

    /// Changes the receive folder, creating it if needed, saves the choice under the state dir and
    /// publishes it in the status snapshot.
    pub fn set_receive_dir(&self, path: PathBuf) -> Result<PathBuf> {
        if !path.is_absolute() {
            bail!("receive folder must be an absolute path");
        }
        std::fs::create_dir_all(&path).with_context(|| format!("creating {}", path.display()))?;
        if !path.is_dir() {
            bail!("{} is not a folder", path.display());
        }
        *self.receive_dir.lock().unwrap() = path.clone();
        if let Err(e) = std::fs::write(&self.receive_dir_config, path.display().to_string()) {
            warn!("saving the receive folder setting failed: {e}");
        }
        self.status.set_receive_dir(&path);
        info!("receive folder updated");
        Ok(path)
    }

    /// Whether Do Not Disturb is on.
    pub fn dnd(&self) -> bool {
        self.dnd.load(Ordering::SeqCst)
    }

    /// Turns Do Not Disturb on or off: persists it, publishes it in the status and tells a
    /// connected phone (svc 25 `cmd 6`). Also applies while disconnected; the state is sent on the
    /// next session.
    pub fn set_dnd(&self, on: bool) -> bool {
        self.dnd.store(on, Ordering::SeqCst);
        if let Err(e) = std::fs::write(&self.dnd_config, if on { "1\n" } else { "0\n" }) {
            warn!("saving the DND setting failed: {e}");
        }
        self.status.set_dnd(on);
        if self.is_connected() {
            let _ = self.to_phone.send((proto::SERVICE_DEVICE_STATUS, proto::dnd_state_msg(on)));
        }
        info!(dnd = on, "do not disturb updated");
        on
    }

    /// Records where the phone was last seen without letting transient USB IPs overwrite Wi-Fi state.
    pub fn remember_phone_ip(&self, phone: &str, ip: IpAddr) {
        let usb = {
            let mut links = self.usb_links.lock().unwrap();
            let mut matched = false;
            if let IpAddr::V4(v4) = ip {
                for l in links.iter_mut() {
                    if l.local_ip == v4 || l.gateway_ip == Some(v4) || l.neighbor_ip == Some(v4) || l.contains_ip(ip) {
                        matched = true;
                        if l.local_ip != v4 && l.neighbor_ip.is_none() {
                            l.neighbor_ip = Some(v4);
                        }
                        break;
                    }
                }
            } else {
                matched = crate::usb::is_usb_ip(ip, &links);
            }
            matched
        };
        if usb {
            *self.usb_phone_ip.lock().unwrap() = Some(ip);
            let addr = ip.to_string();
            self.status.update_if(|s| {
                if !s.usb_available || s.usb_phone_address.as_deref() == Some(addr.as_str()) {
                    return false;
                }
                s.usb_phone_address = Some(addr);
                true
            });
            let moved = self
                .phone_usb_mdns
                .lock()
                .unwrap()
                .get(phone)
                .filter(|a| a.ip() != ip)
                .map(|a| SocketAddr::new(ip, a.port()));
            if let Some(addr) = moved {
                self.remember_phone_mdns(phone, addr);
            }
            return;
        }
        *self.phone_ip.lock().unwrap() = Some(ip);
        let moved = self.phone_mdns.lock().unwrap().get(phone).filter(|a| a.ip() != ip).map(|a| SocketAddr::new(ip, a.port()));
        if let Some(addr) = moved {
            self.remember_phone_mdns(phone, addr);
        }
    }

    /// Fresh invite + QR for pairing (another) phone; returns the SVG path.
    pub fn new_pairing_qr(&self) -> Result<String> {
        let inv = self.new_invite(self.token_ttl);
        self.show_qr(&inv)?;
        *self.invite.lock().unwrap() = Some(inv);
        self.invite_notify.notify_one();
        let path = self.qr.svg_path.display().to_string();
        self.status.update(|s| {
            s.pairing_qr = Some(path.clone());
        });
        Ok(path)
    }

    /// An explicit Connect (desktop button or the phone dialing in) ends a user Disconnect.
    pub fn clear_phone_close(&self) {
        self.user_disconnected.store(false, Ordering::SeqCst);
    }

    pub fn known_usb_endpoints(&self) -> Vec<(String, SocketAddr)> {
        self.phone_usb_mdns.lock().unwrap().iter().map(|(p, a)| (p.clone(), *a)).collect()
    }

    pub fn known_wifi_endpoints(&self) -> Vec<(String, SocketAddr)> {
        self.phone_mdns.lock().unwrap().iter().map(|(p, a)| (p.clone(), *a)).collect()
    }

    /// Known `/readyfor/mdns` endpoints, ordered USB first then persisted Wi-Fi.
    pub fn known_phone_endpoints(&self) -> Vec<(String, SocketAddr)> {
        let mut out = self.known_usb_endpoints();
        out.extend(self.known_wifi_endpoints());
        out
    }

    pub fn remember_phone_mdns(&self, phone: &str, addr: SocketAddr) {
        let usb = {
            let links = self.usb_links.lock().unwrap();
            crate::usb::is_usb_ip(addr.ip(), &links)
        };
        if usb {
            *self.usb_phone_ip.lock().unwrap() = Some(addr.ip());
            self.phone_usb_mdns.lock().unwrap().insert(phone.to_owned(), addr);
            let display = addr.ip().to_string();
            self.status.update_if(|s| {
                if !s.usb_available || s.usb_phone_address.as_deref() == Some(display.as_str()) {
                    return false;
                }
                s.usb_phone_address = Some(display);
                true
            });
            return;
        }
        *self.phone_ip.lock().unwrap() = Some(addr.ip());
        let mut map = self.phone_mdns.lock().unwrap();
        if map.insert(phone.to_owned(), addr) != Some(addr) {
            if let Ok(json) = serde_json::to_vec_pretty(&*map) {
                let _ = crate::identity::write_private(&self.endpoints_path, &json);
            }
        }
    }

    /// A token valid for at least a minute, for discovery invites (the phone sends it back in its hello).
    pub fn current_token(&self) -> String {
        let mut slot = self.invite.lock().unwrap();
        let fresh = matches!(slot.as_ref(), Some(inv) if inv.expires > Instant::now() + Duration::from_secs(60));
        if !fresh {
            *slot = Some(self.new_invite(self.token_ttl.max(Duration::from_secs(120))));
            self.invite_notify.notify_one();
        }
        slot.as_ref().unwrap().token.clone()
    }

    /// Validates the invite token without consuming it — the token stays usable for its whole TTL,
    /// so the phone's pairing-then-session reconnects within the window all pass.
    fn token_valid(&self, token: &str) -> bool {
        matches!(self.invite.lock().unwrap().as_ref(), Some(inv) if inv.is_valid(token))
    }
}

pub fn tls_acceptor(id: &Identity) -> Result<TlsAcceptor> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])?
        .with_no_client_auth()
        .with_single_cert(vec![id.cert_der.clone()], id.key_der.clone_key())?;
    Ok(TlsAcceptor::from(Arc::new(config)))
}

pub async fn serve(daemon: Arc<Daemon>, listener: TcpListener, acceptor: TlsAcceptor) -> Result<()> {
    loop {
        let (tcp, peer) = listener.accept().await?;
        let daemon = daemon.clone();
        let acceptor = acceptor.clone();
        tokio::spawn(async move {
            if let Err(e) = handle(daemon, acceptor, tcp, peer).await {
                warn!(%peer, "connection closed: {e:#}");
            }
        });
    }
}

async fn handle(daemon: Arc<Daemon>, acceptor: TlsAcceptor, tcp: TcpStream, peer: SocketAddr) -> Result<()> {
    info!(%peer, "TCP connection");
    // The PC address the phone reached us on: helpers offer WebRTC candidates on it only.
    let local_ip_addr = tcp.local_addr().ok().map(|a| a.ip().to_canonical());
    let local_ip = local_ip_addr.map(|ip| ip.to_string());
    // Peek the first bytes (non-destructive, MSG_PEEK) so we can see what protocol the
    // client actually speaks: a TLS record starts 0x16 0x03; "GET " (0x47) is a plaintext
    // WebSocket/HTTP handshake. The phone is sending us non-TLS first bytes.
    {
        let mut buf = [0u8; 32];
        match timeout(Duration::from_secs(3), tcp.peek(&mut buf)).await {
            Ok(Ok(n)) if n > 0 => info!(
                %peer, n,
                hex = %hex::encode(&buf[..n]),
                ascii = %String::from_utf8_lossy(&buf[..n]).escape_default().to_string(),
                "first bytes from client"
            ),
            Ok(Ok(_)) => info!(%peer, "client sent EOF before any data"),
            Ok(Err(e)) => warn!(%peer, "peek error: {e}"),
            Err(_) => info!(%peer, "client sent no data within 3s"),
        }
    }
    let tls = timeout(TLS_HANDSHAKE_TIMEOUT, acceptor.accept(tcp)).await.context("TLS handshake timed out")??;
    {
        let (_, conn) = tls.get_ref();
        info!(
            %peer,
            version = ?conn.protocol_version(),
            suite = ?conn.negotiated_cipher_suite().map(|s| s.suite()),
            sni = ?conn.server_name(),
            "TLS established"
        );
    }

    let mut uri = String::new();
    let ws = tokio_tungstenite::accept_hdr_async(tls, |req: &Request, resp: Response| {
        uri = req.uri().to_string();
        // Go's ServeMux pattern "/readyfor/" matches the whole subtree.
        if req.uri().path().starts_with(CONTROL_PATH) {
            Ok(resp)
        } else {
            let mut err = ErrorResponse::new(Some("not found".into()));
            *err.status_mut() = StatusCode::NOT_FOUND;
            Err(err)
        }
    })
    .await
    .context("WebSocket upgrade")?;
    info!(%peer, %uri, "WebSocket upgraded");
    let path = uri.split('?').next();
    let peer_ip = peer.ip().to_canonical();
    daemon.ensure_usb_links_for(local_ip_addr, peer_ip).await;
    if path == Some(discovery::MDNS_PATH) {
        return discovery::serve(daemon, ws, peer).await;
    }
    if path == Some(discovery::USB_RDP_PATH) {
        return discovery::serve_usb_rdp(daemon, ws, peer).await;
    }

    let mut log = SessionLog::create(&daemon.session_dir, peer)?;
    let (mut tx, mut rx) = ws.split();

    let first = timeout(FIRST_MESSAGE_TIMEOUT, rx.next()).await.context("no first message within 40 s")?;
    let text = match first {
        Some(Ok(Message::Text(t))) => t.to_string(),
        other => bail!("expected a text frame first, got {other:?}"),
    };
    log.record("in", &text);
    let hello_msg: WsMsg = serde_json::from_str(&text).context("first frame is not a WsMsg")?;
    if hello_msg.service_id != SERVICE_MANAGER {
        bail!("first frame is for serviceId {}, expected 0", hello_msg.service_id);
    }
    let data = hello_msg.data.unwrap_or(Value::Null);
    let hello = Hello::parse(&data);
    info!(
        %peer,
        phone = %hello_msg.device_id,
        name = ?hello.device_name,
        cmd = ?hello.cmd,
        paired = ?hello.paired,
        "handshake received"
    );

    // Stable identity: the phone's realDeviceId (the envelope deviceId is a per-connection nonce).
    let stable_id = hello.real_device_id.unwrap_or(hello_msg.device_id.as_str()).to_owned();
    let already_paired = daemon.pairing.lock().unwrap().get(&stable_id).is_some();
    let token_ok = daemon.token_valid(hello.token.unwrap_or_default());
    // Accept a fresh pair (valid invite token) OR a reconnect from a device we've already paired.
    if !token_ok && !already_paired {
        warn!(%peer, phone = %stable_id, "no valid invite token and not a known device; dropping");
        return Ok(());
    }

    let record = daemon
        .pairing
        .lock()
        .unwrap()
        .pair(&stable_id, hello.device_name, hello.real_device_id)?;
    info!(%peer, phone = %stable_id, reconnect = already_paired, token_ok, "accepted");
    let id = &daemon.identity;
    let sku = identity::product_name();
    // Shaped like the genuine Windows reply (logged by the phone in a real pair). The `device` must
    // carry the full version info: on connect the phone re-runs getVersionMatchType against it, and
    // a missing (null) verName makes it crash with an NPE. `serviceVersions`/`caps` decide which
    // services the phone brings up for this PC.
    let reply = json!({
        "ver": 3,
        "cmd": 0,
        "token": "OK",
        "paired": 1,
        "connType": 1,
        "device": {
            "deviceId": id.device_id,
            "realDeviceId": id.real_device_id,
            "deviceName": id.device_name,
            "os": 6,
            "type": 4,
            "scType": 2,
            "verCode": invite::VER_CODE,
            "verName": invite::VER_NAME,
            "appVer": invite::VER_NAME,
            "minVerCode": { "1": 7000000, "2": 700000000, "3": 7000000, "4": 7000000 },
            "sn": id.serial_number(),
            "Sku": sku,
            "sku": sku,
            "cap": 0,
            "caps": proto::service_caps(),
            "serviceVersions": proto::service_versions(),
            "key": record.key,
            "isPaired": true,
        },
        "serviceVersions": proto::service_versions(),
    });
    let out = serde_json::to_string(&WsMsg::outgoing(&id.device_id, SERVICE_MANAGER, reply))?;
    tx.send(Message::text(out.clone())).await?;
    log.record("out", &out);
    info!(%peer, phone = %hello_msg.device_id, "phone verified; session log: {}", log.describe());
    // The phone only draws a feature tile when the service is also in this svc 25 `cap` map.
    let status = daemon.device_status();
    let out = serde_json::to_string(&WsMsg::outgoing(&id.device_id, proto::SERVICE_DEVICE_STATUS, status))?;
    tx.send(Message::text(out.clone())).await?;
    log.record("out", &out);
    // Restore this PC's DND state on the phone; the setting persists there between sessions.
    let dnd = proto::dnd_state_msg(daemon.dnd());
    let out = serde_json::to_string(&WsMsg::outgoing(&id.device_id, proto::SERVICE_DEVICE_STATUS, dnd))?;
    tx.send(Message::text(out.clone())).await?;
    log.record("out", &out);

    let session_transport = daemon.classify_session_transport(local_ip_addr, peer_ip);
    daemon.remember_phone_ip(&stable_id, peer_ip);
    let (session_id, session_kick) = daemon.begin_session(session_transport, local_ip_addr);
    let name = hello.device_name.map(str::to_owned);
    daemon.status.update(|s| {
        s.connected = true;
        s.paired = true;
        s.name = name.or(s.name.take());
        s.pc_address = local_ip.or(s.pc_address.take());
        s.phone_address = Some(peer_ip.to_string());
        s.transport = Some(session_transport.as_str().to_owned());
        s.transport_generation = s.transport_generation.saturating_add(1);
    });
    // A verified session (phone- or desktop-initiated) means the user wants to be connected.
    daemon.clear_phone_close();
    daemon.phone_said_bye.store(false, Ordering::SeqCst);
    let result = session_loop(&mut tx, &mut rx, &mut log, peer, &daemon, &stable_id, session_kick).await;
    daemon.end_session(session_id, peer);
    result
}

async fn session_loop<S, R>(
    tx: &mut S,
    rx: &mut R,
    log: &mut SessionLog,
    peer: SocketAddr,
    daemon: &Arc<Daemon>,
    phone_id: &str,
    session_kick: Arc<tokio::sync::Notify>,
) -> Result<()>
where
    S: futures_util::Sink<Message, Error = tokio_tungstenite::tungstenite::Error> + Unpin,
    R: futures_util::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    let device_id = daemon.identity.device_id.as_str();
    let clipboard = &*daemon.clipboard;
    let mut ping = tokio::time::interval(PING_INTERVAL);
    ping.tick().await;
    let mut clip = clipboard::Session::default();
    let mut local_clips = clipboard.subscribe();
    let mut to_phone = daemon.to_phone.subscribe();
    crate::gallery::on_session_started(daemon.clone());
    // Enable Messages for a new PC and keep the local SMS cache fresh; this is also what makes
    // the phone push `cmd 7` for incoming SMS so the daemon can raise notifications from them.
    crate::sms::request_sync(daemon);
    // If the phone doesn't start the key exchange itself (it still believes it's paired, e.g. after
    // the user removed our tile), send EXCHANGE_KEY unprompted: the phone's handler is
    // insert-or-update, so this re-creates the tile and is harmless when it already exists.
    let key_exchange_deadline = tokio::time::sleep(Duration::from_secs(2));
    tokio::pin!(key_exchange_deadline);
    let mut key_exchanged = false;
    let mut last_heard = Instant::now();
    let mut pong_seen = false;
    loop {
        tokio::select! {
            msg = rx.next() => match heard(&mut last_heard, msg) {
                Some(Ok(Message::Text(t))) => {
                    log.record("in", &t);
                    info!(%peer, "{}", summarize(&t));
                    if let Ok(msg) = serde_json::from_str::<WsMsg>(&t) {
                        if msg.service_id == SERVICE_MANAGER && msg.data.as_ref().and_then(|d| d.get("cmd")).and_then(Value::as_i64) == Some(6) {
                            daemon.phone_said_bye.store(true, Ordering::SeqCst);
                        }
                        if let Some(d) = msg.data.as_ref() {
                            // DND stops notifications at the phone, but also drop any that arrive
                            // in a race (and removals still clean up banners already on screen).
                            if daemon.dnd()
                                && matches!(msg.service_id, notifications::SERVICE_NOTIFY | notifications::SERVICE_NOTIFY_WIDGET)
                                && d.get("event").and_then(Value::as_i64) != Some(2)
                            {
                                continue;
                            }
                            let _ = daemon.from_phone.send((msg.service_id, d.clone()));
                            daemon.status.apply(msg.service_id, d);
                            if msg.service_id == crate::app_icons::SERVICE_APP_LIST {
                                crate::app_icons::on_app_list(peer.ip().to_canonical(), d);
                            }
                            if msg.service_id == crate::gallery::SERVICE_FILE_STATION {
                                crate::gallery::on_frame(daemon, d);
                            }
                            if msg.service_id == crate::file_transfer::SERVICE_FILE_EX {
                                crate::file_transfer::on_service2(
                                    daemon.clone(),
                                    peer.ip().to_canonical(),
                                    d,
                                    &mut clip,
                                );
                            }
                            if matches!(msg.service_id, notifications::SERVICE_NOTIFY | notifications::SERVICE_NOTIFY_WIDGET) {
                                if let Some(n) = daemon.notifier.get() {
                                    n.handle(msg.service_id, d).await;
                                }
                                continue;
                            }
                        }
                        let resp = match (msg.service_id, msg.data.as_ref()) {
                            (SERVICE_MANAGER, Some(d)) if d.get("cmd").and_then(Value::as_i64) == Some(1) => {
                                key_exchanged = true;
                                exchange_key(daemon, phone_id, d, true).map(|d| WsMsg::outgoing(device_id, SERVICE_MANAGER, d))
                            }
                            (clipboard::SERVICE_CLIPBOARD, Some(d)) => clip
                                .handle(d, clipboard)
                                .map(|d| WsMsg::outgoing(device_id, clipboard::SERVICE_CLIPBOARD, d)),
                            _ => respond(&msg, device_id),
                        };
                        if let Some(resp) = resp {
                            send(tx, log, peer, &resp).await?;
                        }
                    }
                }
                Some(Ok(Message::Binary(b))) => {
                    log.record("in-binary-len", &b.len().to_string());
                    info!(%peer, len = b.len(), "binary frame");
                }
                Some(Ok(Message::Close(frame))) => {
                    info!(%peer, ?frame, "phone closed the WebSocket");
                    return Ok(());
                }
                Some(Ok(Message::Pong(_))) if !pong_seen => {
                    pong_seen = true;
                    info!(%peer, "phone answers WebSocket pings; dead-link detection active");
                }
                Some(Ok(_)) => {}
                Some(Err(e)) => return Err(e.into()),
                None => return Ok(()),
            },
            local = local_clips.recv() => match local {
                Ok(c) => {
                    if let Some(d) = clip.outgoing(&c) {
                        send(tx, log, peer, &WsMsg::outgoing(device_id, clipboard::SERVICE_CLIPBOARD, d)).await?;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(n)) => warn!(%peer, n, "clipboard: skipped local copies"),
                Err(broadcast::error::RecvError::Closed) => unreachable!("the daemon's LocalClipboard outlives sessions"),
            },
            _ = &mut key_exchange_deadline, if !key_exchanged => {
                key_exchanged = true;
                info!(%peer, "phone didn't start the key exchange; sending ours unprompted");
                if let Some(d) = exchange_key(daemon, phone_id, &Value::Null, false) {
                    send(tx, log, peer, &WsMsg::outgoing(device_id, SERVICE_MANAGER, d)).await?;
                }
            }
            cmd = to_phone.recv() => {
                if let Ok((service_id, data)) = cmd {
                    send(tx, log, peer, &WsMsg::outgoing(device_id, service_id, data)).await?;
                }
            }
            _ = session_kick.notified() => {
                info!(%peer, "closing control session");
                let _ = tx.send(Message::Close(None)).await;
                return Ok(());
            }
            _ = ping.tick() => {
                let silent = last_heard.elapsed();
                if silent > PEER_SILENCE_LIMIT {
                    bail!("nothing from the phone for {} s (left Wi-Fi, or this PC slept); dropping the dead link", silent.as_secs());
                }
                match tokio::time::timeout(WS_SEND_TIMEOUT, tx.send(Message::Ping(Vec::new().into()))).await {
                    Ok(res) => res?,
                    Err(_) => {
                        bail!("the phone stopped even reading pings (send timeout)");
                    }
                }
            }
        }
    }
}

/// Notes when the phone last sent anything (pongs included), for dead-link detection.
fn heard<T>(at: &mut Instant, msg: T) -> T {
    *at = Instant::now();
    msg
}

async fn send<S>(tx: &mut S, log: &mut SessionLog, peer: SocketAddr, msg: &WsMsg) -> Result<()>
where
    S: futures_util::Sink<Message, Error = tokio_tungstenite::tungstenite::Error> + Unpin,
{
    let out = serde_json::to_string(msg)?;
    match tokio::time::timeout(WS_SEND_TIMEOUT, tx.send(Message::text(out.clone()))).await {
        Ok(res) => res?,
        Err(_) => {
            warn!(%peer, "the phone stopped reading our WebSocket (send stalled past 5 s); dropping the connection");
            bail!("phone stopped reading our frames (send timeout)");
        }
    }
    log.record("out", &out);
    let data = msg.data.as_ref();
    let cmd = data.and_then(|d| d.get("cmd").or_else(|| d.get("msgId"))).map(ToString::to_string).unwrap_or_default();
    info!(%peer, "-> svc {} cmd {}", msg.service_id, cmd);
    Ok(())
}

/// The PC's half of the key exchange. Right after the verify reply the phone sends svc 0
/// `cmd:1` with its own key; it commits the pair — `paired_device` row, PC shown in its device
/// list, EXCHANGE_KEY → handleDevicePaired in logcat — only when it receives the PC's `cmd:1`
/// with a key. Without it PairServiceHelper gives up ~7 s later (`handleFailure code:1`).
/// Spec: `evidence-2026-10-20/pairing-commit-spec.md`.
fn exchange_key(daemon: &Daemon, phone_id: &str, data: &Value, first_pair: bool) -> Option<Value> {
    let mut pairing = daemon.pairing.lock().unwrap();
    let key = pairing.get(phone_id)?.key.clone();
    if let Some(phone_key) = data.pointer("/device/key").and_then(Value::as_str) {
        if let Err(e) = pairing.save_phone_key(phone_id, phone_key) {
            warn!("saving the phone's key: {e:#}");
        }
    }
    drop(pairing);
    info!(phone = %phone_id, "key exchange: sending our key");
    if first_pair {
        schedule_post_pair_dial(daemon, phone_id);
    }
    let id = &daemon.identity;
    // `device.deviceId` is the id the phone files the pair under (`paired_device.deviceId`); the
    // genuine PC sends its realDeviceId here (handleDevicePaired logs it), unlike the verify reply.
    Some(json!({
        "ver": 3,
        "cmd": 1,
        "paired": 1,
        "device": {
            "deviceId": id.real_device_id,
            "realDeviceId": id.real_device_id,
            "deviceName": id.device_name,
            "key": key,
            "sn": id.serial_number(),
            "cap": 0,
            "os": 6,
            "type": 4,
            "i3": 1,
            "verCode": invite::VER_CODE,
            "verName": invite::VER_NAME,
        },
    }))
}

/// The genuine PC makes the phone reconnect ~5 s after a first pair: the phone shows a brand-new
/// tile offline until its next connection. Dial the phone's `/readyfor/mdns` if we know it.
fn schedule_post_pair_dial(daemon: &Daemon, phone_id: &str) {
    let addr = daemon
        .phone_usb_mdns
        .lock()
        .unwrap()
        .get(phone_id)
        .copied()
        .or_else(|| daemon.phone_mdns.lock().unwrap().get(phone_id).copied());
    let Some(addr) = addr else {
        info!(phone = %phone_id, "no /readyfor/mdns endpoint known for the phone; tile refresh waits for the next connection");
        return;
    };
    let (id, key, token, wifi_ips, usb_ips) = {
        let key = daemon.pairing.lock().unwrap().get(phone_id).map(|p| p.key.clone());
        let links = daemon.usb_links();
        let transport = if crate::usb::is_usb_ip(addr.ip(), &links) { Transport::Usb } else { Transport::Wifi };
        let (wifi_ips, usb_ips) = daemon.policy_ips(transport);
        (daemon.identity.device_id.clone(), key, daemon.current_token(), wifi_ips, usb_ips)
    };
    let Some(key) = key else { return };
    let invite = discovery::invite_json_for(&daemon.identity, &token, &wifi_ips, &usb_ips, daemon.ws_port).to_string();
    let phone = phone_id.to_owned();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(5)).await;
        if let Err(e) = discovery::push_invite(addr, &id, &key, &invite).await {
            warn!(%addr, %phone, "post-pair dial-back failed: {e:#}");
        }
    });
}

/// Minimal service responses to keep the session alive after the handshake. The phone sends a few
/// request-type messages right after pairing and closes if the PC stays silent. We don't run the
/// services yet, so we just acknowledge: reply on the same service id, echoing the request's msgId
/// and marking `reply:1`. This is empirical — enough to hold the connection, not a real service.
fn respond(msg: &WsMsg, device_id: &str) -> Option<WsMsg> {
    let data = msg.data.as_ref()?;
    let cmd = data.get("cmd").and_then(Value::as_i64);
    let reply = |mut d: Value| -> Option<WsMsg> {
        if let Value::Object(ref mut m) = d {
            m.insert("reply".into(), json!(1));
        }
        Some(WsMsg {
            device_id: device_id.to_owned(),
            src_service_id: msg.service_id,
            service_id: msg.service_id,
            msg_id: msg.msg_id, // echo for request/response correlation
            data: Some(d),
            ver: None,
            sender_id: None,
        })
    };
    match (msg.service_id, cmd) {
        (1, Some(31)) => reply(data.clone()),  // RDP/mirror state query
        (16, Some(14)) => reply(data.clone()), // input-mode query
        _ => None,
    }
}

/// One console line per inbound frame: service id plus whichever command field the
/// payload uses (`cmd` for most services, `msgId` inside clipboard data).
fn summarize(text: &str) -> String {
    let Ok(msg) = serde_json::from_str::<WsMsg>(text) else {
        return format!("unparsed frame ({} bytes)", text.len());
    };
    let data = msg.data.as_ref();
    let field = |k: &str| data.and_then(|d| d.get(k)).map(|v| v.to_string()).unwrap_or_else(|| "-".into());
    format!(
        "<- svc {} (src {}) cmd {} data.msgId {} ({} bytes)",
        msg.service_id,
        msg.src_service_id,
        field("cmd"),
        field("msgId"),
        text.len()
    )
}

static SESSION_LOGS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Turns on per-session frame logs (`--session-log`). Off by default: they are a protocol
/// debugging aid, not something every user should accumulate.
pub fn enable_session_logs() {
    SESSION_LOGS.store(true, Ordering::Relaxed);
}

/// JSONL record of every frame in one session (redacted, see `redact`), for working out command
/// numbers. Only written with `--session-log`; lives in the private (0700) state dir.
struct SessionLog {
    path: Option<PathBuf>,
    file: Option<File>,
}

impl SessionLog {
    fn create(dir: &Path, peer: SocketAddr) -> Result<Self> {
        use std::os::unix::fs::OpenOptionsExt;
        if !SESSION_LOGS.load(Ordering::Relaxed) {
            return Ok(Self { path: None, file: None });
        }
        crate::identity::create_private_dir(dir)?;
        let path = dir.join(format!("{}-{}.jsonl", unix_ms(), peer.ip()));
        let file = OpenOptions::new().create(true).append(true).mode(0o600).open(&path)?;
        Ok(Self { path: Some(path), file: Some(file) })
    }

    fn describe(&self) -> String {
        self.path.as_ref().map_or_else(|| "off (enable with --session-log)".to_owned(), |p| p.display().to_string())
    }

    fn record(&mut self, dir: &str, text: &str) {
        let Some(file) = self.file.as_mut() else { return };
        let mut body = serde_json::from_str::<Value>(text).unwrap_or_else(|_| Value::String(text.to_owned()));
        redact(&mut body);
        let line = json!({ "ts_ms": unix_ms(), "dir": dir, "frame": body });
        if let Err(e) = writeln!(file, "{line}") {
            warn!("writing session log: {e}");
        }
    }
}

/// Field names whose string values never reach the session log (pairing keys in the verify
/// reply and EXCHANGE_KEY, QR tokens, the hotspot passphrase, …).
const SECRET_FIELDS: [&str; 7] = ["key", "token", "pwd", "password", "passwd", "secret", "psk"];

/// Keeps secrets and personal content out of the on-disk session log: secret fields anywhere,
/// notification and SMS contents, clipboard text, and the wallpaper.
fn redact(frame: &mut Value) {
    let svc = frame.get("serviceId").and_then(Value::as_i64);
    let src = frame.get("srcServiceId").and_then(Value::as_i64);
    let Some(data) = frame.get_mut("data").and_then(Value::as_object_mut) else { return };
    let sms = |s: Option<i64>| matches!(s, Some(100 | 204 | 205 | 206));
    let file_ex = |s: Option<i64>| s == Some(crate::file_transfer::SERVICE_FILE_EX);
    match svc {
        Some(notifications::SERVICE_NOTIFY | notifications::SERVICE_NOTIFY_WIDGET) => {
            data.remove("data");
            data.remove("actions");
            data.insert("redacted".into(), json!(true));
        }
        _ if sms(svc) || sms(src) => {
            data.retain(|k, _| k == "cmd" || k == "ver" || k == "pId");
            data.insert("redacted".into(), json!(true));
        }
        Some(crate::clipboard::SERVICE_CLIPBOARD) => {
            redact_where(data, &|k| matches!(k, "text" | "name" | "path" | "storage"));
        }
        _ if file_ex(svc) || file_ex(src) => {
            redact_where(data, &|k| {
                matches!(k, "fingerprint" | "text" | "filePath" | "path" | "name")
            });
        }
        Some(25) => {
            if let Some(w) = data.get_mut("wallpaper") {
                *w = json!(format!("<{} bytes>", w.as_str().map_or(0, str::len)));
            }
        }
        Some(crate::gallery::SERVICE_FILE_STATION) => {
            // The handshake travels as a JSON string inside `data`; scrub peer identity and
            // endpoints without losing the command/type for protocol debugging.
            if let Some(Value::String(inner)) = data.get("data").cloned()
                && let Ok(mut parsed) = serde_json::from_str::<Value>(&inner)
            {
                if let Value::Object(ref mut m) = parsed {
                    m.retain(|k, _| !matches!(k.as_str(), "fp" | "fp2" | "deviceId" | "ip"));
                }
                data.insert("data".into(), Value::String(parsed.to_string()));
            }
            redact_where(data, &|k| matches!(k, "fp" | "fp2" | "deviceId" | "ip"));
        }
        _ => {}
    }
    redact_where(data, &|k| SECRET_FIELDS.contains(&k.to_ascii_lowercase().as_str()));
}

/// Replaces every string value (at any depth) whose field name matches with a length marker.
fn redact_where(map: &mut serde_json::Map<String, Value>, matches: &dyn Fn(&str) -> bool) {
    for (k, v) in map.iter_mut() {
        match v {
            Value::String(s) if matches(k) => *v = json!(format!("<redacted {} chars>", s.chars().count())),
            Value::Object(inner) => redact_where(inner, matches),
            Value::Array(items) => {
                for item in items.iter_mut() {
                    if let Value::Object(inner) = item {
                        redact_where(inner, matches);
                    }
                }
            }
            _ => {}
        }
    }
}

fn unix_ms() -> u128 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0)
}

/// This PC's battery percentage for the phone's device page (100 on machines without a battery).
fn pc_battery() -> i64 {
    let v = crate::platform::battery_percent();
    if v < 0 { 100 } else { v }
}

#[cfg(test)]
mod redact_tests {
    use super::*;

    #[test]
    fn session_log_drops_keys_tokens_passwords_and_personal_text() {
        let mut verify = json!({ "serviceId": 0, "data": { "token": "OK", "device": { "key": "AAAA", "deviceName": "PC" } } });
        redact(&mut verify);
        assert_eq!(verify["data"]["device"]["key"], "<redacted 4 chars>");
        assert_eq!(verify["data"]["token"], "<redacted 2 chars>");
        assert_eq!(verify["data"]["device"]["deviceName"], "PC");

        let mut hotspot = json!({ "serviceId": 13, "data": { "cmd": 1, "ssid": "x", "pwd": "secret123" } });
        redact(&mut hotspot);
        assert_eq!(hotspot["data"]["pwd"], "<redacted 9 chars>");

        let mut clip = json!({ "serviceId": 9, "data": { "cmd": 3, "data": { "clipId": 1, "text": "hello" } } });
        redact(&mut clip);
        assert_eq!(clip["data"]["data"]["text"], "<redacted 5 chars>");

        let mut sms = json!({ "serviceId": 100, "srcServiceId": 204, "data": { "cmd": 29, "data": [{ "body": "otp" }] } });
        redact(&mut sms);
        assert_eq!(sms["data"], json!({ "cmd": 29, "redacted": true }));

        let mut files = json!({
            "serviceId": 2,
            "data": { "requestId": "5", "port": 50000, "fingerprint": "abcd", "token": "tok",
                      "filePath": "/secret/a.txt", "text": "hello" }
        });
        redact(&mut files);
        assert_eq!(files["data"]["fingerprint"], "<redacted 4 chars>");
        assert_eq!(files["data"]["token"], "<redacted 3 chars>");
        assert_eq!(files["data"]["filePath"], "<redacted 13 chars>");
        assert_eq!(files["data"]["text"], "<redacted 5 chars>");
        assert_eq!(files["data"]["port"], 50000);

        let mut clip_files = json!({
            "serviceId": 9,
            "data": { "msgId": 3, "data": { "clipId": 4, "storage": "/storage/emulated/0",
                       "filelist": [{ "name": "a.jpg", "path": "/storage/emulated/0/a.jpg", "size": 3 }] } }
        });
        redact(&mut clip_files);
        assert_eq!(clip_files["data"]["data"]["storage"], "<redacted 19 chars>");
        assert_eq!(clip_files["data"]["data"]["filelist"][0]["name"], "<redacted 5 chars>");
        assert_eq!(clip_files["data"]["data"]["filelist"][0]["path"], "<redacted 25 chars>");
    }
}

#[cfg(test)]
mod usb_failover_tests {
    use super::*;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            let p = std::env::temp_dir().join(format!("sc-daemon-test-{tag}-{}-{}", std::process::id(), unix_ms()));
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn make_test_daemon(dir: &Path) -> Daemon {
        let id = Identity::load_or_create(dir, Some("TestPC".into())).unwrap();
        let pairing = PairingStore::load(dir).unwrap();
        Daemon::new(
            id,
            pairing,
            11000,
            vec!["10.60.248.150".parse().unwrap()],
            Duration::from_secs(60),
            QrOutput { invert: false, svg_path: dir.join("qr.svg") },
            dir.join("sessions"),
            None,
        )
    }

    #[test]
    fn remember_phone_ip_populates_usb_phone_address_when_neighbor_was_unknown() {
        let tmp = TempDir::new("usb-neighbor-race");
        let daemon = make_test_daemon(&tmp.0);
        let usb_link = crate::usb::UsbLink {
            iface: "enp4s0f3u2".into(),
            local_ip: std::net::Ipv4Addr::new(192, 168, 201, 219),
            prefix_len: 24,
            gateway_ip: None,
            neighbor_ip: None,
            driver: Some("cdc_ncm".into()),
            vendor_id: Some(crate::usb::VID_MOTOROLA),
            speed_mbps: Some(480),
            carrier: true,
        };
        let change = daemon.apply_usb_links(vec![usb_link]);
        assert!(change.plugged_in);
        assert!(daemon.has_unresolved_usb_neighbor());
        let before: Value = serde_json::from_str(&daemon.status.snapshot()).unwrap();
        assert_eq!(before["usbAvailable"], true);
        assert_eq!(before["usbPcAddress"], "192.168.201.219");
        assert!(before["usbPhoneAddress"].is_null());

        daemon.remember_phone_ip("phone-1", "192.168.201.38".parse().unwrap());
        assert!(!daemon.has_unresolved_usb_neighbor());
        let after: Value = serde_json::from_str(&daemon.status.snapshot()).unwrap();
        assert_eq!(after["usbPhoneAddress"], "192.168.201.38");
    }

    #[test]
    fn stale_usb_endpoints_are_dropped_on_load_and_usb_link_refresh() {
        let tmp = TempDir::new("stale-usb-endpoints");
        let id = Identity::load_or_create(&tmp.0, Some("TestPC".into())).unwrap();
        let pairing = PairingStore::load(&tmp.0).unwrap();
        let path = tmp.0.join("phone-endpoints.json");
        let wifi_addr: SocketAddr = "10.60.248.83:11234".parse().unwrap();
        let stale_usb: SocketAddr = "192.168.201.65:11234".parse().unwrap();
        let saved = std::collections::HashMap::from([
            ("phone-1".to_string(), wifi_addr),
            ("phone-2".to_string(), stale_usb),
        ]);
        std::fs::write(&path, serde_json::to_vec_pretty(&saved).unwrap()).unwrap();
        let daemon = Daemon::new(
            id,
            pairing,
            11000,
            vec!["10.60.248.150".parse().unwrap()],
            Duration::from_secs(60),
            QrOutput { invert: false, svg_path: tmp.0.join("qr.svg") },
            tmp.0.join("sessions"),
            None,
        );
        assert_eq!(daemon.known_wifi_endpoints(), vec![("phone-1".into(), wifi_addr)]);
        let persisted: std::collections::HashMap<String, SocketAddr> =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(persisted.len(), 1);
        assert!(!persisted.contains_key("phone-2"));

        // A saved endpoint that later falls on a freshly detected USB link is also removed.
        let other_usb: SocketAddr = "192.168.50.9:11234".parse().unwrap();
        daemon.remember_phone_mdns("phone-3", other_usb);
        let link = crate::usb::UsbLink {
            iface: "feth0".into(),
            local_ip: std::net::Ipv4Addr::new(192, 168, 50, 2),
            prefix_len: 24,
            gateway_ip: None,
            neighbor_ip: None,
            driver: Some("feth (userspace RNDIS)".into()),
            vendor_id: None,
            speed_mbps: None,
            carrier: true,
        };
        daemon.apply_usb_links(vec![link]);
        assert!(!daemon.known_wifi_endpoints().iter().any(|(p, _)| p == "phone-3"));
        let persisted: std::collections::HashMap<String, SocketAddr> =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert!(!persisted.contains_key("phone-3"));
        assert!(persisted.contains_key("phone-1"));
    }

    #[test]
    fn usb_endpoints_never_overwrite_persisted_wifi_endpoints() {
        let tmp = TempDir::new("endpoints");
        let daemon = make_test_daemon(&tmp.0);
        let usb_link = crate::usb::UsbLink {
            iface: "enp4s0f3u2".into(),
            local_ip: std::net::Ipv4Addr::new(192, 168, 201, 162),
            prefix_len: 24,
            gateway_ip: None,
            neighbor_ip: Some(std::net::Ipv4Addr::new(192, 168, 201, 161)),
            driver: Some("cdc_ncm".into()),
            vendor_id: Some(crate::usb::VID_MOTOROLA),
            speed_mbps: Some(480),
            carrier: true,
        };
        let wifi_addr: SocketAddr = "10.60.248.83:11234".parse().unwrap();
        let usb_addr: SocketAddr = "192.168.201.161:11234".parse().unwrap();

        daemon.remember_phone_mdns("phone-1", wifi_addr);
        let change = daemon.apply_usb_links(vec![usb_link]);
        assert!(change.plugged_in);
        daemon.remember_phone_mdns("phone-1", usb_addr);

        // In-memory lookup prefers USB first, while disk preserves Wi-Fi only.
        assert_eq!(daemon.known_usb_endpoints(), vec![("phone-1".into(), usb_addr)]);
        assert_eq!(daemon.known_wifi_endpoints(), vec![("phone-1".into(), wifi_addr)]);
        assert_eq!(
            daemon.known_phone_endpoints(),
            vec![("phone-1".into(), usb_addr), ("phone-1".into(), wifi_addr)]
        );
        let persisted: HashMap<String, SocketAddr> =
            serde_json::from_slice(&std::fs::read(tmp.0.join("phone-endpoints.json")).unwrap()).unwrap();
        assert_eq!(persisted.get("phone-1"), Some(&wifi_addr));

        // Unplugging USB clears transient USB endpoint without disturbing persisted Wi-Fi.
        let drop_change = daemon.apply_usb_links(Vec::new());
        assert!(drop_change.changed);
        assert!(daemon.known_usb_endpoints().is_empty());
        assert_eq!(daemon.known_wifi_endpoints(), vec![("phone-1".into(), wifi_addr)]);
    }

    #[test]
    fn ips_for_transport_separates_and_prioritizes_usb() {
        let tmp = TempDir::new("ips");
        let daemon = make_test_daemon(&tmp.0);
        let usb_link = crate::usb::UsbLink {
            iface: "usb0".into(),
            local_ip: std::net::Ipv4Addr::new(192, 168, 201, 162),
            prefix_len: 24,
            gateway_ip: None,
            neighbor_ip: None,
            driver: Some("cdc_ncm".into()),
            vendor_id: Some(crate::usb::VID_MOTOROLA),
            speed_mbps: Some(5000),
            carrier: true,
        };
        daemon.apply_usb_links(vec![usb_link]);
        assert_eq!(
            daemon.ips_for_transport(Transport::Usb),
            vec!["192.168.201.162".parse::<IpAddr>().unwrap()]
        );
        assert_eq!(
            daemon.ips_for_transport(Transport::Wifi),
            vec!["10.60.248.150".parse::<IpAddr>().unwrap()]
        );
        assert_eq!(
            daemon.ips_for_transport(Transport::Auto),
            vec![
                "192.168.201.162".parse::<IpAddr>().unwrap(),
                "10.60.248.150".parse::<IpAddr>().unwrap(),
            ]
        );
        let status: Value = serde_json::from_str(&daemon.status.snapshot()).unwrap();
        assert_eq!(status["usbAvailable"], true);
        assert_eq!(status["usbInterface"], "usb0");
        assert_eq!(status["usbPcAddress"], "192.168.201.162");
        assert_eq!(status["usbPhoneAddress"], "192.168.201.161");
        assert_eq!(status["usbSpeedMbps"], 5000);
    }

    #[test]
    fn learned_usb_phone_address_survives_periodic_link_refresh() {
        let tmp = TempDir::new("usb-learned-neighbor");
        let daemon = make_test_daemon(&tmp.0);
        let link = |neighbor, speed| crate::usb::UsbLink {
            iface: "en7".into(),
            local_ip: std::net::Ipv4Addr::new(192, 168, 201, 219),
            prefix_len: 24,
            gateway_ip: None,
            neighbor_ip: neighbor,
            driver: Some("AppleUSBNCM".into()),
            vendor_id: Some(crate::usb::VID_MOTOROLA),
            speed_mbps: Some(speed),
            carrier: true,
        };
        daemon.apply_usb_links(vec![link(None, 480)]);
        daemon.remember_phone_ip("phone-1", "192.168.201.65".parse().unwrap());
        let status: Value = serde_json::from_str(&daemon.status.snapshot()).unwrap();
        assert_eq!(status["usbPhoneAddress"], "192.168.201.65");

        // A periodic scan that still has no ARP neighbor must not flicker back to .161.
        let changed = daemon.apply_usb_links(vec![link(None, 1000)]);
        assert!(changed.changed);
        let status: Value = serde_json::from_str(&daemon.status.snapshot()).unwrap();
        assert_eq!(status["usbPhoneAddress"], "192.168.201.65");
        assert_eq!(status["usbSpeedMbps"], 1000);
    }

    #[tokio::test]
    async fn manual_switch_drop_does_not_spawn_competing_reconnect() {
        let tmp = TempDir::new("manual-switch");
        let daemon = Arc::new(make_test_daemon(&tmp.0));
        let (id, _kick) = daemon.begin_session(Transport::Wifi, Some("10.60.248.150".parse().unwrap()));
        assert!(daemon.drop_active_for_manual_switch());
        daemon.end_session(id, "10.60.248.150:1234".parse().unwrap());
        assert!(!daemon.reconnecting.load(Ordering::SeqCst));

        // A normal unplug drop still auto-reconnects.
        let (id, _kick) = daemon.begin_session(Transport::Usb, Some("192.168.201.162".parse().unwrap()));
        assert!(daemon.drop_active_for_switch());
        daemon.end_session(id, "192.168.201.161:1234".parse().unwrap());
        assert!(daemon.reconnecting.load(Ordering::SeqCst));
        daemon.reconnecting.store(false, Ordering::SeqCst);
    }

    #[test]
    fn usb_link_change_invalidates_pending_invite() {
        let tmp = TempDir::new("invite-refresh");
        let daemon = make_test_daemon(&tmp.0);
        let link = |neighbor, speed| crate::usb::UsbLink {
            iface: "en7".into(),
            local_ip: std::net::Ipv4Addr::new(192, 168, 201, 162),
            prefix_len: 24,
            gateway_ip: None,
            neighbor_ip: neighbor,
            driver: Some("AppleUSBNCM".into()),
            vendor_id: Some(crate::usb::VID_MOTOROLA),
            speed_mbps: Some(speed),
            carrier: true,
        };
        *daemon.invite.lock().unwrap() = Some(Invite::new(11000, vec![], Duration::from_secs(60)));
        let change = daemon.apply_usb_links(vec![link(None, 480)]);
        assert!(change.plugged_in);
        assert!(daemon.invite.lock().unwrap().is_none());

        // Resolving the phone's ARP neighbor (or a new link speed) carries the same USB address in
        // `policies`, so it must not invalidate a QR the user may be scanning.
        *daemon.invite.lock().unwrap() = Some(Invite::new(11000, vec![], Duration::from_secs(60)));
        let refresh = daemon.apply_usb_links(vec![link(Some("192.168.201.161".parse().unwrap()), 1000)]);
        assert!(refresh.changed);
        assert!(!refresh.plugged_in);
        assert!(daemon.invite.lock().unwrap().is_some());
    }
}
