# Per-app notification sync in the macOS app

## What

- The macOS app can turn phone notifications from individual apps on or off, backed by the
  daemon's existing `notif_mute` list (`<state dir>/notif-mute.json`).
- A searchable **Notification sync** sheet lists the apps from the phone's app list, every app
  seen in recent notifications, and any already-muted package. Each row has a switch, and the
  header has **Turn all off** (mutes every listed app) and **Turn all on** (clears the muted list).
- Entry points: **Apps** in the Notifications page header, **Settings → Notifications →
  Notification sync per app → Manage…**, a link at the bottom of the menu-bar panel's
  Notifications section, and a bell-slash button on notification cards and panel rows that turns
  that app off in one tap.
- Turning an app off closes its visible banners immediately, stops future banners/sound/auto-copy
  (the daemon drops them before forwarding them to the app), and hides its notifications from the
  Mac app's Notifications page, Home tile and menu-bar panel until it is turned back on.

## How

- `macapp/SmartConnectApp.swift`:
  - `DaemonClient` owns `mutedApps: Set<String>`. `refreshMutedApps()` reads the list with
    `{"cmd":"notif_mute"}` on daemon reconnect, app activation and when the sync sheet opens.
  - `setAppMuted(_:_:)` sends `notif_mute` for one package and updates the set optimistically
    (rolled back on an error reply). `muteAllApps(_:)` loops `mute:true` over every app in the
    sheet; `unmuteAllApps()` sends `mute:false` for each cached package.
  - `allRecentNotifications` keeps the pre-filter list so the sync sheet can still show app names
    and icons for muted apps; `recentNotifications` filters out packages in `mutedApps`.
  - `NotificationAppsView` merges `StreamHost.shared.apps` (phone app list + icon cache),
    `allRecentNotifications` and `mutedApps` into sorted rows, with search by app name or package.
  - `NotificationBannerController.dismissApp(pkg:)` closes only phone banners belonging to that
    package (file-transfer banners are left alone).
- No protocol change: the daemon's `notif_mute` command and `notif-mute.json` persistence already
  existed for the GTK app and Noctalia plugin. The phone still pushes notifications over the
  connection; this is local PC-side filtering. Blocking on the phone's own show list remains a
  phone-side setting; the Mac does not send service 5 `cmd 1`.

```mermaid
flowchart LR
    Switch[App switch / bell-slash] -->|notif_mute pkg,mute| Daemon
    Daemon -->|save list| State[notif-mute.json]
    Daemon -->|drop frame when muted| Bridge[notifications bridge]
    Daemon -->|muted array| Client[DaemonClient.mutedApps]
    Client -->|filter pkg| List[recentNotifications]
    Bridge -->|frames| List
```

## Why

- The daemon and other front-ends already supported per-app muting; only the macOS UI was
  missing. Reusing the shared list keeps every front-end consistent and survives app/daemon
  restarts.
- Local muting is reversible and safe: unlike service 5 `cmd 1` (which persistently removes an
  app from the phone's show list and has no PC-side "add" command), a muted package can be turned
  back on at any time.
- Hidden list entries on macOS make "sync off" mean no notification from that app appears on the
  Mac, while the daemon's status snapshot can still carry the notification for other front-ends
  as documented for `notif_mute`.
