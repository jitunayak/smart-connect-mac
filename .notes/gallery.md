# Phone photo gallery over File Station

## What

- **Daemon gallery client (`src/gallery.rs`)**: a small RPC/XDR client that reuses the service 168
  `cmd=1001` File Station handshake, pins the phone's NFS certificate and connects with mutual TLS,
  then speaks NFSv3 plus the phone's custom gallery procedures:
  - `READCATEGORYDIR` proc 23, category `7` (whole gallery, images and videos, newest first);
  - `READTHUMBNAIL` proc 22 (JPEG grid thumbnails, quality 80);
  - `LOOKUP` + `READ` for full-resolution photos and videos.
- **Control commands:** `gallery_list`, `gallery_thumbnail`, `gallery_file`, `gallery_save` and
  `gallery_clear`. `gallery_save` copies the cached/full item into the receive folder with a
  sanitised collision-free name, records it in `recentFiles` and emits a `files_received` local
  event with `kind: "gallery"`.
- **macOS app:** a **Gallery** page in the main window's rail (and a **Gallery** row in the menu-bar
  panel) shows an adaptive thumbnail grid with All / Photos / Videos filters, Live/iCloud/video
  badges, refresh, offline/stale cache behaviour and a full-res preview sheet for photos plus
  download-and-open playback for videos. Items can be saved individually or in a batch. Grid cells
  use a fixed square geometry with aspect-fill thumbnails clipped to that square, so portrait and
  landscape photos share the same row height and never overlap neighbouring cells.
- **Selection and Finder drag:** click selects, ⌘-click toggles, Shift-click selects a range,
  **Select All** selects the visible filter, **Esc** clears. Dragging any selected tile starts an
  AppKit `NSDraggingSession` of `NSFilePromiseProvider`s, so Finder receives the real sanitised
  filename and only asks the daemon to download a full file when the drop is accepted. Multi-item
  drags stack.
- **Cache and privacy:** thumbnails and opened full files are cached under
  `platform::cache_dir()/gallery/{thumbs,full}` with hashed names (never the phone's filename or
  path), owner-only directories/files (0700/0600) and atomic writes. Clearing the cache is in
  Settings → Data and via `gallery_clear`. Phone filenames/paths never enter daemon logs, and the
  service 168 handshake fields `fp`, `fp2`, `deviceId` and `ip` are removed from session logs.

## How

```mermaid
sequenceDiagram
    participant Swift as macOS Gallery page
    participant Daemon as smartconnectd (src/gallery.rs)
    participant Phone as Phone NFSv3 server
    Swift->>Daemon: gallery_list / gallery_thumbnail / gallery_file
    Daemon->>Phone: service 168 cmd=1001 type:0 (dt2type:2, fp)
    Phone-->>Daemon: cmd=1001 type:1 (ip, nfsport, path, fp)
    Daemon->>Phone: mutual TLS (pinned cert) + MOUNT MNT(path)
    Daemon->>Phone: READCATEGORYDIR (offset, limit=100, category=7)
    Phone-->>Daemon: paged XDR strings of entry JSON
    Daemon->>Phone: READTHUMBNAIL(80, path) or LOOKUP chain + READ
    Phone-->>Daemon: JPEG thumbnail / 64 KiB READ chunks
    Daemon-->>Swift: item rows / cached path / saved path
    Swift->>Finder: NSFilePromiseProvider drag (on drop: gallery_file + copy)
```

- **Handshake and session lifecycle:** `gallery::on_session_started` resets the hub and sends the
  `type:0` handshake after 400 ms; `service 168` frames reach `gallery::on_frame`, which stores the
  `type:1` reply as the active endpoint and clears cached lists. `on_session_ended` drops the
  endpoint and NFS connection. If no endpoint exists when a command runs, the handshake is requested
  and awaited.
- **TLS pinning:** the phone certificate is X.509 v1 (`CN=ReadyFor`), which webpki rejects with
  `UnsupportedCertVersion`. `PinnedVerifier` checks the exact SHA-256 of the DER and verifies the
  handshake signature with `ring` using a minimal DER SPKI extractor (`cert_public_key`), skipping
  CA-chain, name and validity checks. The client presents the daemon's own cert/key for mutual TLS.
- **READ quirk:** the phone's `READ` reply is `status`, a raw 84-byte `fattr3` with **no**
  post-op-attribute presence boolean, one zero `u32`, `count`, `eof`, then a data block padded to
  the 64 KiB server buffer; only the first `count` bytes are valid (`parse_read_response`).
- **Pagination:** `READCATEGORYDIR` returns a linked-list-like sequence of `present` words and XDR
  JSON strings, terminating at `0`. The client pages with offset/limit 100, counts raw entries
  (including unsupported media types), and caps the list at 20,000 items.
- **Concurrency and retry:** one NFS connection is shared behind an async mutex; lists are cached
  for 30 seconds; transient failures reset the connection and retry once. Thumbnail fetches from
  the Swift grid are capped at five concurrent requests.
- **Swift selection/drag:** `GalleryDragSourceView` is an AppKit overlay per cell that handles
  click/⌘/Shift/double-click and starts the drag session; `GalleryFilePromiseDelegate` performs the
  `gallery_file` request and copies the cached file to Finder's destination on drop. Delegates are
  kept alive past the drag session, because `NSFilePromiseProvider.delegate` is weak.
- **Cached extensions:** full files get a safe ASCII extension derived from the phone's name (for
  example `.jpg`, `.mp4`) so Finder and QuickTime can open them; thumbnail and cache names are
  otherwise hashes of id + mtime + size.

## Why

- The Windows app browses the phone's gallery through the same File Station NFS service it uses for
  files. Reusing the existing service 168 handshake and mutual-TLS pinning avoids inventing a new
  transport and keeps the phone app unmodified.
- webpki's certificate parser rejects the phone's legacy v1 certificate, so a narrow pinned verifier
  that still checks the TLS handshake signature is the practical alternative; it matches the
  existing fingerprint-pinning model rather than trusting a CA chain.
- Filename-free cache keys and log redaction avoid writing photo names or phone paths into files or
  logs, while keeping the original display name for Finder and Save.
- File promises make Finder drags instant for the user and avoid downloading full-resolution media
  unless it is actually dropped, while multi-select makes bulk saving and dragging practical.
- An adaptive `LazyVGrid` whose cells sized themselves from their image content let mixed portrait
  and landscape thumbnails spill into adjacent rows. A `Color.clear` square (`aspectRatio(1)`) as
  the cell's layout anchor, with the image drawn inside a `GeometryReader` and clipped to those
  bounds, keeps every cell exactly square regardless of photo orientation.

## Verified

- Live against a connected phone: gallery list (~hundreds of items) with paging, thumbnails
  (including cached hits), small and large photo downloads and a video download with the expected
  byte counts and MP4 magic; `gallery_save` wrote to the receive folder; cache directories were
  0700 and files 0600; `gallery_clear` removed the cache.
- Unit tests cover entry parsing (types, dates, flags), fingerprint parsing, XDR encoding, cache
  name hashing/sanitisation and extension rules, DER SPKI extraction for v1/v3 certificates, and the
  phone `READ` reply layout.
- Swift compiles for macOS 13; the Gallery page was built into the installed app. Finder
  drag-and-drop and multi-select interactions are wired through AppKit; a physical drag gesture is
  still worth a manual check on a fresh session.
