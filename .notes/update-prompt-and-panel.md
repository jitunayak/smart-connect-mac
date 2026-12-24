# macOS update prompt window and menu-bar quick-action contrast

## What

- **Fresh GitHub release check:** `UpdateChecker` uses an ephemeral `URLSessionConfiguration`
  with `urlCache = nil`, `.reloadIgnoringLocalCacheData`, and `Cache-Control: no-cache`, so a
  launch check or manual **Check for Updates** never serves a cached release list.
- **Re-checks while the app runs:** the automatic check runs a few seconds after launch, again
  whenever the app is opened/activated (app activation, main window shown, menu-bar panel
  opened), and hourly on a timer. Automatic checks are throttled to one per 5 minutes; manual
  **Check for Updates** always runs. A release whose prompt was dismissed with **Later** is not
  re-presented automatically in the same session.
- **Floating update prompt window:** when a newer release is found (launch check, manual check, or
  `--self-test-update`), `UpdatePromptController` presents a non-blocking `NSWindow` at the
  `.modalPanel` level, so it appears even when no main window is open and floats above the main
  window. `UpdatePromptView` shows the release title, version detail, the GitHub release notes
  (`body` Markdown, scrollable and selectable), asset size, and **Download and Install** /
  **View Release** / **Later**. During download it shows progress and **Cancel**; during install
  buttons are disabled and closing is refused; failures show the message with **Try Again** /
  **View Release**. Closing cancels an in-flight download; the prompt closes after install starts
  the replacement script. Settings ✓ *Updates* also offers the release notes in a **Release notes**
  disclosure when a newer release is available.
- **Menu-bar quick-action icons:** the panel's DND / Mirror / Desktop / Send / SMS / Alerts
  buttons previously drew all enabled icons in `.secondary` ink on a 4 % primary circle, making
  them look disabled. Enabled icons now use primary ink with a stronger circle tint/border and
  labels use primary at 85 % opacity; genuinely disabled actions keep the faded `.secondary`
  treatment, and selected toggles keep white-on-accent.

## How

- `macapp/SmartConnectApp.swift`: `UpdateChecker` (request, release `body` parsing, semver
  comparison, launch / open-triggered / hourly scheduling and 5-minute auto-check throttle),
  `UpdatePromptController` (window lifecycle), `UpdatePromptView` / `ReleaseNotesView` (states and
  Markdown-lite notes rendering), `AppDelegate.applicationDidBecomeActive`,
  `applicationShouldHandleReopen`, `showMainWindow()` and `MenuContent.onAppear` calling
  `checkIfDue()`; `quickAction(...)` in `MenuContent` for the icon/background/label styles.
- `macapp/build.sh`: bundles the Share extension and updates the app version metadata.

## Why

- **A notification was too weak and bypassed the main window.** The requirement is a prominent
  prompt that pops up on a fresh check and offers download + install. A floating `NSWindow` works
  without a main window, sits above the app, and can show live download progress, cancel, and
  retry states without depending on `UNUserNotificationCenter` permissions.
- **A nested `NSApp.runModal` loop stalled Swift concurrency downloads.** The prompt used to run
  `NSApp.runModal(for:)`; inside that modal loop the MainActor executor did not process the
  `Task` that performs the download, so **Download and Install** stayed on "Downloading …" forever
  while the same button in Settings worked. Presenting the window without a nested modal session
  keeps the normal run loop alive, so the download/install task runs to completion.
- **Cached release checks hide new releases.** GitHub/URLSession caching could return a stale
  `releases/latest` immediately after a release is published, so checks bypass the cache.
- **Why check on open and hourly:** a menu-bar copy can be launched at login and stay running
  for days, so a release published after the launch check was never seen until the next process
  launch. Activation/open events cover the usual way a user revisits the app, the hourly timer
  catches long-running sessions, and the 5-minute throttle keeps repeated opens from spending
  GitHub's unauthenticated rate limit. Remembering the prompted tag stops **Later** from being
  undone by the next automatic check.
- **Contrast is affordance.** Secondary-grey glyphs on a barely visible tint read as disabled in
  both light and dark appearances; primary ink plus a stronger tint distinguishes available
  actions from disabled ones without changing layout.
