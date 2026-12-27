# Notes index

Design log for this repository: one line per note. See [CLAUDE.md](../CLAUDE.md) for the doc rules.

- [usb-connection-mode.md](usb-connection-mode.md) — stock Smart Connect USB connection mode over USB Ethernet (CDC-NCM/ECM or RNDIS): platform USB NIC detection (Linux sysfs; macOS System Profiler plus `fethN` from userspace RNDIS drivers such as TetherKitNext, live-verified with 1.2.0), `_readyfor._tcp`/`/readyfor/rdp` discovery, transport-scoped invites, USB-first reconnect/failover, stale USB endpoint cleanup, additive status fields and macOS UI actions; stock macOS needs the userspace driver for RNDIS-only phones.
- [file-transfer.md](file-transfer.md) — service 2 fex send/receive: phone→PC receive and clipboard clips, PC→phone sender server, the inner `cmd: 1` fix that made Finder Share / `send_files` work on a phone, and the 256 MB selection preflight warning.
- [update-prompt-and-panel.md](update-prompt-and-panel.md) — macOS update prompt as a non-blocking floating window (fresh GitHub check on launch/open/hourly, Download and Install, retry/cancel) and the menu-bar quick-action icon contrast fix.
- [sms-local-cache.md](sms-local-cache.md) — persistent SMS/contact backup (`sms-cache.json`), offline/cache-only SMS reads and lighter Messages polling.
- [menu-bar-icon.md](menu-bar-icon.md) — monochrome template menu-bar icon derived from the real app mark (`MenuBarIcon.png`).
- [gallery.md](gallery.md) — phone photo gallery over service 168/NFS: pinned mutual TLS, gallery procedures, cache/privacy, macOS grid with multi-select and Finder drag promises.
- [ui-home-glass.md](ui-home-glass.md) — macOS bento Home dashboard with expandable App streaming / Gallery / Send files / Notifications tiles, Liquid Glass on macOS 26+ with material fallback, responsive narrow layout.
- [macos-arch-builds.md](macos-arch-builds.md) — separate Apple Silicon and Intel macOS builds, per-architecture DMGs, and the updater selecting the matching release asset.
- [sms-notifications.md](sms-notifications.md) — incoming SMS/MMS as notifications on the Messages service with Reply + Copy OTP, auto sync on connect, DND and history-suppression rules.
- [notifications-glass.md](notifications-glass.md) — macOS Notifications pane redesigned as roomy Liquid Glass cards with 42 pt source icons, readable title/body hierarchy, glass action pills and roomier Home/menu previews.
- [call-card-shadow.md](call-card-shadow.md) — floating call card uses the native panel shadow, Liquid Glass on macOS 26+, and a clear border with no green/secondary outline.
- [call-banner-dismiss.md](call-banner-dismiss.md) — floating call banner dismiss/hide, smooth open/close animation, and trimming black frames from caller profile photos.
- [phone-wallpaper-thumbnail.md](phone-wallpaper-thumbnail.md) — phone preview in Home header, menu-bar device card and Phone pane uses the real wallpaper with an outline placeholder until loaded.
- [per-app-notification-sync.md](per-app-notification-sync.md) — macOS per-app notification sync sheet backed by the daemon's `notif_mute` list, with search, switches, bell-slash quick mute and hidden muted notifications.
