//! Server for sending files to the phone over the Smart Connect **fex** protocol.
//!
//! Mirrors the phone's own Go sender server (`docs/protocol/file-exchange.md` §3):
//!
//! 1. Pack the selected files into a temporary Store-only streaming zip (and retain the source
//!    paths so direct `/downloadFile` mode works too).
//! 2. Generate a fresh self-signed TLS certificate (`SHA-256(DER)` lowercase hex fingerprint) and
//!    listen on a random LAN port in `[50000, 59999]` (falling back to OS port `0`).
//! 3. Serve:
//!    - `GET /websocket` — sends `versionNegotiation` and `sendRequest`, acknowledges `status`
//!      frames, and completes when the phone reports type 1 (complete) or 2/3 (failed);
//!    - `GET /download?taskId=<id>[&token=<token>]` — streams the zip (`Accept-Ranges: bytes`,
//!      honours single `Range` requests with `206 Partial Content`);
//!    - `GET /downloadFile?taskId=<id>[&token=<token>]&index=<n>` — streams one file directly.
//!
//! Filenames, paths and tokens are never logged.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use futures_util::{SinkExt, StreamExt};
use rand::RngCore;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use tokio_rustls::rustls::{self, ServerConfig};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::Role;
use tracing::{debug, info, warn};

use crate::frame::{self, FileEntry, Frame, Kind, Name, SendRequest, Status, VersionNegotiation};
use crate::tls;
use crate::zip::{self, ZipSource};

/// Default cap on total uncompressed bytes in a single outgoing transfer.
pub const DEFAULT_MAX_BYTES: u64 = 256 * 1024 * 1024;
/// Default cap on file count in a single outgoing transfer.
pub const MAX_FILES: usize = 2048;
/// How long an offered server stays alive waiting for the phone to pull.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(300);
/// Largest HTTP request head accepted from the peer.
const MAX_REQUEST_HEAD: usize = 16 * 1024;

/// One file ready to be served by the fex sender.
#[derive(Debug, Clone)]
pub struct OutgoingFile {
    /// Relative name advertised to the phone (use `/` separators).
    pub name: String,
    /// Local path on disk.
    pub path: PathBuf,
    /// Byte size on disk.
    pub size: u64,
    /// Best-effort MIME type.
    pub mime_type: String,
}

/// Terminal outcome of an outgoing fex transfer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The phone reported `status` type 1 (complete).
    Complete,
    /// The phone reported `status` type 2/3 (failed).
    Failed(String),
    /// The server hit its lifetime timeout before the phone finished.
    TimedOut,
}

/// Advertised coordinates for the service 2 `FileExSendData` frame.
#[derive(Debug, Clone)]
pub struct OfferInfo {
    pub task_id: String,
    pub port: u16,
    pub fingerprint: String,
    pub token: String,
    pub file_count: usize,
    pub total_bytes: u64,
    pub zip_size: u64,
    pub file_names: Vec<String>,
}

/// A prepared outgoing transfer: its TCP listener is already bound and ready before the caller
/// sends the service 2 advert to the phone.
pub struct PreparedTransfer {
    pub info: OfferInfo,
    listener: TcpListener,
    acceptor: TlsAcceptor,
    state: Arc<TransferState>,
    done_rx: Mutex<Option<oneshot::Receiver<Outcome>>>,
    done_tx: Arc<Mutex<Option<oneshot::Sender<Outcome>>>>,
}

struct TransferState {
    task_id: String,
    sender_id: String,
    sender_name: String,
    files: Vec<OutgoingFile>,
    zip_path: PathBuf,
    zip_size: u64,
}

impl Drop for TransferState {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.zip_path);
    }
}

/// Prepares an outgoing fex transfer on `bind_ip` (use `0.0.0.0` for LAN reachability).
/// Creates the temp zip archive, generates an ephemeral TLS cert, and binds the listening port.
pub async fn prepare(
    files: Vec<OutgoingFile>,
    sender_id: String,
    sender_name: String,
    bind_ip: IpAddr,
    prefer_port_range: bool,
) -> Result<PreparedTransfer> {
    if files.is_empty() {
        bail!("no files to send");
    }
    if files.len() > MAX_FILES {
        bail!("too many files ({}; limit {MAX_FILES})", files.len());
    }
    let total_bytes: u64 = files.iter().map(|f| f.size).sum();
    if total_bytes > DEFAULT_MAX_BYTES {
        let limit_mb = DEFAULT_MAX_BYTES / (1024 * 1024);
        bail!("selection is over the {limit_mb} MB transfer limit (split it into smaller transfers)");
    }

    let task_id = format!("TASK{}", random_hex(8).to_ascii_uppercase());
    let token = random_b64(32);
    let zip_path = std::env::temp_dir().join(format!("smartconnect-fex-send-{}-{}.zip", std::process::id(), task_id));
    let sources: Vec<ZipSource> = files
        .iter()
        .map(|f| ZipSource { name: f.name.clone(), path: f.path.clone() })
        .collect();
    let zip_path_build = zip_path.clone();
    let zip_size = match tokio::task::spawn_blocking(move || zip::write_store_zip(&zip_path_build, &sources)).await {
        Ok(Ok(sz)) => sz,
        Ok(Err(e)) => {
            let _ = std::fs::remove_file(&zip_path);
            return Err(e);
        }
        Err(e) => {
            let _ = std::fs::remove_file(&zip_path);
            return Err(e).context("zip writer task");
        }
    };

    // Ephemeral self-signed TLS cert (CN=Lenovo matches the phone's own fex cert shape).
    let key = rcgen::KeyPair::generate().context("generating fex server key")?;
    let cert = rcgen::CertificateParams::new(vec!["Lenovo".to_owned()])
        .context("creating fex cert params")?
        .self_signed(&key)
        .context("signing fex server cert")?;
    let der: CertificateDer<'static> = cert.der().clone();
    let fingerprint = tls::fingerprint(der.as_ref());
    let mut tls_cfg = ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()
        .context("selecting TLS versions")?
        .with_no_client_auth()
        .with_single_cert(vec![der], PrivatePkcs8KeyDer::from(key.serialize_der()).into())
        .context("configuring fex server TLS")?;
    // Force HTTP/1.1 so WebSocket upgrades work cleanly.
    tls_cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    let acceptor = TlsAcceptor::from(Arc::new(tls_cfg));

    let listener = bind_listener(bind_ip, prefer_port_range).await?;
    let port = listener.local_addr()?.port();

    let info = OfferInfo {
        task_id: task_id.clone(),
        port,
        fingerprint,
        token,
        file_count: files.len(),
        total_bytes,
        zip_size,
        file_names: files.iter().map(|f| f.name.clone()).collect(),
    };
    let state = Arc::new(TransferState {
        task_id,
        sender_id,
        sender_name,
        files,
        zip_path,
        zip_size,
    });
    let (done_tx, done_rx) = oneshot::channel();
    Ok(PreparedTransfer {
        info,
        listener,
        acceptor,
        state,
        done_rx: Mutex::new(Some(done_rx)),
        done_tx: Arc::new(Mutex::new(Some(done_tx))),
    })
}

impl PreparedTransfer {
    /// Serves the prepared transfer until the phone reports completion/failure or `timeout` elapses.
    pub async fn run(self, timeout: Duration) -> Outcome {
        let mut rx = self.done_rx.lock().unwrap().take();
        let listener = self.listener;
        let acceptor = self.acceptor;
        let state = self.state;
        let done_tx = self.done_tx;

        let port = listener.local_addr().map(|a| a.port()).unwrap_or(0);
        let accept_loop = async {
            loop {
                match listener.accept().await {
                    Ok((tcp, peer)) => {
                        let _ = tcp.set_nodelay(true);
                        let acceptor = acceptor.clone();
                        let state = state.clone();
                        let done_tx = done_tx.clone();
                        tokio::spawn(async move {
                            if let Err(e) = handle_connection(tcp, peer, acceptor, state, done_tx).await {
                                warn!("fex-send: connection ended: {e:#}");
                            }
                        });
                    }
                    Err(e) => {
                        warn!("fex-send: accept error: {e:#}");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
            }
        };

        let outcome = if let Some(ref mut rx) = rx {
            tokio::select! {
                res = rx => res.unwrap_or(Outcome::TimedOut),
                _ = accept_loop => Outcome::TimedOut,
                _ = tokio::time::sleep(timeout) => Outcome::TimedOut,
            }
        } else {
            Outcome::TimedOut
        };
        info!(?outcome, port, "fex-send: finished");
        outcome
    }
}

async fn bind_listener(bind_ip: IpAddr, prefer_range: bool) -> Result<TcpListener> {
    if prefer_range {
        let start = 50_000u16 + (rand::random::<u16>() % 10_000);
        for offset in 0..32u16 {
            let port = 50_000 + ((start - 50_000 + offset) % 10_000);
            if let Ok(l) = TcpListener::bind(SocketAddr::new(bind_ip, port)).await {
                return Ok(l);
            }
        }
    }
    if let Ok(l) = TcpListener::bind(SocketAddr::new(bind_ip, 0)).await {
        return Ok(l);
    }
    TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0))
        .await
        .context("binding fex server listener")
}

async fn handle_connection(
    tcp: TcpStream,
    _peer: SocketAddr,
    acceptor: TlsAcceptor,
    state: Arc<TransferState>,
    done_tx: Arc<Mutex<Option<oneshot::Sender<Outcome>>>>,
) -> Result<()> {
    let mut stream = tokio::time::timeout(Duration::from_secs(15), acceptor.accept(tcp))
        .await
        .context("TLS accept timeout")?
        .context("TLS accept")?;

    let head = read_http_head(&mut stream).await?;
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default();
    let target = parts.next().unwrap_or_default();
    if method != "GET" {
        let _ = write_simple(&mut stream, 405, "Method Not Allowed", "text/plain", b"method not allowed").await;
        return Ok(());
    }
    let headers: Vec<(String, String)> = lines
        .filter(|l| !l.is_empty())
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_owned()))
        .collect();
    let header = |name: &str| headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str());

    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p, q),
        None => (target, ""),
    };

    match path {
        "/websocket" => {
            info!(target = "/websocket", "fex-send: peer connected");
            let Some(ws_key) = header("sec-websocket-key") else {
                let _ = write_simple(&mut stream, 400, "Bad Request", "text/plain", b"missing Sec-WebSocket-Key").await;
                return Ok(());
            };
            let accept = derive_accept_key(ws_key.as_bytes());
            let resp = format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
            );
            stream.write_all(resp.as_bytes()).await?;
            stream.flush().await?;
            let ws = WebSocketStream::from_raw_socket(stream, Role::Server, None).await;
            handle_ws(ws, state, done_tx).await
        }
        "/download" => {
            info!(target = "/download", "fex-send: peer requested zip");
            let task_id = query_param(query, "taskId").unwrap_or_default();
            if task_id != state.task_id {
                let body = format!("download -> taskId {task_id} does not exist!");
                let _ = write_simple(&mut stream, 200, "OK", "text/plain; charset=utf-8", body.as_bytes()).await;
                return Ok(());
            }
            serve_file(&mut stream, &state.zip_path, state.zip_size, "application/zip", header("range")).await
        }
        "/downloadFile" => {
            info!(target = "/downloadFile", "fex-send: peer requested direct file");
            let task_id = query_param(query, "taskId").unwrap_or_default();
            let index = query_param(query, "index").and_then(|s| s.parse::<usize>().ok());
            match index.and_then(|i| state.files.get(i)) {
                Some(file) if task_id == state.task_id => {
                    serve_file(&mut stream, &file.path, file.size, &file.mime_type, header("range")).await
                }
                _ => {
                    let body = format!("download -> taskId {task_id} does not exist!");
                    let _ = write_simple(&mut stream, 200, "OK", "text/plain; charset=utf-8", body.as_bytes()).await;
                    Ok(())
                }
            }
        }
        _ => {
            let _ = write_simple(&mut stream, 404, "Not Found", "text/plain; charset=utf-8", b"404 page not found\n").await;
            Ok(())
        }
    }
}

async fn handle_ws<S>(
    mut ws: WebSocketStream<S>,
    state: Arc<TransferState>,
    done_tx: Arc<Mutex<Option<oneshot::Sender<Outcome>>>>,
) -> Result<()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let vn = serde_json::to_string(&VersionNegotiation { version: frame::VERSION })?;
    ws.send(Message::text(Frame::action("Server1001", Name::VersionNegotiation, Some(vn)).to_string())).await?;

    let mut sent_offer = false;
    while let Some(msg) = ws.next().await {
        let text = match msg {
            Ok(Message::Text(t)) => t,
            Ok(Message::Close(_)) => break,
            Ok(_) => continue,
            Err(e) => return Err(e).context("reading fex-send WebSocket"),
        };
        let f = match Frame::parse(&text) {
            Ok(f) => f,
            Err(e) => {
                debug!("fex-send: ignoring frame: {e:#}");
                continue;
            }
        };
        match (f.kind, f.name) {
            (Kind::Ack, Name::VersionNegotiation) if !sent_offer => {
                sent_offer = true;
                let file_entries: Vec<FileEntry> = state
                    .files
                    .iter()
                    .enumerate()
                    .map(|(i, file)| FileEntry {
                        name: file.name.clone(),
                        mime_type: file.mime_type.clone(),
                        size: file.size,
                        dir: false,
                        index: i as i64,
                    })
                    .collect();
                let first_name = state.files.first().map(|f| f.name.clone()).unwrap_or_default();
                let req = SendRequest {
                    id: state.task_id.clone(),
                    sender_id: state.sender_id.clone(),
                    sender_name: state.sender_name.clone(),
                    file_name: first_name,
                    file_count: state.files.len() as u64,
                    mime_type: "*/*".to_owned(),
                    total_size: state.zip_size,
                    files: file_entries,
                };
                let body = serde_json::to_string(&req)?;
                ws.send(Message::text(Frame::action("Server1002", Name::SendRequest, Some(body)).to_string()))
                    .await?;
                debug!(files = state.files.len(), bytes = state.zip_size, "fex-send: sent sendRequest");
            }
            (Kind::Ack, Name::SendRequest) => {
                debug!("fex-send: phone acked sendRequest");
            }
            (Kind::Action, Name::Status) => {
                let st: Option<Status> = f.json().ok();
                let ack = Frame::ack(&f.id, Name::Status, None).to_string();
                let _ = ws.send(Message::text(ack)).await;
                if let Some(st) = st {
                    match st.kind {
                        frame::STATUS_COMPLETE => {
                            finish(&done_tx, Outcome::Complete);
                            let _ = ws.close(None).await;
                            return Ok(());
                        }
                        frame::STATUS_FAILED | 3 => {
                            let reason = if st.reason.is_empty() {
                                "phone rejected or failed the transfer".to_owned()
                            } else {
                                st.reason
                            };
                            finish(&done_tx, Outcome::Failed(reason));
                            let _ = ws.close(None).await;
                            return Ok(());
                        }
                        _ => {
                            debug!(kind = st.kind, "fex-send: transfer status update");
                        }
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn finish(done_tx: &Mutex<Option<oneshot::Sender<Outcome>>>, outcome: Outcome) {
    if let Some(tx) = done_tx.lock().unwrap().take() {
        let _ = tx.send(outcome);
    }
}

async fn read_http_head<S: tokio::io::AsyncRead + Unpin>(stream: &mut S) -> Result<String> {
    let mut buf = Vec::with_capacity(1024);
    let mut b = [0u8; 1];
    while !buf.ends_with(b"\r\n\r\n") {
        if buf.len() >= MAX_REQUEST_HEAD {
            bail!("HTTP request head too large");
        }
        if stream.read(&mut b).await? == 0 {
            bail!("connection closed before HTTP request head");
        }
        buf.push(b[0]);
    }
    String::from_utf8(buf).context("HTTP request head is not UTF-8")
}

async fn write_simple<S: tokio::io::AsyncWrite + Unpin>(
    stream: &mut S,
    status: u16,
    reason: &str,
    content_type: &str,
    body: &[u8],
) -> Result<()> {
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(body).await?;
    stream.flush().await?;
    let _ = stream.shutdown().await;
    Ok(())
}

async fn serve_file<S: tokio::io::AsyncWrite + Unpin>(
    stream: &mut S,
    path: &Path,
    total_size: u64,
    content_type: &str,
    range_header: Option<&str>,
) -> Result<()> {
    let (start, end, partial) = match range_header.and_then(|r| parse_range(r, total_size)) {
        Some((s, e)) => (s, e, true),
        None => (0, total_size.saturating_sub(1), false),
    };
    let length = if total_size == 0 { 0 } else { end - start + 1 };

    let head = if partial {
        format!(
            "HTTP/1.1 206 Partial Content\r\nContent-Type: {content_type}\r\nAccept-Ranges: bytes\r\nContent-Range: bytes {start}-{end}/{total_size}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n"
        )
    } else {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nAccept-Ranges: bytes\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n"
        )
    };
    stream.write_all(head.as_bytes()).await?;

    if length > 0 {
        let mut f = File::open(path)?;
        f.seek(SeekFrom::Start(start))?;
        let mut remaining = length;
        let mut buf = vec![0u8; 64 * 1024];
        while remaining > 0 {
            let want = buf.len().min(remaining as usize);
            let n = f.read(&mut buf[..want])?;
            if n == 0 {
                break;
            }
            stream.write_all(&buf[..n]).await?;
            remaining -= n as u64;
        }
    }
    stream.flush().await?;
    let _ = stream.shutdown().await;
    Ok(())
}

/// Parses a single HTTP `Range: bytes=start-end` header against `total`.
fn parse_range(header: &str, total: u64) -> Option<(u64, u64)> {
    if total == 0 {
        return None;
    }
    let spec = header.trim().strip_prefix("bytes=")?;
    if spec.contains(',') {
        return None;
    }
    let (a, b) = spec.split_once('-')?;
    let a = a.trim();
    let b = b.trim();
    if a.is_empty() {
        let suffix = b.parse::<u64>().ok()?;
        if suffix == 0 {
            return None;
        }
        let start = total.saturating_sub(suffix);
        return Some((start, total - 1));
    }
    let start = a.parse::<u64>().ok()?;
    if start >= total {
        return None;
    }
    let end = if b.is_empty() {
        total - 1
    } else {
        b.parse::<u64>().ok()?.min(total - 1)
    };
    (start <= end).then_some((start, end))
}

fn query_param(query: &str, name: &str) -> Option<String> {
    for part in query.split('&') {
        if let Some((k, v)) = part.split_once('=') {
            if k == name {
                return Some(percent_decode(v));
            }
        }
    }
    None
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
                && let Ok(val) = u8::from_str_radix(hex, 16)
            {
                out.push(val);
                i += 3;
                continue;
            }
        } else if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    rand::thread_rng().fill_bytes(&mut buf);
    hex::encode(buf)
}

fn random_b64(bytes: usize) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut buf = vec![0u8; bytes];
    rand::thread_rng().fill_bytes(&mut buf);
    let mut out = String::with_capacity((bytes + 2) / 3 * 4);
    for chunk in buf.chunks(3) {
        let b0 = chunk[0] as usize;
        let b1 = if chunk.len() > 1 { chunk[1] as usize } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as usize } else { 0 };
        out.push(TABLE[b0 >> 2] as char);
        out.push(TABLE[((b0 & 0x03) << 4) | (b1 >> 4)] as char);
        out.push(if chunk.len() > 1 { TABLE[((b1 & 0x0f) << 2) | (b2 >> 6)] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[b2 & 0x3f] as char } else { '=' });
    }
    out
}

/// Best-effort MIME type from a file's extension.
pub fn guess_mime(path: &Path) -> &'static str {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or_default().to_ascii_lowercase();
    match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "heic" | "heif" => "image/heic",
        "svg" => "image/svg+xml",
        "mp4" | "m4v" => "video/mp4",
        "mov" => "video/quicktime",
        "webm" => "video/webm",
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "wav" => "audio/wav",
        "pdf" => "application/pdf",
        "txt" | "md" | "log" => "text/plain",
        "json" => "application/json",
        "zip" => "application/zip",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::{self, Offer};
    use crate::zip;

    #[test]
    fn parses_ranges_and_query_params() {
        assert_eq!(parse_range("bytes=0-9", 100), Some((0, 9)));
        assert_eq!(parse_range("bytes=50-", 100), Some((50, 99)));
        assert_eq!(parse_range("bytes=-10", 100), Some((90, 99)));
        assert_eq!(parse_range("bytes=90-500", 100), Some((90, 99)));
        assert_eq!(parse_range("bytes=100-105", 100), None);
        assert_eq!(parse_range("bytes=0-1,2-3", 100), None);
        assert_eq!(query_param("taskId=T1&token=a%2Bb%2Fc%3D", "token").as_deref(), Some("a+b/c="));
    }

    #[tokio::test]
    async fn server_round_trips_with_fex_client() {
        let dir = std::env::temp_dir().join(format!("smartconnect-fex-server-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let f1 = dir.join("hello.txt");
        let f2 = dir.join("pic.png");
        let png = [b"\x89PNG\r\n\x1a\n".as_slice(), &[7u8; 32]].concat();
        std::fs::write(&f1, b"hello phone").unwrap();
        std::fs::write(&f2, &png).unwrap();

        let files = vec![
            OutgoingFile { name: "hello.txt".into(), path: f1, size: 11, mime_type: "text/plain".into() },
            OutgoingFile { name: "pic.png".into(), path: f2, size: png.len() as u64, mime_type: "image/png".into() },
        ];
        let prepared = prepare(files, "pc-id".into(), "My Mac".into(), IpAddr::V4(Ipv4Addr::LOCALHOST), false)
            .await
            .unwrap();
        let offer = Offer {
            host: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: prepared.info.port,
            fingerprint: prepared.info.fingerprint.clone(),
            token: prepared.info.token.clone(),
        };
        let zip_path = prepared.state.zip_path.clone();
        let server_task = tokio::spawn(prepared.run(Duration::from_secs(10)));

        let pulled = client::pull(&offer, client::DEFAULT_MAX_BYTES).await.unwrap();
        let entries = zip::read_all(&pulled.archive).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name, "hello.txt");
        assert_eq!(entries[0].data, b"hello phone");
        assert_eq!(entries[1].name, "pic.png");
        assert_eq!(entries[1].data, png);

        let outcome = server_task.await.unwrap();
        assert_eq!(outcome, Outcome::Complete);
        assert!(!zip_path.exists(), "temp zip should be removed after completion");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn server_serves_direct_download_file_and_range() {
        let dir = std::env::temp_dir().join(format!("smartconnect-fex-range-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let f1 = dir.join("data.bin");
        std::fs::write(&f1, b"0123456789abcdef").unwrap();

        let files = vec![OutgoingFile {
            name: "data.bin".into(),
            path: f1,
            size: 16,
            mime_type: "application/octet-stream".into(),
        }];
        let prepared = prepare(files, "pc-id".into(), "My Mac".into(), IpAddr::V4(Ipv4Addr::LOCALHOST), false)
            .await
            .unwrap();
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), prepared.info.port);
        let cfg = tls::client_config(&prepared.info.fingerprint).unwrap();
        let task_id = prepared.info.task_id.clone();
        let server_task = tokio::spawn(prepared.run(Duration::from_secs(10)));

        // Direct /downloadFile with Range header.
        let mut s = tls::connect(addr, cfg).await.unwrap();
        let req = format!(
            "GET /downloadFile?taskId={task_id}&index=0 HTTP/1.1\r\nHost: {addr}\r\nRange: bytes=4-9\r\nConnection: close\r\n\r\n"
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let mut resp = Vec::new();
        s.read_to_end(&mut resp).await.unwrap();
        let text = String::from_utf8_lossy(&resp);
        assert!(text.starts_with("HTTP/1.1 206 Partial Content\r\n"), "{text}");
        assert!(text.contains("Content-Range: bytes 4-9/16\r\n"), "{text}");
        assert!(text.ends_with("456789"), "{text}");

        server_task.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
