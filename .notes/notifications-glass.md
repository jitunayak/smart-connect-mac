# Spacious Liquid Glass notifications

## What

The macOS app's **Notifications** pane now shows each alert as its own roomy glass card instead of
a dense `List` row:

- 42 pt source app icon (up from 18 pt), 16 pt card padding and 14 pt icon-to-text spacing.
- Clear hierarchy: app label (with a small **Handled** badge for earlier alerts), 15.5 pt semibold
  title and 13.5 pt readable body (up to 6 lines, selectable text).
- Actions moved to a footer row of glass pills (**Reply**, **Open**, plus the existing **Copy
  OTP** pill); **Clear handled** is a glass pill in the pane header.
- **New** / **Earlier** section labels with counts, and a larger glass-ringed empty state.
- Compact call rows use the existing iPhone-style `CallCardView`; handled calls get the remove
  button beside it.
- The Home Notifications tile preview uses 28 pt icons and roomier rows, and the menu-bar panel
  rows use 24 pt icons in subtle rounded cards.

## How

`macapp/SmartConnectApp.swift`:

- `NotificationsView` replaces its `List` with a `ScrollView` + `LazyVStack` and builds cards with
  `noteCard(_:isHandled:)` → `standardCard` / `callCard`. Each card uses the shared
  `.glassSurface(cornerRadius: 20, tint:)` helper (native `glassEffect` on macOS 26+, translucent
  material fallback on macOS 13–15).
- `actionPill(_:icon:action:)` renders **Reply** / **Open** with `.glassSurface(cornerRadius: 12,
  interactive: true)`; `removeButton(_:)` is a circular ✕ in the card's top-right corner.
- `copyPill(note:code:copied:markCopied:)`, the reply sheet, handled-key bookkeeping, OTP detection
  and `openOnPhone` wiring are unchanged.
- `HomeDashboard.notificationsPreview` bumps the preview icon to 28 pt and padding to 10×7;
  `MenuNotificationsSection.noteRow` bumps the icon to 24 pt and wraps each row in a rounded
  translucent card.

## Why

The previous `List` row used an 18 pt icon, 4 pt vertical padding, `.caption` metadata and
`.link` action buttons, so notifications read like a dense log rather than comfortable alerts. A
custom card list gives full control over spacing and typography without fighting `List`'s row
insets and separators, while keeping the scroll lazy for the up-to-300 retained notifications.
Liquid Glass on the cards matches the Home bento and keeps the material fallback for macOS 13–15;
the action pills use the interactive glass variant so controls stay visually distinct from the
card surface. Actions still live in a footer row, so long bodies and OTP pills never crowd the
title.
