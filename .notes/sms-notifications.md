# SMS/MMS notifications and Copy OTP

## What

- **Incoming SMS as a notification:** when the phone pushes a new inbound message on the Messages
  service (`svc 204 cmd 7`, action `1` added), the daemon synthesizes a phone-notification frame so
  it appears as a floating macOS banner / Linux desktop notification, in the Notifications page,
  menu-bar panel and the daemon status snapshot like any other notification.
- **Reply + Copy OTP:** the synthetic frame carries the existing reply action, so the banner and
  Notifications page offer inline **Reply** (routed to `sms_send`); when the message body contains a
  one-time code the macOS app applies its existing OTP handling — digits are masked in the banner,
  the code is copied automatically, and the **Copy OTP** pill is shown as the fallback.
- **Automatic sync on connect:** every verified phone session now requests the SMS sync (which also
  sends the one-time "PC ready" message that enables Messages for this PC), so the phone starts
  pushing new messages and contact names without the user opening the Messages page first.
- **No history spam:** only live `cmd 7 action 1` inbound messages raise notifications. Full
  `cmd 11`/`cmd 29` sync replies (history / reconnect backlog), contact updates, outgoing messages
  (also added via `cmd 7`) and repeated/updated beans never notify.
- **DND respected:** when Do Not Disturb is on the synthetic notification is dropped before it
  reaches the status list or the desktop, while messages still sync into the local SMS cache.

## How

- `src/sms.rs`: `SmsState` collects newly added inbound messages in a non-persisted `new_inbound`
  list during `apply`; `take_new_inbound` drains it; `notification_frame` builds a service-5-shaped
  frame (`key = sms|<kind>|<id>|<thread>`, app "Messages", package
  `com.google.android.apps.messaging`, sender/contact title, body, a `remote_input` Reply action).
  `spawn_collector` feeds each frame to `daemon.status.apply` and the notifier unless `daemon.dnd()`.
- `src/notifications_macos.rs`: marks the forwarded frame with `isSMS` (from the key prefix) so the
  Swift app does not treat Messages as a suppressible Mac counterpart; Linux `notifications.rs`
  shows the same frame through `org.freedesktop.Notifications` and opens its reply window.
- `src/control.rs`: `reply` recognizes `sms|…|…|…` keys and sends `sms_send` on the Messages
  service instead of a phone-notification reply; `next_request_id` is shared with `sms_send`.
- `src/server.rs`: `session_loop` starts `sms::request_sync` on every session.
- `macapp/SmartConnectApp.swift`: `NotificationBridge` skips counterpart suppression for `isSMS`
  frames; `DaemonClient.openOnPhone` opens the Messages page on the conversation in the key's
  trailing thread part (`WindowActionBridge.requestedThread`), and `MessagesView` selects it.

## Why

- The phone's notification listener only forwards apps on its PC show-list; SMS is available
  through the dedicated Messages service, so relying on svc 5/37 left incoming texts unnotified.
  Synthesizing a notification frame reuses all existing delivery controls (DND, mute, banner mode,
  Notifications list, OTP detection/auto-copy, Copy OTP pill) instead of adding a second banner path.
- Notifying on every sync batch would flood the Mac with the last 10 days of messages after each
  connect. `cmd 7 action 1` is the phone's live-change push, so it is the correct source for new
  arrivals; deduplicating against the store prevents repeat pushes and keeps sent copies silent.
- Replying through the Messages service is required because the notification reply command
  (`svc 5 cmd 0 event 0`) has no Android RemoteInput to fill for a synthetic notification.
