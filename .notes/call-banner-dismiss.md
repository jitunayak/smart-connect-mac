# Call banner dismiss, smooth transitions and clean caller avatar

## What

- The floating call banner (ringing and ongoing) now has a ✕ **Dismiss** button. Hiding it keeps
  the banner away for the rest of that call, including the ringing → ongoing reshape, while the
  menu-bar call pill remains available for Mute / Speaker / End. A new call shows the banner
  again, as does the next call after the previous one ends.
- Opening and closing the floating banner is animated: the panel fades and slides down from the
  top centre on show, then fades and slides back up on hide. The hosting view is created once and
  observes `DaemonClient`, so changes (ringing → ongoing, title/photo updates) do not reinstall
  content or replay the open animation.
- The caller's profile avatar trims a uniform black/transparent frame from the phone's photo
  before masking it to a circle, removing the dark ring that appeared when a square JPEG carried
  the transparent padding around a round contact photo as black.

## How

- `macapp/SmartConnectApp.swift`:
  - `CallPanelController` keeps `dismissedKey` for the hidden call, clears it when no call is
    active or a different call arrives, and drives `presented` / `isHiding` plus a generation
    counter around `NSAnimationContext` alpha and frame animations so a close completion cannot
    hide a panel a new call just re-opened. Panel size is 404×78 to fit the dismiss button.
  - `CallPanelContent` takes an `onDismiss` closure, renders the shared circular ✕ button in both
    ringing and ongoing cards, and transitions between the two card states with opacity + scale.
  - `CallAvatarImage` loads the caller photo with `NSImage`, renders it to an RGBA bitmap, trims
    fully near-black/transparent edge rows and columns (with a guard against over-trimming), caches
    the result, and `CallAvatar` uses it for the photo.

## Why

- The banner is always-on-top so it can cover content; users need a way to hide it during a long
  call without ending the call. Keeping the dismiss scoped to the call avoids the next timer tick
  popping it back up, but still surfaces a fresh incoming call. Leaving the menu-bar pill in place
  means call controls remain reachable after dismissing.
- Animating the panel itself (rather than only SwiftUI content) makes the window entrance and exit
  feel continuous; a stable hosting view prevents flicker from repeated `contentView` replacement.
- Contact photos from the phone often arrive as JPEG, so transparent padding around a round avatar
  turns black; trimming that frame before the circular clip removes the black border without
  altering real dark parts of the photo.
