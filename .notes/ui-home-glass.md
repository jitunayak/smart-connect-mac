# macOS Home bento + Liquid Glass UI

## What changed

- The macOS main window opens on a new **Home** bento dashboard with four tiles: **App streaming**,
  **Gallery**, **Send files** and **Notifications**. Clicking a tile expands it in place; the
  expanded pane has a glass **Home** back button and responds to **Esc**.
- Each tile shows live preview data:
  - App streaming: up to 12 phone app icons from the cached/fresh list, scaled to fill the tile
    (up to 62 pt).
  - Gallery: a 2×2 mosaic of the newest thumbnails (requested lazily through `GalleryStore`).
  - Send files: a drop hint; the expanded view is a drag-and-drop target plus **Choose files…** and
    the recently received files.
  - Notifications: the newest 2–3 alerts with their real source icons.
- The device header carries the phone name, status pills, **DND / Mirror / Desktop** shortcuts when
  connected, and **Connect** / **Pair phone…** when not. Messages and Settings
  buttons open those panes in place on the main screen; all header actions (DND, Mirror, Desktop,
  Messages, Settings) share the same circular icon-badge + caption style. The Phone pane stays
  reachable through **Pair new phone…** / pairing, but has no permanent header button.
- There is no sidebar/rail: the bento Home fills the window. **Phone**, **Messages**, **Gallery**
  and **Settings** are panes with a **Home** back button; Settings is ported into the main window.
- The UI uses Apple's native Liquid Glass on macOS 26+: `glassEffect(.regular.interactive(), in:)`
  on tiles and `GlassEffectContainer` grouping so a tile's glass surface can morph into the
  expanded pane via `glassEffectID` + `glassEffectTransition(.matchedGeometry)`. On macOS 13–15 it
  falls back to `.ultraThinMaterial` cards with a subtle border/shadow.
- Narrow windows (< 520 pt content width) stack the four cards in a single scrollable column and
  `ViewThatFits` moves the header actions onto their own row.

## How

- All UI work lives in `macapp/SmartConnectApp.swift`:
  - `GlassSurfaceModifier` / `glassSurface(cornerRadius:interactive:tint:)` — the single glass
    surface helper with the availability split (`#available(macOS 26.0, *)`).
  - `GlassGroup` — wraps `GlassEffectContainer` on macOS 26+.
  - `HomeTile` — the four tile identities, titles, icons and accent colours.
  - `HomeView` — owns the expanded-pane state (tiles and Phone/Messages/Settings sections),
    namespace, pairing sheet and window-bridge requests; animates between dashboard and expanded
    pane with `withAnimation(.spring(...))`.
  - `HomeDashboard` — header + bento layout; `GeometryReader` splits widths 56/44 and heights 54/46.
    The App streaming tile requests the app list via `StreamHost.requestAppsIfStale()`.
  - `HomeTileCard` — button wrapper with hover scale, glass surface and glass id.
  - `HomeExpandedPane` — back toolbar and the full content: `StreamsContent`, `GalleryView(embedded:)`,
    `SendFilesHomeView`, `NotificationsView(embedded:)`, `PhoneView`, `MessagesView(embedded:)`,
    `SettingsView(embedded:)`.
  - `SendFilesHomeView` — `onDrop(of: [.fileURL])` collects dropped file URLs and calls
    `FileSender.shared.send(paths:)`; **Choose files…** calls `FileSender.shared.pickAndSend()`.
  - `HomeHeader` — device strip, stream actions, Messages / Settings buttons all rendered
  through the shared `headerAction(icon:label:selected:action:)` badge so the header stays visually
  uniform. The redundant Phone button was removed from the header; the Phone pane remains for
  pairing/details (`.section(.phone)`).
- `GalleryView`, `NotificationsView`, `MessagesView` and `SettingsView` carry an `embedded`
  initializer flag so the expanded pane provides the title and padding; `MessagesView` and
  `SettingsView` hide their background/inset when embedded.
- `WindowActionBridge` section indexes are mapped by HomeView onto panes: 0 Home, 1 Phone,
  2 Notifications, 3 Messages, 4 Gallery, 5 Settings. `openPairing()` requests Phone + pairing,
  and HomeView owns the pairing QR sheet so it works from any pane.
- `MainWindow` is just `HomeView()`, with no rail or page switch.

```mermaid
stateDiagram-v2
    [*] --> Home
    Home --> Apps: tap App streaming tile
    Home --> Gallery: tap Gallery tile
    Home --> Send: tap Send files tile
    Home --> Notifications: tap Notifications tile
    Home --> Phone: Pair new phone / menu bar
    Home --> Messages: header Messages button
    Home --> Settings: header gear / menu bar Settings row
    Apps --> Home: Home button / Esc
    Gallery --> Home: Home button / Esc
    Send --> Home: Home button / Esc
    Notifications --> Home: Home button / Esc
    Phone --> Home: Home button / Esc
    Messages --> Home: Home button / Esc
    Settings --> Home: Home button / Esc
```

## Why

- The Windows Smart Connect app organises its home around a small set of feature cards; reproducing
  that as a bento grid makes the four primary flows reachable in one click without adding new fake
  data surfaces. Expanding in place keeps the user in a single window instead of pushing new
  windows or losing context.
- Native Liquid Glass requires macOS 26 APIs, but the app's deployment target is macOS 13. Checking
  availability in one modifier keeps the call sites clean and lets the same code compile and run on
  old and new macOS. `GlassEffectContainer` is only useful when shapes can merge, so the tiles and
  the expanded pane share a namespace and the same `glassEffectID`.
- A shared glass backdrop (soft blue/purple/cyan orbs over a gradient) is needed for glass to have
  depth; it runs behind every Home pane (including embedded Settings/Messages) so the single-screen
  UI stays consistent.
- Removing the 232 px rail frees enough width that the two-column bento fits at the 640 px minimum
  window width; the 520 pt threshold still stacks tiles if a narrower container ever occurs, and
  `ViewThatFits` handles the header. The header keeps Messages / Settings reachable while the
  menu-bar rows and pairing path cover Phone and Gallery, so no feature lost its entry point.
- Drag-and-drop on the Send files tile uses file-URL `NSItemProvider`s and the existing
  `FileSender` pipeline, so no new protocol or daemon command was needed.
