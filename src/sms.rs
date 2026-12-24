//! SMS/MMS ("Messages") over phone service 204. Spec: `evidence-2026-10-20/sms-spec.md`.
//!
//! Every frame on service 204 carries a phone-side `MessageData`:
//! `{"ver":"5.0","cmd":N,"pId":110,"data":…}`. There is no thread concept on the wire: the phone
//! sends flat `MessageBean`s (last 10 days) and the PC groups them, here by counterpart address.
//! The phone only answers data requests once this PC is "enabled" for Messages (svc 100 `cmd 1018`
//! `enabled:true`); `cmd 18` (PC messages ready) enables it the first time a PC sends it.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{Context, Result};
use serde_json::{Value, json};
use tokio::sync::broadcast::error::RecvError;

use crate::server::Daemon;

pub const SERVICE_MESSAGE: i64 = 204;
/// Protocol id the phone checks (`pId != 110` → "not message related cmd").
pub const PID: i64 = 110;
/// Above 3.0 the phone wraps `cmd 11` in a `MessageSyncBean` and sends MMS without media data.
pub const VER: &str = "5.0";

/// Message kind (`type` in requests/beans).
pub const KIND_SMS: i64 = 1;
pub const KIND_MMS: i64 = 2;
/// `MessageBean.messageType`: 1 = received, 2 = sent.
pub const MSG_RECEIVED: i64 = 1;
pub const MSG_SENT: i64 = 2;

pub mod cmd {
    pub const GET_CONTACTS: i64 = 1;
    pub const CONTACTS: i64 = 2;
    pub const CONTACTS_CHANGED: i64 = 3;
    pub const SEND: i64 = 4;
    pub const SEND_ACCEPTED: i64 = 5;
    pub const SEND_RESULT: i64 = 6;
    pub const MESSAGES_CHANGED: i64 = 7;
    pub const SET_STATE: i64 = 8;
    pub const GET_MESSAGES: i64 = 10;
    pub const MESSAGES: i64 = 11;
    pub const GET_PHONE_NUMBER: i64 = 12;
    pub const PHONE_NUMBER: i64 = 13;
    pub const MESSAGES_DELETED: i64 = 14;
    pub const PERMISSION_REQUEST: i64 = 16;
    pub const PERMISSION: i64 = 17;
    pub const PC_READY: i64 = 18;
    pub const QUERY_PERMISSION: i64 = 20;
    pub const PERMISSION_STATE: i64 = 21;
    pub const GET_MMS_PARTS: i64 = 22;
    pub const MMS_PARTS: i64 = 23;
    pub const GET_CONTACTS_BY_ID: i64 = 24;
    pub const CONTACTS_BY_ID: i64 = 25;
    pub const CHECK_SEND: i64 = 26;
    pub const SEND_AVAILABILITY: i64 = 27;
    pub const GET_MESSAGES_PLUS: i64 = 28;
    pub const MESSAGES_PLUS: i64 = 29;
    pub const SETTINGS_REQUEST: i64 = 1016;
    /// Unsolicited status, arrives on svc 100 from srcServiceId 204.
    pub const USABLE_STATUS: i64 = 1018;
}

/// Wraps a payload in the phone's `MessageData` envelope.
pub fn request(cmd: i64, data: Option<Value>) -> Value {
    let mut v = json!({ "ver": VER, "cmd": cmd, "pId": PID });
    if let Some(d) = data {
        v["data"] = d;
    }
    v
}

/// All SMS (or MMS) of the last 10 days, in batches of 50 (`cmd 29`).
pub fn request_messages(kind: i64) -> Value {
    request(cmd::GET_MESSAGES_PLUS, Some(json!({ "type": kind, "count": 0 })))
}

/// Up to `count` newest messages of one kind in a single reply (`cmd 11`).
pub fn request_messages_limited(kind: i64, count: i64) -> Value {
    request(cmd::GET_MESSAGES, Some(json!({ "type": kind, "count": count })))
}

pub fn request_contacts() -> Value {
    request(cmd::GET_CONTACTS, None)
}

/// Tells the phone the PC's Messages UI is up; the first time per PC this enables Messages for it.
pub fn pc_ready() -> Value {
    request(cmd::PC_READY, None)
}

/// `MessageBean` for `cmd 4`. `medias` must be present: the phone iterates it unconditionally.
/// `sub_id` -1 = default SIM. The phone acks with `cmd 5 {requestId}`, then `cmd 6` with the result.
pub fn send_sms(request_id: i64, to: &[String], body: &str, sub_id: i64) -> Value {
    request(
        cmd::SEND,
        Some(json!({
            "requestId": request_id,
            "msgId": request_id,
            "subId": sub_id,
            "messageType": MSG_SENT,
            "toAddress": to,
            "body": body,
            "medias": [],
            "read": 1,
            "date": now_ms(),
        })),
    )
}

/// `cmd 8`: status 1 = read, 0 = unread. `kind` 1 = SMS, 2 = MMS.
pub fn mark_read(msg_id: i64, kind: i64, read: bool) -> Value {
    request(cmd::SET_STATE, Some(json!({ "msgId": msg_id, "status": i64::from(read), "type": kind })))
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_default()
}

/// One message as the PC keeps it.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Msg {
    pub id: i64,
    pub kind: i64,
    /// 1 received, 2 sent.
    pub message_type: i64,
    pub from: String,
    pub to: Vec<String>,
    pub body: String,
    pub date: i64,
    pub read: bool,
    pub sub_id: i64,
}

impl Msg {
    pub fn parse(kind: i64, b: &Value) -> Option<Self> {
        let int = |k: &str| b.get(k).and_then(Value::as_i64);
        let text = |k: &str| b.get(k).and_then(Value::as_str).unwrap_or_default().to_owned();
        let to = b
            .get("toAddress")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
            .unwrap_or_default();
        Some(Self {
            id: int("msgId")?,
            kind,
            message_type: int("messageType").unwrap_or(MSG_RECEIVED),
            from: text("fromAddress"),
            to,
            body: text("body"),
            date: int("date").unwrap_or_default(),
            read: int("read").unwrap_or(1) != 0,
            sub_id: int("subId").unwrap_or(-1),
        })
    }

    /// The other party: sender of a received message, first recipient of a sent one.
    pub fn counterpart(&self) -> &str {
        if self.message_type == MSG_SENT { self.to.first().map(String::as_str).unwrap_or("") } else { &self.from }
    }

    pub fn thread(&self) -> String {
        thread_key(self.counterpart())
    }
}

/// Conversation key: digits (with a leading `+` kept), last 10 digits for numbers so `+91…` and
/// local forms match; alphanumeric senders (e.g. "VM-BANK") are kept lowercased.
pub fn thread_key(addr: &str) -> String {
    let digits: String = addr.chars().filter(char::is_ascii_digit).collect();
    if digits.len() >= 6 && addr.chars().all(|c| c.is_ascii_digit() || " +-()".contains(c)) {
        digits[digits.len().saturating_sub(10)..].to_owned()
    } else {
        addr.trim().to_lowercase()
    }
}

#[derive(Debug, Default, serde::Serialize)]
pub struct SmsState {
    /// Latest usable status (`cmd 1018/17/21`): ver, enabled, granted, triggered, unreadCnt…
    pub usable: Option<Value>,
    /// Keyed by (kind, msgId).
    #[serde(skip)]
    pub messages: BTreeMap<(i64, i64), Msg>,
    /// thread key → contact name (from `cmd 2/3/25`).
    pub names: BTreeMap<String, String>,
    pub sims: Option<Value>,
    pub send_availability: Option<Value>,
    /// Recent `cmd 5`/`cmd 6` replies, newest first.
    pub send_results: Vec<Value>,
    /// Set when the messages or names kept in the local backup changed.
    #[serde(skip)]
    dirty: bool,
    /// Newly received live messages waiting for the collector to raise notifications.
    #[serde(skip)]
    new_inbound: Vec<Msg>,
}

/// Android package/label used for the synthetic notification raised for a new SMS/MMS (there is
/// no notification frame from the phone for Messages when the app is not on its PC show-list).
pub const NOTIFY_PKG: &str = "com.google.android.apps.messaging";
pub const NOTIFY_APP: &str = "Messages";
/// Synthetic notification keys start with this; [`reply_thread_from_key`] extracts the thread.
pub const NOTIFY_KEY_PREFIX: &str = "sms|";

/// Key of the notification raised for one message. It starts with `sms|` and ends with the
/// thread key so a reply can be routed back through `sms_send` without extra state.
pub fn notification_key(m: &Msg) -> String {
    format!("{NOTIFY_KEY_PREFIX}{}|{}|{}", m.kind, m.id, m.thread())
}

/// Conversation thread key carried by a synthetic SMS notification key, if `key` is one.
pub fn reply_thread_from_key(key: &str) -> Option<&str> {
    let mut parts = key.splitn(4, '|');
    if parts.next()? != "sms" {
        return None;
    }
    parts.next()?;
    parts.next()?;
    parts.next().filter(|t| !t.is_empty())
}

/// File name and schema version of the local SMS backup (`<state dir>/sms-cache.json`).
pub const CACHE_FILE: &str = "sms-cache.json";
const CACHE_VERSION: u32 = 1;

/// What the local backup stores: the messages and contact names needed to show the Messages
/// page immediately after a daemon restart. Live status flags (`usable`, send results) are not
/// restored, because they describe the current phone session and are refreshed on connect.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
struct CachedSms {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    messages: Vec<Msg>,
    #[serde(default)]
    names: BTreeMap<String, String>,
}

impl SmsState {
    pub fn enabled(&self) -> bool {
        self.usable.as_ref().and_then(|u| u.get("enabled")).and_then(Value::as_bool) == Some(true)
    }

    /// Folds one phone frame in. Returns true if it was a Messages frame.
    pub fn apply(&mut self, service_id: i64, d: &Value) -> bool {
        let c = d.get("cmd").and_then(Value::as_i64);
        if service_id == 100 && c == Some(cmd::USABLE_STATUS) {
            self.usable = Some(d.clone());
            return true;
        }
        if d.get("pId").and_then(Value::as_i64) != Some(PID) && service_id != SERVICE_MESSAGE {
            return false;
        }
        let data = d.get("data").cloned().unwrap_or(Value::Null);
        let kind_of = |v: &Value| v.get("type").and_then(Value::as_i64).unwrap_or(KIND_SMS);
        match c {
            Some(cmd::PERMISSION | cmd::PERMISSION_STATE) => self.usable = Some(data),
            // Older phones send a bare array; ver > 3 wraps it as MessageSyncBean{action:4,…}.
            Some(cmd::MESSAGES) => {
                match &data {
                    Value::Array(list) => self.upsert(KIND_SMS, list, true),
                    v => self.upsert(kind_of(v), bean_list(v), true),
                }
                self.dirty = true;
            }
            Some(cmd::MESSAGES_PLUS) => {
                let first = data.get("currentBatch").and_then(Value::as_i64).unwrap_or(1) <= 1;
                self.upsert(kind_of(&data), bean_list(&data), first);
                self.dirty = true;
            }
            Some(cmd::MESSAGES_CHANGED) => {
                let kind = kind_of(&data);
                let added = data.get("action").and_then(Value::as_i64) == Some(1);
                let mut arrived: Vec<Msg> = Vec::new();
                if added {
                    for m in bean_list(&data).iter().filter_map(|b| Msg::parse(kind, b)) {
                        let is_new = !self.messages.contains_key(&(kind, m.id))
                            && !arrived.iter().any(|x| x.kind == m.kind && x.id == m.id);
                        if is_new
                            && m.message_type == MSG_RECEIVED
                            && !m.body.trim().is_empty()
                        {
                            arrived.push(m);
                        }
                    }
                }
                self.upsert(kind, bean_list(&data), false);
                self.new_inbound.extend(arrived);
                self.dirty = true;
            }
            Some(cmd::MMS_PARTS) => {
                if let Value::Array(list) = &data {
                    self.upsert(KIND_MMS, list, false);
                    self.dirty = true;
                }
            }
            Some(cmd::MESSAGES_DELETED) => {
                let kind = kind_of(&data);
                let mut removed = false;
                for id in data.get("deleteList").and_then(Value::as_array).into_iter().flatten() {
                    let id = id.as_i64().or_else(|| id.as_str().and_then(|s| s.parse().ok()));
                    if let Some(id) = id {
                        removed |= self.messages.remove(&(kind, id)).is_some();
                    }
                }
                if removed {
                    self.dirty = true;
                }
            }
            Some(cmd::CONTACTS | cmd::CONTACTS_BY_ID) => {
                self.add_contacts(&data);
                self.dirty = true;
            }
            Some(cmd::CONTACTS_CHANGED) => {
                self.add_contacts(data.get("contactBeanList").unwrap_or(&Value::Null));
                self.dirty = true;
            }
            Some(cmd::PHONE_NUMBER) => self.sims = Some(data),
            Some(cmd::SEND_AVAILABILITY) => self.send_availability = Some(data),
            Some(cmd::SEND_ACCEPTED | cmd::SEND_RESULT) => {
                self.send_results.insert(0, json!({ "cmd": c, "data": data }));
                self.send_results.truncate(20);
            }
            _ => {}
        }
        true
    }

    /// Drains live inbound messages recorded by the last [`Self::apply`], for the notification
    /// pipeline. Full syncs (`cmd 11`/`29`) and sent messages never appear here.
    pub fn take_new_inbound(&mut self) -> Vec<Msg> {
        std::mem::take(&mut self.new_inbound)
    }

    /// Pending notification frame for one newly received message, shaped like a phone
    /// notification on service 5 so every front-end (macOS banner, Linux desktop notification and
    /// the recent-notifications list) shows it with the existing reply/OTP handling.
    pub fn notification_frame(&self, m: &Msg) -> Value {
        let thread = m.thread();
        let title = self
            .names
            .get(&thread)
            .filter(|n| !n.trim().is_empty())
            .cloned()
            .unwrap_or_else(|| m.counterpart().to_owned());
        json!({
            "version": "1.0",
            "key": notification_key(m),
            "event": 0,
            "type": 0,
            "actions": [
                { "action_id": 0, "action_name": "Reply", "remote_input": true }
            ],
            "data": {
                "package_name": NOTIFY_PKG,
                "apk_name": NOTIFY_APP,
                "title": title,
                "content": m.body,
                "priority": 1,
            }
        })
    }

    fn upsert(&mut self, kind: i64, list: &[Value], replace: bool) {
        if replace {
            self.messages.retain(|(k, _), _| *k != kind);
        }
        for m in list.iter().filter_map(|b| Msg::parse(kind, b)) {
            self.messages.insert((kind, m.id), m);
        }
    }

    fn add_contacts(&mut self, list: &Value) {
        for c in list.as_array().into_iter().flatten() {
            let Some(name) = c.get("name").and_then(Value::as_str).filter(|n| !n.is_empty()) else { continue };
            let phones = match c.get("phone") {
                Some(Value::Array(a)) => a.iter().filter_map(Value::as_str).collect(),
                Some(Value::String(s)) => vec![s.as_str()],
                _ => vec![],
            };
            for p in phones {
                self.names.insert(thread_key(p), name.to_owned());
            }
        }
    }

    /// Conversations, newest first.
    pub fn threads(&self) -> Vec<Value> {
        let mut by: BTreeMap<String, Vec<&Msg>> = BTreeMap::new();
        for m in self.messages.values() {
            by.entry(m.thread()).or_default().push(m);
        }
        let mut out: Vec<(i64, Value)> = by
            .into_iter()
            .map(|(key, msgs)| {
                let last = msgs.iter().max_by_key(|m| m.date).expect("non-empty group");
                let unread = msgs.iter().filter(|m| !m.read && m.message_type == MSG_RECEIVED).count();
                let v = json!({
                    "thread": key,
                    "address": last.counterpart(),
                    "name": self.names.get(&key),
                    "count": msgs.len(),
                    "unread": unread,
                    "last_body": last.body,
                    "last_date": last.date,
                });
                (last.date, v)
            })
            .collect();
        out.sort_by(|a, b| b.0.cmp(&a.0));
        out.into_iter().map(|(_, v)| v).collect()
    }

    /// One conversation, oldest first.
    pub fn thread(&self, key: &str) -> Vec<&Msg> {
        let key = thread_key(key);
        let mut v: Vec<&Msg> = self.messages.values().filter(|m| m.thread() == key).collect();
        v.sort_by_key(|m| m.date);
        v
    }

    pub fn snapshot(&self) -> Value {
        json!({
            "usable": self.usable,
            "enabled": self.enabled(),
            "message_count": self.messages.len(),
            "threads": self.threads(),
            "sims": self.sims,
            "send_availability": self.send_availability,
            "send_results": self.send_results,
        })
    }

    /// Serialises the local backup if messages or names changed since the last save.
    fn cache_bytes(&mut self) -> Option<Vec<u8>> {
        if !self.dirty {
            return None;
        }
        let cache = CachedSms {
            version: CACHE_VERSION,
            messages: self.messages.values().cloned().collect(),
            names: self.names.clone(),
        };
        match serde_json::to_vec(&cache) {
            Ok(bytes) => Some(bytes),
            Err(e) => {
                tracing::warn!("sms: serialising local cache failed: {e}");
                None
            }
        }
    }

    /// Replaces the in-memory messages and contact names with a loaded backup.
    fn apply_cache(&mut self, cache: CachedSms) {
        self.messages.clear();
        self.new_inbound.clear();
        for m in cache.messages {
            self.messages.insert((m.kind, m.id), m);
        }
        self.names = cache.names;
        self.dirty = false;
    }
}

/// Reads the local backup into `store()`. A missing file is fine (first run); a corrupt one is
/// ignored so the phone sync can rebuild it.
fn load_cache(path: &Path) -> Result<usize> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let cache: CachedSms = serde_json::from_slice(&bytes).context("parsing saved SMS cache")?;
    if cache.version > CACHE_VERSION {
        anyhow::bail!("unsupported saved SMS cache version {}", cache.version);
    }
    let count = cache.messages.len();
    store().lock().unwrap().apply_cache(cache);
    Ok(count)
}

/// Atomically writes the backup with owner-only permissions (message bodies and numbers are
/// personal data).
fn write_cache(path: &Path, data: &[u8]) -> Result<()> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    let file_name = path.file_name().and_then(|s| s.to_str()).unwrap_or(CACHE_FILE);
    let tmp = path.with_file_name(format!(".{file_name}.{}.part", std::process::id()));
    let result = (|| -> Result<()> {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)
            .context("creating temporary SMS cache")?;
        f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        f.write_all(data)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

fn bean_list(v: &Value) -> &[Value] {
    v.get("messageBeanList").and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[])
}

/// The daemon-wide store (the session loop only broadcasts frames; this keeps the latest data).
pub fn store() -> &'static Mutex<SmsState> {
    static STORE: OnceLock<Mutex<SmsState>> = OnceLock::new();
    STORE.get_or_init(Default::default)
}

/// Set by a sync request while Messages isn't enabled yet: re-request once the phone says enabled.
static PENDING_SYNC: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// A fresh request id for `cmd 4` (send SMS).
pub fn next_request_id() -> i64 {
    static NEXT_REQ: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(1);
    (std::process::id() as i64 % 1000) * 100_000
        + NEXT_REQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
}

/// Requests a full SMS sync (and contacts/SIM info), first telling the phone the PC is ready.
pub fn request_sync(daemon: &Daemon) {
    let enabled = store().lock().unwrap().enabled();
    let send = |d: Value| {
        let _ = daemon.to_phone.send((SERVICE_MESSAGE, d));
    };
    if !enabled {
        PENDING_SYNC.store(true, std::sync::atomic::Ordering::SeqCst);
        send(pc_ready());
    }
    send(request(cmd::GET_PHONE_NUMBER, None));
    send(request_contacts());
    send(request_messages(KIND_SMS));
}

/// Keeps `store()` up to date from `daemon.from_phone` and mirrors messages and contact names
/// to `<state dir>/sms-cache.json` so the next start can show them before the phone answers.
/// Called once (from the control server).
pub fn spawn_collector(daemon: Arc<Daemon>) {
    static STARTED: OnceLock<()> = OnceLock::new();
    if STARTED.set(()).is_err() {
        return;
    }
    let mut rx = daemon.from_phone.subscribe();
    let cache_path: PathBuf = daemon.session_dir.with_file_name(CACHE_FILE);
    match load_cache(&cache_path) {
        Ok(0) => {}
        Ok(n) => tracing::info!(messages = n, "sms: loaded saved cache"),
        Err(e) => tracing::warn!("sms: ignoring saved cache: {e:#}"),
    }
    tokio::spawn(async move {
        loop {
            match rx.recv().await {
                Ok((svc, data)) => {
                    let (became_enabled, to_save, arrived) = {
                        let mut st = store().lock().unwrap();
                        let was = st.enabled();
                        let applied = st.apply(svc, &data);
                        let became_enabled = applied && !was && st.enabled();
                        let bytes = if applied { st.cache_bytes() } else { None };
                        let arrived: Vec<Value> = if applied {
                            let msgs = st.take_new_inbound();
                            msgs.iter().map(|m| st.notification_frame(m)).collect()
                        } else {
                            Vec::new()
                        };
                        (became_enabled, bytes, arrived)
                    };
                    if let Some(bytes) = to_save {
                        match write_cache(&cache_path, &bytes) {
                            Ok(()) => store().lock().unwrap().dirty = false,
                            Err(e) => tracing::warn!("sms: saving local backup failed: {e:#}"),
                        }
                    }
                    if became_enabled && PENDING_SYNC.swap(false, std::sync::atomic::Ordering::SeqCst) {
                        request_sync(&daemon);
                    }
                    // New inbound SMS/MMS: raise a normal notification (with the existing OTP
                    // auto-copy + Copy OTP fallback and inline reply on the front-ends). DND
                    // drops it before anything reaches the Notification Center or status list.
                    for frame in arrived {
                        if daemon.dnd() {
                            continue;
                        }
                        let service = crate::notifications::SERVICE_NOTIFY;
                        daemon.status.apply(service, &frame);
                        if let Some(n) = daemon.notifier.get() {
                            n.handle(service, &frame).await;
                        }
                    }
                }
                Err(RecvError::Lagged(n)) => tracing::warn!(n, "sms: skipped phone frames"),
                Err(RecvError::Closed) => return,
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_shapes() {
        assert_eq!(request_messages(1), json!({"ver":"5.0","cmd":28,"pId":110,"data":{"type":1,"count":0}}));
        assert_eq!(request_messages_limited(1, 50)["data"], json!({"type":1,"count":50}));
        assert_eq!(pc_ready(), json!({"ver":"5.0","cmd":18,"pId":110}));
        assert_eq!(mark_read(42, 1, true), json!({"ver":"5.0","cmd":8,"pId":110,"data":{"msgId":42,"status":1,"type":1}}));
        let s = send_sms(7, &["+911234567890".into()], "hi", -1);
        assert_eq!(s["cmd"], 4);
        let d = &s["data"];
        assert_eq!(d["requestId"], 7);
        assert_eq!(d["toAddress"], json!(["+911234567890"]));
        assert_eq!(d["body"], "hi");
        assert_eq!(d["medias"], json!([]));
        assert_eq!(d["subId"], -1);
        assert_eq!(d["messageType"], 2);
    }

    fn bean(id: i64, mt: i64, from: &str, to: &str, body: &str, date: i64, read: i64) -> Value {
        json!({"msgId":id,"messageType":mt,"fromAddress":from,"toAddress":[to],"body":body,"date":date,"read":read,"subId":1})
    }

    #[test]
    fn sync_threads_and_updates() {
        let mut st = SmsState::default();
        assert!(st.apply(100, &json!({"cmd":1018,"ver":"5.0","enabled":false,"granted":true,"unreadCnt":1})));
        assert!(!st.enabled());
        let batch1 = json!({"ver":"5.0","cmd":29,"pId":110,"data":{"action":4,"type":1,"totalCount":3,"currentBatch":1,"totalBatches":1,
            "messageBeanList":[
                bean(1,1,"+1 555 555 0123","+910000000000","hello",1000,1),
                bean(2,2,"+910000000000","5555550123","hey back",2000,1),
                bean(3,1,"VM-BANK","+910000000000","otp 1234",3000,0)]}});
        assert!(st.apply(204, &batch1));
        let threads = st.threads();
        assert_eq!(threads.len(), 2);
        assert_eq!(threads[0]["thread"], "vm-bank");
        assert_eq!(threads[0]["unread"], 1);
        assert_eq!(threads[1]["thread"], "5555550123");
        assert_eq!(threads[1]["count"], 2);
        assert_eq!(threads[1]["last_body"], "hey back");
        let conv = st.thread("+15555550123");
        assert_eq!(conv.iter().map(|m| m.id).collect::<Vec<_>>(), vec![1, 2]);

        // Incremental add (cmd 7 action 1), then delete (cmd 14).
        st.apply(204, &json!({"ver":"5.0","cmd":7,"pId":110,"data":{"action":1,"type":1,"messageBeanList":[bean(4,1,"5555550123","x","new",4000,0)]}}));
        assert_eq!(st.thread("5555550123").len(), 3);
        st.apply(204, &json!({"ver":"5.0","cmd":14,"pId":110,"data":{"type":1,"deleteList":["3"]}}));
        assert_eq!(st.threads().len(), 1);

        // Contacts name the thread; send results are kept.
        st.apply(204, &json!({"ver":"5.0","cmd":2,"pId":110,"data":[{"id":5,"name":"Mum","phone":["+1 555-555-0123"]}]}));
        assert_eq!(st.threads()[0]["name"], "Mum");
        st.apply(204, &json!({"ver":"5.0","cmd":6,"pId":110,"data":{"requestId":7,"msgId":7,"type":1,"status":0,"code":0}}));
        assert_eq!(st.send_results[0]["data"]["requestId"], 7);

        // Usable status flip.
        st.apply(204, &json!({"ver":"5.0","cmd":21,"pId":110,"data":{"granted":true,"enabled":true,"triggered":true}}));
        assert!(st.enabled());
        // Unrelated frames are ignored.
        assert!(!st.apply(25, &json!({"cmd":1,"battery":50})));
    }

    #[test]
    fn inbound_changes_raise_notification_frames() {
        let mut st = SmsState::default();
        // Historical syncs and contact updates never raise notifications.
        st.apply(204, &json!({"ver":"5.0","cmd":29,"pId":110,"data":{"action":4,"type":1,"totalCount":1,"currentBatch":1,"totalBatches":1,
            "messageBeanList":[bean(1,1,"+1 555 555 0123","x","old code 1111",1000,0)]}}));
        assert!(st.take_new_inbound().is_empty());
        st.apply(204, &json!({"ver":"5.0","cmd":2,"pId":110,"data":[{"id":5,"name":"Mum","phone":["+1 555-555-0123"]}]}));

        // A live added inbound SMS becomes one notification frame with Reply + contact title.
        let added = json!({"ver":"5.0","cmd":7,"pId":110,"data":{"action":1,"type":1,
            "messageBeanList":[bean(2,1,"+1 555 555 0123","x","Your OTP is 123456",2000,0)]}});
        assert!(st.apply(204, &added));
        let msgs = st.take_new_inbound();
        assert_eq!(msgs.len(), 1);
        let frame = st.notification_frame(&msgs[0]);
        assert_eq!(frame["key"], "sms|1|2|5555550123");
        assert_eq!(frame["data"]["title"], "Mum");
        assert_eq!(frame["data"]["content"], "Your OTP is 123456");
        assert_eq!(frame["data"]["apk_name"], "Messages");
        assert_eq!(frame["actions"][0]["remote_input"], true);
        assert_eq!(reply_thread_from_key(frame["key"].as_str().unwrap()), Some("5555550123"));

        // Repeated pushes, outgoing messages and updates don't notify again.
        st.apply(204, &added);
        assert!(st.take_new_inbound().is_empty());
        st.apply(204, &json!({"ver":"5.0","cmd":7,"pId":110,"data":{"action":1,"type":1,
            "messageBeanList":[bean(3,2,"5555550123","x","out",3000,1)]}}));
        assert!(st.take_new_inbound().is_empty());
        st.apply(204, &json!({"ver":"5.0","cmd":7,"pId":110,"data":{"action":3,"type":1,
            "messageBeanList":[bean(4,1,"5555550123","x","edited",4000,0)]}}));
        assert!(st.take_new_inbound().is_empty());
    }

    #[test]
    fn legacy_bare_list_and_full_resync_replace() {
        let mut st = SmsState::default();
        st.apply(204, &json!({"cmd":11,"pId":110,"data":[bean(1,1,"123456789","me","a",1,1)]}));
        assert_eq!(st.messages.len(), 1);
        st.apply(204, &json!({"cmd":11,"pId":110,"data":{"action":4,"type":1,"messageBeanList":[bean(9,1,"123456789","me","b",2,1)]}}));
        assert_eq!(st.messages.keys().copied().collect::<Vec<_>>(), vec![(1, 9)]);
    }

    #[test]
    fn local_cache_roundtrip_and_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("smartconnect-sms-cache-{}-{}", std::process::id(), now_ms()));
        let path = dir.join(CACHE_FILE);
        let mut st = SmsState::default();
        st.apply(204, &json!({"ver":"5.0","cmd":2,"pId":110,"data":[{"id":5,"name":"Mum","phone":["+1 555-555-0123"]}]}));
        st.apply(204, &json!({"ver":"5.0","cmd":29,"pId":110,"data":{"action":4,"type":1,"totalCount":2,"currentBatch":1,"totalBatches":1,
            "messageBeanList":[
                bean(1,1,"+1 555 555 0123","+910000000000","hello",1000,1),
                bean(2,2,"+910000000000","5555550123","hey back",2000,1)]}}));
        let bytes = st.cache_bytes().expect("changed state should be saved");
        write_cache(&path, &bytes).unwrap();
        st.dirty = false;
        assert!(st.cache_bytes().is_none());

        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let loaded: CachedSms = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let mut restored = SmsState::default();
        restored.apply_cache(loaded);
        assert_eq!(restored.threads(), st.threads());
        assert_eq!(restored.thread("5555550123").len(), 2);
        assert_eq!(restored.threads()[0]["name"], "Mum");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
