# Service 2 file transfer (fex): receive, clipboard clips, and PC→phone send

## What

- **Phone→PC receive** (🟡 built, not yet live-verified): the daemon accepts the phone's service 2
  `FileExSendData` offers, pulls them in the background with
  `smartconnect_fex::client::pull_files()` (`/download` zip first, fallback to direct
  `/downloadFile` per-file mode), and saves sanitised, collision-free files into a configurable
  receive folder (default `~/Downloads/Smart Connect`). Clipboard image/file clips go through the
  same path after a service 9 `PULL`: one image is cached and put on the pasteboard, files are
  saved and put on the pasteboard as `file://` URLs. Each transfer updates `recentFiles` and
  emits a local `-1` event (`files_received` / `file_receive_failed`).
- **PC→phone send** (✅ live-verified on a phone): `smartconnect_fex::server` runs a fex
  sender server (ephemeral self-signed TLS cert, fingerprint = lowercase hex SHA-256(DER);
  `GET /websocket`, `/download` streaming Store-only zip with `Range`, `/downloadFile` direct
  files). The daemon's `{"cmd":"send_files","paths":[…]}` prepares the server, advertises it on
  service 2, and reports `files_sent` / `file_send_failed` as local `-1` events. The macOS app
  exposes it through the menu-bar **Send** quick action, the **Smart Connect** Finder Share
  extension (`SmartConnectShare.appex` hands selected file URLs to the app via
  `smartconnect://send`, list file fallback for large selections), and a received-files banner /
  Settings section.
- **Root cause of the original Mac→phone failure:** the outgoing service 2 advert used inner
  `cmd: 2` (the value the phone itself uses when *it* is the sender). The phone's receiver
  silently ignored it; no TCP/TLS/WebSocket connection arrived and every offer timed out after
  300 s. The advert now uses inner `cmd: 1`; with that, the phone connects within ~200 ms,
  requests `/download`, pulls the zip and reports `Complete`.
- **256 MB transfer limit and preflight warning:** outgoing offers are capped at 256 MiB
  (`fex::server::DEFAULT_MAX_BYTES`) and 2,048 files (`MAX_FILES`). The macOS app now mirrors that
  cap in `TransferSelection.check` and refuses over-limit selections before calling the daemon,
  showing an orange **Transfer limit** card in **Home → Send files** and a floating banner that
  names the selected size. The drop target, **Choose files…** panel and menu-bar tile state the
  256 MB limit up front. The daemon and fex server still enforce the same caps for scripts and
  the Finder Share path, with one user-facing message (`selection is over the 256 MB transfer
  limit (split it into smaller transfers)`) instead of exposing raw byte counts.

## How

```mermaid
sequenceDiagram
    participant P as Phone
    participant D as smartconnectd
    participant S as PC fex server
    participant M as macOS app
    M->>D: send_files {paths}
    D->>S: prepare Store zip + TLS listener (port 50000–59999)
    D->>P: svc 2 FileExSendData {cmd: 1, port, fingerprint, token}
    P->>S: TLS pin + GET /websocket
    S->>P: versionNegotiation, sendRequest
    P->>S: GET /download?taskId=…
    S-->>P: application/zip
    P->>S: status type 1
    D-->>M: local event files_sent
```

Key files/functions:

- `src/file_transfer.rs`: `on_service2` (receive dispatch, dedupe, clipboard classification),
  `send_files`, `outgoing_offer_advert` (unit-tested to keep inner `cmd: 1`), `collect_outgoing_files`,
  `store_files` (sanitise, ` (n)` collisions, atomic writes).
- `fex/src/server.rs`: `prepare`, `PreparedTransfer::run`, TLS accept, `/websocket` frame exchange,
  `/download` and `/downloadFile`; `fex/src/client.rs` `pull_files` with direct-mode fallback;
  `fex/src/zip.rs` streaming Store zip writer/reader.
- `src/control.rs`: `send_files`, `set_receive_dir`; `src/status.rs`: `receiveDir`, `recentFiles`;
  `src/proto.rs`: session log redaction of service 2 adverts and service 9 file lists.
- `macapp/SmartConnectApp.swift`: `TransferSelection` (macOS-side 256 MB / 2,048-file preflight
  check mirroring `collect_outgoing_files`), `FileSender` (limit warning + banner), `SendFilesHomeView`
  (inline **Transfer limit** card), `ReceivedFilesBridge`, `ReceivedFileReveal`;
  `macapp/SmartConnectShare.swift` + `ShareExtensionInfo.plist` / `ShareExtension.entitlements`.
- Tests: loopback/mock fex server and client tests in `fex/`; offer/path/store tests in
  `src/file_transfer.rs`; handshake/control tests.

## Why

- **Sender is the server.** The phone's LAN fex transport is direct TCP to an advertised port;
  the sending side serves TLS + WebSocket + HTTP and the receiving side pulls. PC→phone therefore
  mirrors the phone's sender rather than adding a reverse client.
- **`cmd: 1` matters.** Live probing with a temporary TLS listener showed the phone ignores
  `cmd: 2` from a PC and only connects when the inner `cmd` is `1` (same advert fields otherwise:
  `ver: "1.0.0"`, inner `serviceId: 0`, 44-char base64 token, lower-case hex fingerprint). This is
  recorded as OBSERVED in `docs/protocol/file-exchange.md`; a unit test pins the outgoing value so
  a future "match the phone's advert" refactor cannot regress it.
- **No raw data in the repo.** Filenames, paths, tokens and fingerprints never go to the daemon
  log; the opt-in session log redacts service 2/9 fields. Live probes used placeholders and local
  temp files only.
- **Still open:** phone→PC receive/clipboard clips have not been observed end-to-end on a real
  phone (zip vs direct mode and clipboard advert shape remain unverified); service 24
  drag-and-drop is unused.
- **Why preflight in the app too:** the daemon already rejects an over-limit selection, but by then
  the user has picked the files and only gets a generic send-failed banner. A local scan before
  `send_files` warns while the picker/Home tile is still in front of them, states the actual size
  and the 256 MB cap, and avoids opening a fex listener for a transfer that cannot start. The scan
  walks folders like the daemon (symlinks skipped, depth limit 16) and is quick enough for typical
  selections; the daemon stays the authority, so scripts and other front-ends get the same cap.
