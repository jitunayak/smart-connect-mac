# USB connection mode

## What

- Smart Connect's **USB connection mode** works over a USB Ethernet link (CDC-NCM/ECM or RNDIS),
  not Android Open Accessory (AOAP) data tunneling or `adb`. On that link the phone and PC share a
  private IPv4 subnet (documented stock NCM defaults: PC `192.168.201.162`, phone
  `192.168.201.161`); linking a cable does not require root, extra phone apps or a runtime `adb`
  dependency.
- **Hardware finding (macOS):** a stock Motorola phone in Smart Connect USB connection mode
  enumerates an **RNDIS-only** USB Ethernet function (plus ADB), not CDC-NCM/ECM. macOS ships
  `AppleUSBDeviceNCM`/`AppleUSBECM` but no RNDIS driver, so no host network interface is created
  and the daemon detects no USB link. USB mode is therefore not usable on stock macOS with that
  phone; the code remains implemented and unit-tested for CDC-NCM/ECM hosts, and works on Linux
  through the kernel's `rndis_host`/`cdc_ncm`/`cdc_ether` drivers.
- The daemon detects wired USB network interfaces on the host:
  - **Linux:** sysfs/USB net drivers (`cdc_ncm`, `cdc_ether`, `rndis_host`, `cdc_mbim`, `ipheth`,
    etc.), with route/ARP and NetworkManager DHCP-server hints.
  - **macOS:** built-in USB Ethernet / CDC-NCM interfaces reported by System Profiler
    (`SPEthernetDataType`), plus `netstat`, `arp`, `ifconfig` and `ipconfig` for routes, neighbors,
    carrier and DHCP hints. macOS has no bundled RNDIS driver, so RNDIS-only devices simply do not
    appear as a usable Ethernet interface; CDC-NCM/ECM devices do. This is what happened with the
    stock phone on this host.
- USB endpoints are **transient**: USB mDNS endpoints and the last USB phone IP live in memory, not
  in `phone-endpoints.json`. Persisted Wi-Fi endpoints are left untouched by USB plug/unplug.
- Invites and pairing QRs include a `policies` array with `"usb"` before `"wifi"`, omitting empty
  policy lists. USB-scoped requests carry only `"usb"`; Wi-Fi-scoped requests carry only `"wifi"`.
- Discovery for USB uses `_readyfor._tcp.local` and the `/readyfor/rdp` WebSocket endpoint. The
  daemon advertises `_readyfor._tcp` unconditionally for its lifetime, so plugging the cable in
  later does not need a daemon restart or dynamic mDNS re-registration. `/readyfor/rdp` accepts both
  the phone's plaintext `serviceId:1`/`action:1` + `serviceId:19`/`cmd:0` handshake and sealed
  binary discovery frames.
- Reconnect and Connect prefer USB endpoints, then Wi-Fi endpoints, then Bluetooth LE wake.
  `connect` is transport-aware (`auto`, `usb`, `wifi`) over the control socket; the macOS app adds
  USB status and **Connect over USB** / **Switch to USB** / **Switch to Wi-Fi** actions.
- Status gains additive fields: `transport`, `transportGeneration`, `usbAvailable`,
  `usbInterface`, `usbPcAddress`, `usbPhoneAddress` and `usbSpeedMbps`. Existing fields keep their
  meaning and order.

## How

- `src/usb.rs` owns all platform network inspection behind `detect_usb_links()` and pure helpers
  (`UsbLink`, `best_link`, `find_link_for_ip`, `is_usb_ip`, candidate phone IPs, parsers for Linux
  sysfs/procfs and macOS profiler/netstat/arp/ifconfig/ipconfig). Platform-specific parsing is unit
  tested with synthetic inputs.
- `src/invite.rs` builds policy arrays with USB first and omits empty lists.
- `src/discovery.rs`:
  - advertises `_readyfor._tcp` via `advertise_usb()` (avahi-publish on Linux, `mdns-sd` on macOS);
  - serves `/readyfor/rdp` (`serve_usb_rdp`) with plaintext fallback after a 250 ms pending
    window, `reqId` echo, and sealed binary reply;
  - scopes invites to the transport that reached the daemon and dials known phone endpoints with
    the appropriate USB/Wi-Fi policy;
  - implements `connect_now_for(daemon, transport)` with USB-first ordering and transport-aware
    Bluetooth fallback.
- `src/server.rs` tracks detected USB links, transport-scoped local/phone endpoints, active session
  transport, transport generation and pending invite invalidation. A session is classified as USB
  when either peer/local address matches a detected USB link; a throttled rescan runs before
  classifying a new connection or handling a phone advert to avoid a race with periodic scans.
- `src/reconnect.rs` orders USB IPv4 addresses before Wi-Fi/LAN addresses, watches for USB
  attach/detach and unresolved USB neighbors every 5 s (plus short retries), triggers immediate
  retry after attach, and fails over when an active USB link disappears.
- `src/control.rs` handles optional `transport` on JSON `connect` and `switch_transport`
  (`auto`, `usb`/`cable`, `wifi`/`wi-fi`/`wlan`/`lan`). `connect` starts background auto-reconnect
  after a failed attempt; `switch_transport` returns the error without starting an auto-reconnect
  loop. Explicit switches drop the old session with auto-reconnect suppression to avoid a competing
  loop; an unplug drops with normal auto-reconnect enabled.
- `src/main.rs` detects USB links at startup, applies them to the daemon, allows startup with no
  LAN or USB IPv4 address yet, and advertises `_readyfor._tcp`.
- `src/ble_connect.rs` and `src/ble_connect_macos.rs` pass the requested transport through so a
  Bluetooth wake carries a USB-only or Wi-Fi-only invite when requested.
- `macapp/SmartConnectApp.swift` decodes the additive status fields and shows the transport/USB link
  details and actions in the Phone pane.

```mermaid
flowchart TD
    P["Phone over USB Ethernet<br/>(stock Smart Connect USB mode:<br/>RNDIS or CDC-NCM/ECM)"] -->|"USB subnet<br/>mDNS _readyfor._tcp"| PC
    PC["smartconnectd"] --> A["advertise _readyfor._tcp<br/>and _readyformdns._tcp"]
    PC --> B["serve /readyfor/rdp on control port"]
    PC --> C["detect USB NIC<br/>(Linux sysfs / macOS System Profiler)"]
    C --> D["transport-scoped invites<br/>usb first, then wifi"]
    D --> E["phone dials wss://PC:port/readyfor/"]
    E --> F["session classified usb/wifi<br/>status.transport + generation"]
    F --> G{"USB link disappears?"}
    G -- "unplug active USB" --> H["close USB session,<br/>auto-reconnect tries USB then Wi-Fi then BLE"]
    G -- "still present" --> I["normal session features"]
```

Key edge cases handled:

- **Pending invite invalidation:** USB link changes that alter the local USB addresses invalidate a
  pending invite/QR while disconnected and wake the invite loop; neighbor/speed-only refreshes do
  not invalidate it. The refresh loop replaces the invite with one carrying current policies.
- **Learned USB phone IP:** a phone IP learned from a real session or advert is kept in status
  while it still belongs to a USB link, instead of flickering back to a generic subnet candidate
  when ARP is temporarily empty.
- **Endpoint persistence:** USB endpoints never overwrite `phone-endpoints.json`; unplugging clears
  only transient USB state.
- **Manual switch vs. unplug:** `drop_active_for_manual_switch` sets a one-shot suppression flag
  consumed by `end_session`, while `drop_active_for_switch` leaves auto-reconnect active.
- **No LAN/USB address at startup:** the daemon stays up and waits for Wi-Fi or a USB cable instead
  of exiting.

## Why

- The stock phone app's USB mode is just a network link; reusing the existing TLS control channel
  and service traffic keeps protocol compatibility and avoids a separate USB transport stack.
- macOS cannot assume RNDIS support, and real-hardware testing showed stock phones are
  RNDIS-only. Detecting built-in CDC-NCM/ECM interfaces and gracefully reporting `no USB network
  interface detected` when absent is honest and avoids requiring root, kexts, `adb` or extra phone
  software. Delivering RNDIS on macOS would need a third-party kext or an entitled DriverKit
  extension, which is out of scope for a no-root app; users on macOS pair and connect over Wi-Fi.
- Keeping USB endpoints transient prevents a stale USB IP from poisoning persisted Wi-Fi reconnect
  state, while still allowing USB-first reconnect while the cable is attached.
- Advertising `_readyfor._tcp` for the daemon's lifetime is simpler and race-free compared with
  dynamically registering only after USB detection, and has no effect when no phone is on USB.
- Additive status fields keep older front-ends working.

## Verification

- `cargo test --release -p smartconnect-mac`: 64 unit tests + 7 integration tests pass, warning-free
  (includes `usb_failover_tests` and platform USB parser tests).
- `swiftc -typecheck -parse-as-library -swift-version 5 -target arm64-apple-macosx13.0
  macapp/SmartConnectApp.swift` passes.
- **Verified on macOS hardware (motorola edge 70, stock Smart Connect):** with USB connection mode
  enabled, the phone re-enumerated with an RNDIS configuration exposing `RNDIS Communications
  Control` and `RNDIS Ethernet Data` interfaces (plus ADB), and no CDC-NCM/ECM interface. macOS
  had `AppleUSBDeviceNCM` and `AppleUSBECM` loaded but nothing bound to the phone; no USB Ethernet
  interface appeared (`ifconfig` and System Profiler `SPEthernetDataType` stayed empty). The daemon
  reported `usbAvailable:false`, the pairing QR's `policies` contained only `wifi`, and no USB
  phone traffic reached `/readyfor/rdp`. This confirms USB connection mode is not feasible on
  stock macOS for an RNDIS-only phone without an RNDIS driver. The macOS NCM/ECM interface
  detection/DHCP path and `/readyfor/rdp` exchange with a live NCM phone therefore remain
  unverified on hardware here; `_readyfor._tcp` advertisement, `_readyformdns._tcp` advertisement,
  control server and additive status fields were confirmed running in the installed build.
- The Linux USB path and failover were reported live-verified in the reference implementation.
- `cargo build --release --workspace` is blocked on this host by missing `pkg-config`/GStreamer
  development libraries for the `webcam` member; root package builds and tests are clean.
