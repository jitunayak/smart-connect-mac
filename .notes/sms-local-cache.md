# Local SMS backup for fast Messages loading

## What

- **Persistent backup:** the daemon saves messages and contact names to
  `<state dir>/sms-cache.json` after each phone update (atomic write, mode 0600) and loads the file
  when the SMS collector starts, before the control socket answers. Live phone-session fields
  (`usable`, send results, availability) are not restored; the phone refreshes them on connect.
- **Instant and offline Messages UI:** the macOS **Messages** page and menu-bar panel show saved
  conversations immediately after a daemon restart and while the phone is disconnected. The
  composer is disabled offline.
- **Cache-only polling:** `sms_threads` and `sms_thread` gained an optional `"sync"` flag
  (default `true` for compatibility). `"sync": false` returns the local cache without sending
  anything to the phone. The UI's 5-second timer and thread selection use cache-only reads; the
  Refresh button, initial appear, reconnect and post-send reads request a phone sync. Both commands
  now also work while offline, returning cached data instead of `phone not connected`.

## How

- `src/sms.rs`: `Msg` is serialisable both ways; `SmsState` tracks a `dirty` flag for persisted
  fields and builds the `CachedSms {version, messages, names}` snapshot. `spawn_collector` loads
  `sms-cache.json` from `daemon.session_dir`'s parent, subscribes to `from_phone`, saves dirty
  snapshots through a 0600 temp file + rename, and logs only counts/errors (never bodies).
- `src/control.rs`: `sms_threads`/`sms_thread` read the cache even without a phone and only call
  `request_sync` / send `GET_MESSAGES_PLUS` when `sync` is true and the daemon is connected;
  `sms_send`/`sms_mark_read` still require a session.
- `macapp/SmartConnectApp.swift`: `MessagesView` and `MenuMessagesSection` pass `sync` flags and
  don't hide cached conversations when disconnected; read-marking is skipped offline;
  `NotificationBridge.codeFromMessages` uses `"sync": false` so OTP lookup stays local.

## Why

- Reopening the app restarted the daemon with an empty in-memory store, so Messages sat blank until
  the phone re-sent the last 10 days of SMS in batches. A local backup makes the control commands
  return immediately.
- The UI timer polled every 5 seconds and each poll sent full `GET_MESSAGES_PLUS` requests twice
  (threads and selected thread), making the phone re-send every message continuously. Local reads
  remove that traffic and leave explicit refreshes and `cmd 7` pushes to keep the backup current.
- `sms-cache.json` holds personal data (bodies, numbers, contact names), so it lives in the 0700
  state directory, is 0600 itself, and is written atomically to survive a crash mid-save.
