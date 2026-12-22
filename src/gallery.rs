//! Phone photo gallery over File Station (service 168).
//!
//! The Windows app browses the phone's photos through the same service 168 `cmd=1001` handshake
//! used for File Station, then talks to the phone's NFSv3 server over mutual-TLS TCP. This module
//! runs a tiny RPC/XDR client for the subset the gallery needs:
//!
//! * MOUNT v3 `MNT("/sdcard")` to get the export root handle;
//! * NFSv3 `READCATEGORYDIR` (custom proc 23) to list media categories — category 7 is the whole
//!   gallery (images and videos, already newest-first);
//! * custom `READTHUMBNAIL` (proc 22) for grid thumbnails;
//! * NFSv3 `LOOKUP` + `READ` to download a full-resolution photo or video.
//!
//! The phone advertises its NFS certificate fingerprint in the handshake reply; the TLS client
//! pins that certificate and presents the daemon's own cert/key for mutual TLS. Every session gets
//! fresh ports, so the endpoint is cleared on disconnect and the NFS connection is reopened when a
//! new handshake arrives.
//!
//! Cached thumbnails and full files live under `~/Library/Caches/SmartConnect/gallery/` in
//! owner-only files named by a hash (never by the phone's filename or path). Filenames and paths
//! stay out of the daemon log.

use std::collections::HashMap;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use tokio_rustls::rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use tokio_rustls::rustls::crypto::CryptoProvider;
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use tokio_rustls::rustls::{self, ClientConfig, DigitallySignedStruct, SignatureScheme};
use tracing::{debug, info};

use crate::identity::Identity;
use crate::proto::SERVICE_LOCAL_EVENTS;
use crate::server::Daemon;

/// Control-WS service id for File Station (the NFS handshake and file-browsing plane).
pub const SERVICE_FILE_STATION: i64 = 168;
/// Category 7 is the phone's "Gallery" list: images and videos together.
pub const GALLERY_CATEGORY: u32 = 7;
const PAGE_LIMIT: u32 = 100;
const MAX_GALLERY_ITEMS: usize = 20_000;
const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const READ_CHUNK: u32 = 64 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
const RPC_TIMEOUT: Duration = Duration::from_secs(20);
const LIST_TTL: Duration = Duration::from_secs(30);

const PROG_MOUNT: u32 = 100_005;
const PROG_NFS: u32 = 100_003;
const MOUNT_V3: u32 = 3;
const NFS_V3: u32 = 3;
const MOUNTPROC_MNT: u32 = 1;
const NFSPROC_LOOKUP: u32 = 3;
const NFSPROC_READ: u32 = 6;
const NFSPROC_READTHUMBNAIL: u32 = 22;
const NFSPROC_READCATEGORYDIR: u32 = 23;

/// Size of NFSv3 `fattr3` on the wire (XDR): fixed-width fields only.
const FATTR3_SIZE: usize = 84;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);
static SAVE_LOCK: Mutex<()> = Mutex::new(());

/// The daemon-side gallery session, cache and NFS connection.
#[derive(Clone, Default)]
pub struct GalleryHub {
    inner: Arc<HubInner>,
}

#[derive(Default)]
struct HubInner {
    endpoint: Mutex<Option<Endpoint>>,
    next_seq: AtomicU64,
    lists: Mutex<HashMap<u32, CachedList>>,
    list_lock: AsyncMutex<()>,
    nfs: Arc<AsyncMutex<NfsSlot>>,
}

#[derive(Clone, PartialEq, Eq)]
struct Endpoint {
    seq: u64,
    ip: IpAddr,
    port: u16,
    fingerprint: [u8; 32],
    path: String,
}

#[derive(Clone)]
struct CachedList {
    items: Vec<Entry>,
    fetched: Instant,
}

#[derive(Clone, Debug)]
struct Entry {
    id: String,
    name: String,
    path: String,
    kind: &'static str,
    size: u64,
    modified_ms: u64,
    created_ms: u64,
    live: bool,
    icloud: bool,
    snapshot: bool,
}

impl Entry {
    fn public_json(&self) -> Value {
        json!({
            "id": self.id,
            "name": self.name,
            "kind": self.kind,
            "size": self.size,
            "modifiedMs": self.modified_ms,
            "createdMs": self.created_ms,
            "live": self.live,
            "icloud": self.icloud,
            "snapshot": self.snapshot,
        })
    }
}

#[derive(Default)]
struct NfsSlot {
    client: Option<NfsClient>,
    seq: u64,
}

/// A server-side NFS/MOUNT status, not a transport failure. Such errors are not worth retrying
/// with a fresh handshake.
#[derive(Debug)]
struct NfsStatus {
    procedure: u32,
    status: u32,
}

impl std::fmt::Display for NfsStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the phone's NFS server returned status {} for procedure {}", self.status, self.procedure)
    }
}

impl std::error::Error for NfsStatus {}

fn status_error(procedure: u32, status: u32) -> anyhow::Error {
    NfsStatus { procedure, status }.into()
}

fn is_status_error(e: &anyhow::Error) -> bool {
    e.downcast_ref::<NfsStatus>().is_some()
}

impl GalleryHub {
    /// Clears any previous session's endpoint and cached listing. Called when a new phone session
    /// is verified and when the last one ends.
    pub fn reset(&self) {
        self.inner.next_seq.fetch_add(1, Ordering::SeqCst);
        *self.inner.endpoint.lock().unwrap() = None;
        self.inner.lists.lock().unwrap().clear();
    }

    fn endpoint(&self) -> Option<Endpoint> {
        self.inner.endpoint.lock().unwrap().clone()
    }

    fn cached(&self, category: u32) -> Option<Vec<Entry>> {
        self.inner.lists.lock().unwrap().get(&category).map(|c| c.items.clone())
    }

    fn cached_item(&self, id: &str) -> Option<Entry> {
        let lists = self.inner.lists.lock().unwrap();
        lists.values().flat_map(|c| c.items.iter()).find(|e| e.id == id).cloned()
    }

    /// Drops the current endpoint if it is still the one at `seq`, so the next operation asks the
    /// phone for a fresh handshake instead of retrying stale per-session ports.
    fn invalidate(&self, seq: u64) {
        let mut ep = self.inner.endpoint.lock().unwrap();
        if ep.as_ref().is_some_and(|e| e.seq == seq) {
            *ep = None;
        }
    }

    fn invalidate_current(&self) {
        let seq = self.endpoint().map(|e| e.seq);
        if let Some(seq) = seq {
            self.invalidate(seq);
        }
    }

    /// Waits for the phone's handshake reply, re-sending the request a couple of times.
    async fn ensure_endpoint(&self, daemon: &Arc<Daemon>) -> Result<Endpoint> {
        if let Some(ep) = self.endpoint() {
            return Ok(ep);
        }
        if !daemon.is_connected() {
            bail!("phone not connected");
        }
        let mut last_err = None;
        for attempt in 0..3 {
            if let Some(ep) = self.endpoint() {
                return Ok(ep);
            }
            if !daemon.is_connected() {
                bail!("phone not connected");
            }
            match request_handshake(daemon) {
                Ok(()) => last_err = None,
                Err(e) => last_err = Some(e),
            }
            let steps = if attempt == 0 { 10 } else { 15 };
            for _ in 0..steps {
                tokio::time::sleep(Duration::from_millis(100)).await;
                if let Some(ep) = self.endpoint() {
                    return Ok(ep);
                }
            }
        }
        if let Some(e) = last_err {
            return Err(e);
        }
        bail!("the phone did not answer the File Station handshake")
    }
}

/// Handles a service 168 frame from the phone. Only the `cmd=1001` `type=1` handshake reply is
/// needed for browsing the phone's gallery; `type=0` is the phone offering to mount this PC, which
/// this build does not serve.
pub fn on_frame(daemon: &Daemon, data: &Value) {
    if data.get("cmd").and_then(Value::as_i64) != Some(1001) {
        return;
    }
    let handshake = match data.get("data") {
        Some(Value::String(s)) => serde_json::from_str::<Value>(s).ok(),
        Some(v @ Value::Object(_)) => Some(v.clone()),
        _ => None,
    };
    let Some(handshake) = handshake else {
        debug!("gallery: ignoring malformed File Station frame");
        return;
    };
    if handshake.get("type").and_then(Value::as_i64) != Some(1) {
        return;
    }
    let ip = handshake.get("ip").and_then(Value::as_str).and_then(|s| s.parse::<IpAddr>().ok());
    let port = handshake.get("nfsport").and_then(Value::as_u64).and_then(|n| u16::try_from(n).ok());
    let fingerprint = handshake.get("fp").and_then(Value::as_str).and_then(parse_fingerprint);
    let path = handshake
        .get("path")
        .and_then(Value::as_str)
        .filter(|s| s.starts_with('/'))
        .unwrap_or("/sdcard")
        .to_owned();
    let (Some(ip), Some(port), Some(fingerprint)) = (ip, port, fingerprint) else {
        debug!("gallery: ignoring File Station reply with missing fields");
        return;
    };
    if port == 0 {
        debug!("gallery: ignoring File Station reply with invalid port");
        return;
    }
    let inner = &daemon.gallery.inner;
    let mut slot = inner.endpoint.lock().unwrap();
    if let Some(current) = slot.as_ref()
        && current.ip == ip
        && current.port == port
        && current.fingerprint == fingerprint
        && current.path == path
    {
        return;
    }
    let seq = inner.next_seq.fetch_add(1, Ordering::SeqCst) + 1;
    *slot = Some(Endpoint { seq, ip, port, fingerprint, path });
    // A new endpoint invalidates any cached list from the previous session.
    inner.lists.lock().unwrap().clear();
    info!("gallery: File Station endpoint ready");
}

/// Called after the control WebSocket is verified. Resets the session state and asks the phone to
/// start its NFS server asynchronously (the phone replies with `cmd=1001` `type=1`).
pub fn on_session_started(daemon: Arc<Daemon>) {
    daemon.gallery.reset();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(400)).await;
        if !daemon.is_connected() {
            return;
        }
        if let Err(e) = request_handshake(&daemon) {
            debug!("gallery: initial handshake request not sent yet: {e:#}");
        }
    });
}

/// Called when the last control session ends.
pub fn on_session_ended(daemon: &Daemon) {
    daemon.gallery.reset();
    let nfs = daemon.gallery.inner.nfs.clone();
    tokio::spawn(async move {
        let mut slot = nfs.lock().await;
        slot.client = None;
        slot.seq = 0;
    });
}

fn request_handshake(daemon: &Daemon) -> Result<()> {
    if !daemon.is_connected() {
        bail!("phone not connected");
    }
    let fp = hex::encode_upper(daemon.identity.fingerprint);
    let handshake = json!({
        "type": 0,
        "dt2type": 2,
        "nfs_dependency": 24,
        "fp": fp,
    })
    .to_string();
    let frame = json!({
        "ver": "1.0",
        "cmd": 1001,
        "data": handshake,
    });
    daemon
        .to_phone
        .send((SERVICE_FILE_STATION, frame))
        .context("queueing the File Station handshake")?;
    Ok(())
}

fn parse_fingerprint(raw: &str) -> Option<[u8; 32]> {
    let clean: String = raw.chars().filter(|c| !matches!(c, ':' | ' ' | '-')).collect();
    if clean.len() != 64 || !clean.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let bytes = hex::decode(clean).ok()?;
    bytes.try_into().ok()
}

/// Control-socket command entry point (`gallery_list`, `gallery_thumbnail`, `gallery_file`,
/// `gallery_save`, `gallery_clear`).
pub async fn command(daemon: &Arc<Daemon>, v: &Value) -> String {
    let s = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or_default();
    match s("cmd") {
        "gallery_list" => {
            let category = v.get("category").and_then(Value::as_u64).map_or(GALLERY_CATEGORY, |n| n as u32);
            if !(0..=8).contains(&category) {
                return json!({ "ok": false, "message": "unsupported gallery category" }).to_string();
            }
            let refresh = v.get("refresh").and_then(Value::as_bool).unwrap_or(false);
            match daemon.gallery.list(daemon, category, refresh).await {
                Ok(items) => {
                    let rows: Vec<Value> = items.iter().map(Entry::public_json).collect();
                    json!({
                        "ok": true,
                        "category": category,
                        "items": rows,
                        "count": rows.len(),
                    })
                    .to_string()
                }
                Err(e) => {
                    if let Some(items) = daemon.gallery.cached(category) {
                        let rows: Vec<Value> = items.iter().map(Entry::public_json).collect();
                        json!({
                            "ok": true,
                            "stale": true,
                            "category": category,
                            "items": rows,
                            "count": rows.len(),
                            "message": format!("{e:#}"),
                        })
                        .to_string()
                    } else {
                        json!({ "ok": false, "message": format!("{e:#}") }).to_string()
                    }
                }
            }
        }
        "gallery_thumbnail" => {
            let id = s("id");
            if id.is_empty() {
                return json!({ "ok": false, "message": "gallery_thumbnail needs id" }).to_string();
            }
            match daemon.gallery.thumbnail(daemon, id).await {
                Ok(path) => json!({ "ok": true, "path": path.display().to_string() }).to_string(),
                Err(e) => json!({ "ok": false, "message": format!("{e:#}") }).to_string(),
            }
        }
        "gallery_file" => {
            let id = s("id");
            if id.is_empty() {
                return json!({ "ok": false, "message": "gallery_file needs id" }).to_string();
            }
            match daemon.gallery.full_file(daemon, id).await {
                Ok((path, item, size)) => json!({
                    "ok": true,
                    "path": path.display().to_string(),
                    "kind": item.kind,
                    "name": item.name,
                    "size": size,
                })
                .to_string(),
                Err(e) => json!({ "ok": false, "message": format!("{e:#}") }).to_string(),
            }
        }
        "gallery_save" => {
            let id = s("id");
            if id.is_empty() {
                return json!({ "ok": false, "message": "gallery_save needs id" }).to_string();
            }
            match daemon.gallery.save(daemon, id).await {
                Ok((path, size)) => {
                    let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("file").to_owned();
                    let dir = daemon.receive_dir().display().to_string();
                    daemon.status.record_received("gallery", vec![(name.clone(), path.display().to_string(), size)]);
                    let event = json!({
                        "event": "files_received",
                        "kind": "gallery",
                        "count": 1,
                        "names": [name],
                        "paths": [path.display().to_string()],
                        "totalBytes": size,
                        "receiveDir": dir,
                    });
                    let _ = daemon.from_phone.send((SERVICE_LOCAL_EVENTS, event));
                    json!({
                        "ok": true,
                        "path": path.display().to_string(),
                        "name": name,
                        "size": size,
                    })
                    .to_string()
                }
                Err(e) => json!({ "ok": false, "message": format!("{e:#}") }).to_string(),
            }
        }
        "gallery_clear" => {
            let dir = gallery_cache_root();
            let result = if dir.exists() {
                std::fs::remove_dir_all(&dir).context("removing the gallery cache")
            } else {
                Ok(())
            };
            match result {
                Ok(()) => {
                    daemon.gallery.inner.lists.lock().unwrap().clear();
                    json!({ "ok": true, "message": "gallery cache cleared" }).to_string()
                }
                Err(e) => json!({ "ok": false, "message": format!("{e:#}") }).to_string(),
            }
        }
        other => json!({ "ok": false, "message": format!("unknown command {other:?}") }).to_string(),
    }
}

impl GalleryHub {
    async fn list(&self, daemon: &Arc<Daemon>, category: u32, refresh: bool) -> Result<Vec<Entry>> {
        let _guard = self.inner.list_lock.lock().await;
        if !refresh
            && let Some(cached) = self.inner.lists.lock().unwrap().get(&category).cloned()
            && cached.fetched.elapsed() < LIST_TTL
        {
            return Ok(cached.items);
        }
        let mut last_err = None;
        for attempt in 0..2 {
            match self.fetch_list_once(daemon, category).await {
                Ok(items) => {
                    self.inner.lists.lock().unwrap().insert(
                        category,
                        CachedList { items: items.clone(), fetched: Instant::now() },
                    );
                    return Ok(items);
                }
                Err(e) => {
                    if !daemon.is_connected() || is_status_error(&e) {
                        return Err(e);
                    }
                    last_err = Some(e);
                    if attempt == 0 {
                        self.invalidate_current();
                    }
                }
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow::anyhow!("could not load the gallery")))
    }

    async fn fetch_list_once(&self, daemon: &Arc<Daemon>, category: u32) -> Result<Vec<Entry>> {
        let (_, mut slot) = self.lock_client(daemon).await?;
        let result = {
            let client = slot.client.as_mut().context("gallery NFS client missing")?;
            client.read_category(category).await
        };
        if result.is_err() {
            slot.client = None;
            slot.seq = 0;
        }
        result
    }

    async fn lock_client(
        &self,
        daemon: &Arc<Daemon>,
    ) -> Result<(Endpoint, OwnedMutexGuard<NfsSlot>)> {
        let ep = self.ensure_endpoint(daemon).await?;
        let mut slot = self.inner.nfs.clone().lock_owned().await;
        if slot.seq != ep.seq || slot.client.is_none() {
            slot.client = None;
            slot.seq = 0;
            let client = NfsClient::connect(&daemon.identity, &ep).await?;
            slot.client = Some(client);
            slot.seq = ep.seq;
        }
        Ok((ep, slot))
    }

    async fn find_item(&self, daemon: &Arc<Daemon>, id: &str) -> Result<Entry> {
        if let Some(item) = self.cached_item(id) {
            return Ok(item);
        }
        let items = self.list(daemon, GALLERY_CATEGORY, false).await?;
        items
            .into_iter()
            .find(|e| e.id == id)
            .with_context(|| "unknown gallery item")
    }

    async fn thumbnail(&self, daemon: &Arc<Daemon>, id: &str) -> Result<PathBuf> {
        let item = self.find_item(daemon, id).await?;
        let path = thumb_cache_path(&item);
        if valid_cache_file(&path) {
            return Ok(path);
        }
        let mut last_err = None;
        for attempt in 0..2 {
            match self.fetch_thumb_once(daemon, &item).await {
                Ok(bytes) => {
                    write_cache_atomic(&path, &bytes)?;
                    return Ok(path);
                }
                Err(e) => {
                    if !daemon.is_connected() || is_status_error(&e) {
                        return Err(e);
                    }
                    last_err = Some(e);
                    if attempt == 0 {
                        self.invalidate_current();
                    }
                }
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow::anyhow!("could not fetch the gallery thumbnail")))
    }

    async fn fetch_thumb_once(&self, daemon: &Arc<Daemon>, item: &Entry) -> Result<Vec<u8>> {
        let (_, mut slot) = self.lock_client(daemon).await?;
        let result = {
            let client = slot.client.as_mut().context("gallery NFS client missing")?;
            client.read_thumbnail(80, &item.path).await
        };
        if result.is_err() {
            slot.client = None;
            slot.seq = 0;
        }
        result
    }

    async fn full_file(&self, daemon: &Arc<Daemon>, id: &str) -> Result<(PathBuf, Entry, u64)> {
        let item = self.find_item(daemon, id).await?;
        let path = full_cache_path(&item);
        if valid_cache_file(&path) {
            let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            return Ok((path, item, size));
        }
        let mut last_err = None;
        for attempt in 0..2 {
            match self.fetch_full_once(daemon, &item, &path).await {
                Ok(size) => return Ok((path, item, size)),
                Err(e) => {
                    if !daemon.is_connected() || is_status_error(&e) {
                        return Err(e);
                    }
                    last_err = Some(e);
                    if attempt == 0 {
                        self.invalidate_current();
                    }
                }
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow::anyhow!("could not download the gallery item")))
    }

    async fn fetch_full_once(&self, daemon: &Arc<Daemon>, item: &Entry, dest: &Path) -> Result<u64> {
        ensure_cache_dir(dest.parent().unwrap_or_else(|| Path::new(".")))?;
        let tmp = temp_path(dest);
        let std_file = {
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp)
                .with_context(|| "creating a gallery cache file")?
        };
        let mut file = tokio::fs::File::from_std(std_file);
        let result = async {
            let (_, mut slot) = self.lock_client(daemon).await?;
            let result = {
                let client = slot.client.as_mut().context("gallery NFS client missing")?;
                client.download(&item.path, &mut file).await
            };
            if result.is_err() {
                slot.client = None;
                slot.seq = 0;
            }
            let size = result?;
            file.flush().await.context("flushing a gallery cache file")?;
            drop(file);
            ensure!(size > 0, "the phone returned an empty file");
            std::fs::rename(&tmp, dest).context("storing the gallery cache file")?;
            Ok::<u64, anyhow::Error>(size)
        }
        .await;
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result
    }

    async fn save(&self, daemon: &Arc<Daemon>, id: &str) -> Result<(PathBuf, u64)> {
        let (cached, item, size) = self.full_file(daemon, id).await?;
        let dir = daemon.receive_dir();
        let name = sanitize_name(&item.name).unwrap_or_else(|| "gallery-item".to_owned());
        let saved = tokio::task::spawn_blocking(move || copy_to_unique(&cached, &dir, &name))
            .await
            .context("gallery save task")??;
        let saved_size = std::fs::metadata(&saved).map(|m| m.len()).unwrap_or(size);
        Ok((saved, saved_size))
    }
}

fn gallery_cache_root() -> PathBuf {
    crate::platform::cache_dir().join("gallery")
}

fn cache_key(item: &Entry) -> String {
    let mut h = Sha256::new();
    h.update(item.id.as_bytes());
    h.update([0]);
    h.update(item.modified_ms.to_le_bytes());
    h.update(item.size.to_le_bytes());
    hex::encode(h.finalize())
}

fn thumb_cache_path(item: &Entry) -> PathBuf {
    gallery_cache_root().join("thumbs").join(format!("{}.jpg", cache_key(item)))
}

fn full_cache_path(item: &Entry) -> PathBuf {
    let key = cache_key(item);
    match media_extension(item) {
        Some(ext) => gallery_cache_root().join("full").join(format!("{key}.{ext}")),
        None => gallery_cache_root().join("full").join(key),
    }
}

/// Keeps only a short ASCII-alphanumeric suffix so `NSWorkspace`/QuickTime can recognise the cached
/// file type. The rest of the cache filename is still a hash; no phone filename or path is exposed.
fn media_extension(item: &Entry) -> Option<String> {
    let ext = Path::new(&item.name).extension()?.to_str()?.to_ascii_lowercase();
    if (1..=8).contains(&ext.len()) && ext.bytes().all(|b| b.is_ascii_alphanumeric()) {
        Some(ext)
    } else {
        None
    }
}

fn valid_cache_file(path: &Path) -> bool {
    std::fs::metadata(path).map(|m| m.is_file() && m.len() > 0).unwrap_or(false)
}

fn ensure_cache_dir(dir: &Path) -> Result<()> {
    crate::identity::create_private_dir(&gallery_cache_root()).context("creating the gallery cache folder")?;
    crate::identity::create_private_dir(dir).context("creating the gallery cache folder")
}

fn temp_path(dest: &Path) -> PathBuf {
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let parent = dest.parent().unwrap_or_else(|| Path::new("."));
    parent.join(format!(".tmp-{}-{seq}", std::process::id()))
}

fn write_cache_atomic(dest: &Path, bytes: &[u8]) -> Result<()> {
    ensure_cache_dir(dest.parent().unwrap_or_else(|| Path::new(".")))?;
    let tmp = temp_path(dest);
    crate::identity::write_private(&tmp, bytes).context("writing a gallery cache file")?;
    if let Err(e) = std::fs::rename(&tmp, dest) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).context("storing a gallery cache file");
    }
    Ok(())
}

fn sanitize_name(raw: &str) -> Option<String> {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or(raw);
    if base.is_empty() || base == "." || base == ".." {
        return None;
    }
    let mut out = String::with_capacity(base.len());
    for ch in base.chars() {
        if ch == '\0' || ch == '/' || ch == '\\' || ch == ':' || ch.is_control() {
            out.push('_');
        } else {
            out.push(ch);
        }
    }
    let trimmed = out.trim_end_matches([' ', '.']);
    if trimmed.is_empty() {
        return None;
    }
    let mut end = trimmed.len().min(200);
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    Some(trimmed[..end].to_owned())
}

fn copy_to_unique(src: &Path, dir: &Path, name: &str) -> Result<PathBuf> {
    std::fs::create_dir_all(dir).context("creating the receive folder")?;
    let _guard = SAVE_LOCK.lock().unwrap();
    let candidate = unique_path(dir, name);
    let tmp = temp_path(&candidate);
    std::fs::copy(src, &tmp).context("copying the gallery item")?;
    if let Err(e) = std::fs::rename(&tmp, &candidate) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).context("saving the gallery item");
    }
    Ok(candidate)
}

fn unique_path(dir: &Path, name: &str) -> PathBuf {
    let mut candidate = dir.join(name);
    if !candidate.exists() {
        return candidate;
    }
    let path = Path::new(name);
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("file");
    let ext = path.extension().and_then(|s| s.to_str());
    for n in 1..=100_000u32 {
        let file = match ext {
            Some(ext) => format!("{stem} ({n}).{ext}"),
            None => format!("{stem} ({n})"),
        };
        candidate = dir.join(file);
        if !candidate.exists() {
            return candidate;
        }
    }
    dir.join(name)
}

// MARK: - Minimal NFSv3 RPC/XDR client

#[derive(Debug)]
struct PinnedVerifier {
    expected: [u8; 32],
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for PinnedVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let actual: [u8; 32] = Sha256::digest(end_entity.as_ref()).into();
        if actual == self.expected {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General("phone NFS certificate does not match the handshake fingerprint".into()))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_pinned_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_pinned_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

/// Verifies the TLS handshake signature with the pinned certificate's public key. The phone's NFS
/// certificate is X.509 v1, which webpki (and therefore rustls's built-in helper) rejects before it
/// can extract the key. Fingerprint pinning already authenticates the certificate, and this
/// verifies possession of its private key directly with ring.
fn verify_pinned_signature(
    message: &[u8],
    cert: &CertificateDer<'_>,
    dss: &DigitallySignedStruct,
) -> Result<HandshakeSignatureValid, rustls::Error> {
    use rustls::SignatureScheme;
    use ring::signature::{self, UnparsedPublicKey};
    let public_key = cert_public_key(cert.as_ref()).ok_or_else(|| {
        rustls::Error::General("could not extract the phone NFS certificate public key".into())
    })?;
    let alg: &dyn signature::VerificationAlgorithm = match dss.scheme {
        SignatureScheme::RSA_PKCS1_SHA256 => &signature::RSA_PKCS1_2048_8192_SHA256,
        SignatureScheme::RSA_PKCS1_SHA384 => &signature::RSA_PKCS1_2048_8192_SHA384,
        SignatureScheme::RSA_PKCS1_SHA512 => &signature::RSA_PKCS1_2048_8192_SHA512,
        SignatureScheme::RSA_PSS_SHA256 => &signature::RSA_PSS_2048_8192_SHA256,
        SignatureScheme::RSA_PSS_SHA384 => &signature::RSA_PSS_2048_8192_SHA384,
        SignatureScheme::RSA_PSS_SHA512 => &signature::RSA_PSS_2048_8192_SHA512,
        SignatureScheme::ECDSA_NISTP256_SHA256 => &signature::ECDSA_P256_SHA256_ASN1,
        SignatureScheme::ECDSA_NISTP384_SHA384 => &signature::ECDSA_P384_SHA384_ASN1,
        SignatureScheme::ED25519 => &signature::ED25519,
        other => {
            return Err(rustls::Error::General(format!(
                "unsupported TLS signature scheme {other:?}"
            )));
        }
    };
    UnparsedPublicKey::new(alg, public_key)
        .verify(message, dss.signature())
        .map_err(|_| rustls::Error::General("TLS handshake signature did not verify".into()))?;
    Ok(HandshakeSignatureValid::assertion())
}

/// Extracts the subjectPublicKey BIT STRING contents from an X.509 certificate. This tiny DER walk
/// avoids webpki's v3-only parser so the phone's v1 certificate can still be pinned and used.
fn cert_public_key(cert: &[u8]) -> Option<&[u8]> {
    let (_, cert_body) = der_sequence(cert)?;
    let (_, tbs_body) = der_sequence(cert_body)?;
    let mut rest = tbs_body;
    // Optional version [0] EXPLICIT.
    if rest.first().copied() == Some(0xA0) {
        let (_, _, used) = der_tlv(rest)?;
        rest = &rest[used..];
    }
    // serialNumber, signature, issuer, validity, subject.
    for _ in 0..5 {
        let (_, _, used) = der_tlv(rest)?;
        rest = &rest[used..];
    }
    let (_, spki_body, _) = der_tlv(rest)?;
    let (_, _, alg_used) = der_tlv(spki_body)?;
    let (tag, bit_string, _) = der_tlv(&spki_body[alg_used..])?;
    if tag != 0x03 || bit_string.len() < 2 {
        return None;
    }
    Some(&bit_string[1..])
}

fn der_sequence(input: &[u8]) -> Option<(u8, &[u8])> {
    let (tag, body, _) = der_tlv(input)?;
    (tag == 0x30).then_some((tag, body))
}

fn der_tlv(input: &[u8]) -> Option<(u8, &[u8], usize)> {
    let tag = *input.first()?;
    let first = *input.get(1)?;
    let (len, header) = if first & 0x80 == 0 {
        (first as usize, 2usize)
    } else {
        let n = (first & 0x7f) as usize;
        if n == 0 || n > 4 || input.len() < 2 + n {
            return None;
        }
        let mut len = 0usize;
        for &b in &input[2..2 + n] {
            len = (len << 8) | b as usize;
        }
        (len, 2 + n)
    };
    let end = header.checked_add(len)?;
    let body = input.get(header..end)?;
    Some((tag, body, end))
}

fn client_config(identity: &Identity, expected: [u8; 32]) -> Result<Arc<ClientConfig>> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .context("selecting TLS versions")?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(PinnedVerifier { expected, provider }))
        .with_client_auth_cert(vec![identity.cert_der.clone()], identity.key_der.clone_key())
        .context("building the gallery TLS client config")?;
    Ok(Arc::new(config))
}

struct NfsClient {
    stream: TlsStream<TcpStream>,
    root_fh: Vec<u8>,
    xid: u32,
}

impl NfsClient {
    async fn connect(identity: &Identity, endpoint: &Endpoint) -> Result<Self> {
        let addr = std::net::SocketAddr::new(endpoint.ip, endpoint.port);
        let tcp = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(addr))
            .await
            .context("connecting to the phone's NFS server timed out")?
            .context("connecting to the phone's NFS server")?;
        let _ = tcp.set_nodelay(true);
        let config = client_config(identity, endpoint.fingerprint)?;
        let name = ServerName::IpAddress(endpoint.ip.into());
        let stream = tokio::time::timeout(CONNECT_TIMEOUT, TlsConnector::from(config).connect(name, tcp))
            .await
            .context("TLS handshake with the phone's NFS server timed out")?
            .context("TLS handshake with the phone's NFS server")?;
        let mut client = Self { stream, root_fh: Vec::new(), xid: 0 };
        let mount_path = if endpoint.path.is_empty() { "/sdcard" } else { endpoint.path.as_str() };
        client.root_fh = client.mount(mount_path).await?;
        Ok(client)
    }

    async fn mount(&mut self, path: &str) -> Result<Vec<u8>> {
        let mut args = Vec::new();
        xdr_string(&mut args, path);
        let out = self.rpc(PROG_MOUNT, MOUNT_V3, MOUNTPROC_MNT, &args).await?;
        let mut r = Xdr::new(&out);
        let status = r.u32()?;
        if status != 0 {
            return Err(status_error(MOUNTPROC_MNT, status));
        }
        let fh = r.opaque()?.to_vec();
        ensure!(!fh.is_empty() && fh.len() <= 64, "invalid NFS root handle");
        Ok(fh)
    }

    async fn rpc(&mut self, prog: u32, vers: u32, proc: u32, args: &[u8]) -> Result<Vec<u8>> {
        self.xid = self.xid.wrapping_add(1);
        let xid = self.xid;
        let mut msg = Vec::with_capacity(40 + args.len());
        put_u32(&mut msg, xid);
        put_u32(&mut msg, 0); // CALL
        put_u32(&mut msg, 2); // RPC version
        put_u32(&mut msg, prog);
        put_u32(&mut msg, vers);
        put_u32(&mut msg, proc);
        // AUTH_NONE credential and verifier.
        put_u32(&mut msg, 0);
        put_u32(&mut msg, 0);
        put_u32(&mut msg, 0);
        put_u32(&mut msg, 0);
        msg.extend_from_slice(args);

        let mut framed = Vec::with_capacity(4 + msg.len());
        put_u32(&mut framed, 0x8000_0000 | msg.len() as u32);
        framed.extend_from_slice(&msg);

        tokio::time::timeout(RPC_TIMEOUT, async {
            self.stream.write_all(&framed).await?;
            self.stream.flush().await?;
            self.read_reply(xid).await
        })
        .await
        .context("NFS request timed out")?
    }

    async fn read_reply(&mut self, expected_xid: u32) -> Result<Vec<u8>> {
        let mut payload = Vec::new();
        loop {
            let mut mark_bytes = [0u8; 4];
            self.stream.read_exact(&mut mark_bytes).await.context("reading an NFS reply record")?;
            let mark = u32::from_be_bytes(mark_bytes);
            let last = mark & 0x8000_0000 != 0;
            let len = (mark & 0x7fff_ffff) as usize;
            ensure!(len <= 16 * 1024 * 1024, "oversized NFS reply record");
            ensure!(payload.len() + len <= 64 * 1024 * 1024, "oversized NFS reply");
            let start = payload.len();
            payload.resize(start + len, 0);
            self.stream.read_exact(&mut payload[start..]).await.context("reading an NFS reply record")?;
            if last {
                break;
            }
        }
        let mut r = Xdr::new(&payload);
        let rxid = r.u32()?;
        let mtype = r.u32()?;
        ensure!(rxid == expected_xid, "NFS reply id mismatch");
        ensure!(mtype == 1, "unexpected RPC reply type {mtype}");
        let reply_stat = r.u32()?;
        ensure!(reply_stat == 0, "NFS call was rejected (reply status {reply_stat})");
        let _verf_flavor = r.u32()?;
        let verf_len = r.u32()? as usize;
        r.skip(verf_len + pad_len(verf_len)?)?;
        let accept_stat = r.u32()?;
        ensure!(accept_stat == 0, "NFS call was not accepted (accept status {accept_stat})");
        Ok(payload[r.pos..].to_vec())
    }

    async fn lookup(&mut self, dir_fh: &[u8], name: &str) -> Result<Vec<u8>> {
        let mut args = Vec::new();
        xdr_opaque(&mut args, dir_fh);
        xdr_string(&mut args, name);
        let out = self.rpc(PROG_NFS, NFS_V3, NFSPROC_LOOKUP, &args).await?;
        let mut r = Xdr::new(&out);
        let status = r.u32()?;
        if status != 0 {
            return Err(status_error(NFSPROC_LOOKUP, status));
        }
        let fh = r.opaque()?.to_vec();
        if r.u32()? != 0 {
            r.skip(FATTR3_SIZE)?;
        }
        if r.u32()? != 0 {
            r.skip(FATTR3_SIZE)?;
        }
        Ok(fh)
    }

    async fn resolve_path(&mut self, path: &str) -> Result<Vec<u8>> {
        let mut fh = self.root_fh.clone();
        let components: Vec<&str> = path.split('/').filter(|c| !c.is_empty()).collect();
        ensure!(!components.is_empty(), "empty gallery path");
        ensure!(components.len() <= 64, "gallery path is too deep");
        for comp in components {
            ensure!(comp != "." && comp != "..", "invalid gallery path component");
            ensure!(!comp.contains('\0') && comp.len() <= 1024, "invalid gallery path component");
            fh = self.lookup(&fh, comp).await?;
        }
        Ok(fh)
    }

    async fn read_thumbnail(&mut self, quality: u32, path: &str) -> Result<Vec<u8>> {
        let mut args = Vec::new();
        put_u32(&mut args, quality);
        xdr_string(&mut args, path);
        let out = self.rpc(PROG_NFS, NFS_V3, NFSPROC_READTHUMBNAIL, &args).await?;
        let mut r = Xdr::new(&out);
        let status = r.u32()?;
        if status != 0 {
            return Err(status_error(NFSPROC_READTHUMBNAIL, status));
        }
        let bytes = r.opaque()?.to_vec();
        ensure!(!bytes.is_empty(), "the phone returned an empty thumbnail");
        ensure!(bytes.len() <= 8 * 1024 * 1024, "the phone returned an oversized thumbnail");
        Ok(bytes)
    }

    async fn read_category_page(
        &mut self,
        offset: u32,
        limit: u32,
        category: u32,
    ) -> Result<(Vec<Entry>, usize)> {
        let mut args = Vec::new();
        xdr_opaque(&mut args, &self.root_fh);
        put_u32(&mut args, offset);
        put_u32(&mut args, limit);
        put_u32(&mut args, category);
        let out = self.rpc(PROG_NFS, NFS_V3, NFSPROC_READCATEGORYDIR, &args).await?;
        let mut r = Xdr::new(&out);
        let status = r.u32()?;
        if status != 0 {
            return Err(status_error(NFSPROC_READCATEGORYDIR, status));
        }
        let mut entries = Vec::new();
        let mut raw_count = 0usize;
        loop {
            if r.u32()? == 0 {
                break;
            }
            raw_count += 1;
            ensure!(raw_count <= 10_000, "gallery page is too large");
            let raw = r.string()?;
            let value: Value = serde_json::from_str(&raw).context("parsing a gallery entry")?;
            if let Some(entry) = parse_entry(&value) {
                entries.push(entry);
            }
        }
        Ok((entries, raw_count))
    }

    async fn read_category(&mut self, category: u32) -> Result<Vec<Entry>> {
        let mut all = Vec::new();
        let mut offset: u32 = 0;
        let mut total_raw = 0usize;
        loop {
            let (page, raw_count) = self.read_category_page(offset, PAGE_LIMIT, category).await?;
            total_raw += raw_count;
            ensure!(total_raw <= MAX_GALLERY_ITEMS, "the phone returned too many gallery items");
            all.extend(page);
            if raw_count < PAGE_LIMIT as usize {
                break;
            }
            offset = offset
                .checked_add(raw_count as u32)
                .context("gallery offset overflow")?;
        }
        Ok(all)
    }

    async fn download(&mut self, path: &str, file: &mut tokio::fs::File) -> Result<u64> {
        let fh = self.resolve_path(path).await?;
        let mut offset: u64 = 0;
        let mut total: u64 = 0;
        loop {
            let mut args = Vec::new();
            xdr_opaque(&mut args, &fh);
            put_u64(&mut args, offset);
            put_u32(&mut args, READ_CHUNK);
            let out = self.rpc(PROG_NFS, NFS_V3, NFSPROC_READ, &args).await?;
            let (data, eof) = parse_read_response(&out)?;
            file.write_all(&data).await.context("writing a gallery file")?;
            total = total.checked_add(data.len() as u64).context("gallery file is too large")?;
            ensure!(total <= MAX_FILE_BYTES, "gallery file is too large");
            if eof || data.is_empty() {
                break;
            }
            offset = offset.checked_add(data.len() as u64).context("gallery offset overflow")?;
        }
        Ok(total)
    }
}

/// Decodes an NFSv3 READ reply from the phone. Observed wire layout (`docs/protocol/file-exchange.md`):
/// status, a raw `fattr3` (no post_op_attr presence boolean), one zero word, `count`, `eof`, and an
/// opaque data block sized to the server's read buffer. Only the first `count` bytes are valid.
fn parse_read_response(out: &[u8]) -> Result<(Vec<u8>, bool)> {
    let mut r = Xdr::new(out);
    let status = r.u32()?;
    if status != 0 {
        return Err(status_error(NFSPROC_READ, status));
    }
    r.skip(FATTR3_SIZE + 4)?;
    let count = r.u32()? as usize;
    let eof = r.u32()? != 0;
    let data = r.opaque()?;
    ensure!(count <= data.len(), "NFS READ returned fewer bytes than its count");
    Ok((data[..count].to_vec(), eof))
}

fn parse_entry(v: &Value) -> Option<Entry> {
    let media_type = v.get("type").and_then(Value::as_i64).unwrap_or_default();
    let kind = match media_type {
        2 => "image",
        4 => "video",
        _ => return None,
    };
    let path = v.get("path").and_then(Value::as_str).unwrap_or_default();
    if path.is_empty() {
        return None;
    }
    let id = match v.get("fileId") {
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => {
            let h = Sha256::digest(path.as_bytes());
            format!("path-{}", hex::encode(&h[..8]))
        }
    };
    let name = v
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| path.rsplit('/').next())
        .unwrap_or("item")
        .to_owned();
    let size = v.get("fileSize").and_then(Value::as_u64).unwrap_or_default();
    let modified_ms = to_ms(v.get("modifyDate"));
    let created_ms = to_ms(v.get("createdDate"));
    let flag = |key: &str| match v.get(key) {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0) != 0,
        _ => false,
    };
    Some(Entry {
        id,
        name,
        path: path.to_owned(),
        kind,
        size,
        modified_ms,
        created_ms,
        live: flag("isLive"),
        icloud: flag("iCloud"),
        snapshot: flag("isSnapshot"),
    })
}

fn to_ms(value: Option<&Value>) -> u64 {
    let raw = match value {
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0),
        Some(Value::String(s)) => s.parse::<i64>().unwrap_or(0),
        _ => 0,
    };
    if raw <= 0 {
        0
    } else if raw < 100_000_000_000 {
        raw as u64 * 1000
    } else {
        raw as u64
    }
}

// MARK: - XDR helpers

fn pad_len(len: usize) -> Result<usize> {
    Ok((4 - len % 4) % 4)
}

fn put_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_be_bytes());
}

fn put_u64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_be_bytes());
}

fn xdr_opaque(out: &mut Vec<u8>, bytes: &[u8]) {
    put_u32(out, bytes.len() as u32);
    out.extend_from_slice(bytes);
    out.extend(std::iter::repeat_n(0u8, (4 - bytes.len() % 4) % 4));
}

fn xdr_string(out: &mut Vec<u8>, s: &str) {
    xdr_opaque(out, s.as_bytes());
}

struct Xdr<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Xdr<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self.pos.checked_add(n).context("XDR offset overflow")?;
        ensure!(end <= self.buf.len(), "truncated XDR response");
        let slice = &self.buf[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn u32(&mut self) -> Result<u32> {
        let b = self.take(4)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn skip(&mut self, n: usize) -> Result<()> {
        self.take(n)?;
        Ok(())
    }

    fn opaque(&mut self) -> Result<&'a [u8]> {
        let len = self.u32()? as usize;
        let pad = pad_len(len)?;
        let data = self.take(len)?;
        self.skip(pad)?;
        Ok(data)
    }

    fn string(&mut self) -> Result<String> {
        let raw = self.opaque()?;
        String::from_utf8(raw.to_vec()).context("non-UTF-8 string from the phone")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_gallery_entries_and_dates() {
        let v = json!({
            "fileId": "42", "path": "/DCIM/Camera/a.jpg", "parentPath": "/DCIM/Camera",
            "name": "a.jpg", "type": 2, "fileSize": 1234,
            "modifyDate": 1797873197, "createdDate": 1797873000000i64,
            "isLive": 0, "iCloud": 1, "isSnapshot": 0
        });
        let e = parse_entry(&v).unwrap();
        assert_eq!(e.id, "42");
        assert_eq!(e.kind, "image");
        assert_eq!(e.size, 1234);
        assert_eq!(e.modified_ms, 1_797_873_197_000);
        assert_eq!(e.created_ms, 1_797_873_000_000);
        assert!(e.icloud);
        let video = json!({
            "fileId": "7", "path": "/DCIM/Camera/v.mp4", "name": "v.mp4", "type": 4,
            "fileSize": 9, "modifyDate": 1
        });
        let e = parse_entry(&video).unwrap();
        assert_eq!(e.kind, "video");
        assert!(parse_entry(&json!({ "fileId": "1", "path": "/x", "type": 9 })).is_none());
    }

    #[test]
    fn normalizes_fingerprints() {
        let lower = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        let upper = lower.to_uppercase();
        assert_eq!(parse_fingerprint(&upper).unwrap(), parse_fingerprint(lower).unwrap());
        let colons: Vec<String> = lower.as_bytes().chunks(2).map(|c| String::from_utf8_lossy(c).into_owned()).collect();
        assert!(parse_fingerprint(&colons.join(":")).is_some());
        assert!(parse_fingerprint("abc").is_none());
        assert!(parse_fingerprint(&"zz".repeat(32)).is_none());
    }

    #[test]
    fn parses_phone_read_reply_with_padded_data_block() {
        let mut out = Vec::new();
        put_u32(&mut out, 0); // status
        out.extend(std::iter::repeat_n(0u8, FATTR3_SIZE));
        put_u32(&mut out, 0); // extra zero word
        put_u32(&mut out, 3); // count
        put_u32(&mut out, 1); // eof
        xdr_opaque(&mut out, &[1, 2, 3, 0, 0, 0, 0, 0]);
        let (data, eof) = parse_read_response(&out).unwrap();
        assert_eq!(data, vec![1, 2, 3]);
        assert!(eof);
        out[0..4].copy_from_slice(&17u32.to_be_bytes());
        assert!(parse_read_response(&out).is_err());
    }

    #[test]
    fn der_walk_finds_spki_in_v1_and_v3_certs() {
        // Minimal hand-built v1 certificate: SEQUENCE { SEQUENCE { serial, sig, issuer,
        // validity, subject, SPKI { alg, BIT STRING 0x03 0x00 0xAA 0xBB } } }.
        fn seq(inner: &[u8]) -> Vec<u8> {
            let mut v = vec![0x30, inner.len() as u8];
            v.extend_from_slice(inner);
            v
        }
        let alg = seq(&[0x06, 0x01, 0x00]);
        let mut spki_inner = alg.clone();
        spki_inner.extend_from_slice(&[0x03, 0x03, 0x00, 0xAA, 0xBB]);
        let spki = seq(&spki_inner);
        let mut tbs_inner = Vec::new();
        for _ in 0..5 {
            tbs_inner.extend_from_slice(&[0x02, 0x01, 0x01]);
        }
        tbs_inner.extend_from_slice(&spki);
        let tbs = seq(&tbs_inner);
        let cert_inner = {
            let mut v = tbs.clone();
            v.extend_from_slice(&seq(&[]));
            v.extend_from_slice(&seq(&[]));
            v
        };
        let cert = seq(&cert_inner);
        assert_eq!(cert_public_key(&cert), Some(&[0xAA, 0xBB][..]));
        // The same with an explicit v3 version [0] wrapper before the serial number.
        let mut v3_inner = vec![0xA0, 0x03, 0x02, 0x01, 0x02];
        v3_inner.extend_from_slice(&tbs_inner);
        let tbs_v3 = seq(&v3_inner);
        let mut cert_v3_inner = tbs_v3;
        cert_v3_inner.extend_from_slice(&seq(&[]));
        cert_v3_inner.extend_from_slice(&seq(&[]));
        let cert_v3 = seq(&cert_v3_inner);
        assert_eq!(cert_public_key(&cert_v3), Some(&[0xAA, 0xBB][..]));
    }

    #[test]
    fn xdr_round_trip() {
        let mut buf = Vec::new();
        xdr_string(&mut buf, "hello");
        xdr_opaque(&mut buf, &[1, 2, 3]);
        put_u32(&mut buf, 9);
        let mut r = Xdr::new(&buf);
        assert_eq!(r.string().unwrap(), "hello");
        assert_eq!(r.opaque().unwrap(), &[1, 2, 3]);
        assert_eq!(r.u32().unwrap(), 9);
    }

    #[test]
    fn cache_names_use_hashes_not_filenames() {
        let e = Entry {
            id: "42".into(),
            name: "private-name.jpg".into(),
            path: "/DCIM/private-name.jpg".into(),
            kind: "image",
            size: 10,
            modified_ms: 1000,
            created_ms: 1000,
            live: false,
            icloud: false,
            snapshot: false,
        };
        let key = cache_key(&e);
        assert_eq!(key.len(), 64);
        assert!(!key.contains("private"));
        assert_eq!(sanitize_name("../evil.jpg").as_deref(), Some("evil.jpg"));
        assert_eq!(sanitize_name(".."), None);
        assert_eq!(sanitize_name("a/b/c.png").as_deref(), Some("c.png"));
        let full = full_cache_path(&e);
        let file = full.file_name().unwrap().to_string_lossy();
        assert!(file.ends_with(".jpg"));
        assert!(!file.contains("private"));
    }
}
