# macOS update prompt modal and menu-bar quick-action contrast

## What

- **Fresh GitHub release check:** `UpdateChecker` uses an ephemeral `URLSessionConfiguration`
  with `urlCache = nil`, `.reloadIgnoringLocalCacheData`, and `Cache-Control: no-cache`, so a
  launch check or manual **Check for Updates** never serves a cached release list.
- **Real app-modal update prompt:** when a newer release is found (launch check, manual check, or
  `--self-test-update`), `UpdatePromptController` presents an app-modal `NSWindow`
  (`.modalPanel`, `NSApp.runModal(for:)` on the main queue), so it appears even when no main
  window is open. `UpdatePromptView` shows the release title, version detail, notes, asset size,
  and **Download and Install** / **View Release** / **Later**. During download it shows progress
  and **Cancel**; during install buttons are disabled and closing is refused; failures show the
  message with **Try Again** / **View Release**. Closing cancels an in-flight download; the modal
  hands back control after install starts the replacement script.
- **Menu-bar quick-action icons:** the panel's DND / Mirror / Desktop / Send / SMS / Alerts
  buttons previously drew all enabled icons in `.secondary` ink on a 4 % primary circle, making
  them look disabled. Enabled icons now use primary ink with a stronger circle tint/border and
  labels use primary at 85 % opacity; genuinely disabled actions keep the faded `.secondary`
  treatment, and selected toggles keep white-on-accent.

## How

- `macapp/SmartConnectApp.swift`: `UpdateChecker` (request, parsing, semver comparison),
  `UpdatePromptController` (window lifecycle / modal session), `UpdatePromptView` (states),
  `UpdatePromptController.shared.present(...)` called from `checkOnLaunch`, manual check, and
  `runSelfTest()`; `quickAction(...)` in `MenuContent` for the icon/background/label styles.
- `macapp/build.sh`: bundles the Share extension and updates the app version metadata.

## Why

- **A notification was too weak and bypassed the main window.** The requirement is a modal that
  pops up on a fresh check and offers download + install. An app-modal `NSWindow` works without a
  main window, blocks interaction with the app until chosen, and can show live download progress,
  cancel, and retry states without depending on `UNUserNotificationCenter` permissions.
- **Cached release checks hide new releases.** GitHub/URLSession caching could return a stale
  `releases/latest` immediately after a release is published, so checks bypass the cache.
- **Contrast is affordance.** Secondary-grey glyphs on a barely visible tint read as disabled in
  both light and dark appearances; primary ink plus a stronger tint distinguishes available
  actions from disabled ones without changing layout.
