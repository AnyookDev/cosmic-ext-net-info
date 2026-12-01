# Network Info

A [COSMIC](https://system76.com/cosmic) panel applet that shows your network
connection, public IP address, and local IP address. VPN tunnel state and live
transfer are shown in the settings popup.

Written for people who switch between WiFi, wired Ethernet, and VPN tunnels
through the day.

## Features

- WiFi and Ethernet connection display, with a `*` marker on the default route
- Public IP address, fetched over HTTPS with a fallback endpoint
- Local IP address
- VPN tunnel detection (WireGuard, OpenVPN, and anything else with a netdev),
  with live transfer totals and rate, shown in the popup
- Per-element visibility toggles, accent colours, and drag-to-reorder
- Sensible defaults; the rest is configurable via the config files (below)

## Screenshot

Network, Public IP and Local IP segments in the COSMIC panel:

![Network Info in the panel: Cafe_Clients  204.8.96.121  192.168.13.2](screenshot.png)

## Requirements

- The COSMIC desktop
- NetworkManager, running, for connection names and WiFi SSIDs. Without it the
  applet still runs, but shows no connection names. No `nmcli` or `ip` binaries
  are needed
- Rust **1.93+** to build from source

## Building

The project uses a [`justfile`](https://github.com/casey/just). Install `just`,
then:

```bash
just build   # release build -> target/release/cosmic-ext-net-info
```

Or without `just`:

```bash
cargo build --release
```

### Build dependencies

libcosmic pulls in Wayland and font stack crates that need development headers.
On Pop!_OS / Ubuntu:

```bash
sudo apt install build-essential pkg-config \
  libxkbcommon-dev libwayland-dev \
  libfontconfig-dev libfreetype-dev \
  libegl1-mesa-dev
```

The first build fetches libcosmic from git and takes 10–20 minutes.

## Installing

### Prebuilt tarball (no build required)

Each release attaches `cosmic-ext-net-info-0.2.0.tar.gz` alongside its
`sha256` file. Download both, then:

```bash
sha256sum -c cosmic-ext-net-info-0.2.0.tar.gz.sha256   # must print OK
tar -xzf cosmic-ext-net-info-0.2.0.tar.gz
./cosmic-ext-net-info-0.2.0/install.sh
```

The installer writes into `~/.local` and needs no root. Then log out and back
in so COSMIC picks up the applet.

### Prebuilt Flatpak (no build required)

Each release also attaches `cosmic-ext-net-info-0.2.0.flatpak` with its
`sha256` file:

```bash
sha256sum -c cosmic-ext-net-info-0.2.0.flatpak.sha256   # must print OK
flatpak install --user ./cosmic-ext-net-info-0.2.0.flatpak
```

Sandboxed install; the `org.freedesktop.Platform` 25.08 runtime is fetched
automatically if it is missing. Uninstall with
`flatpak uninstall --user io.github.AnyookDev.cosmic-ext-net-info`.

### From source, locally (no sudo)

```bash
just rootdir="$HOME" prefix=.local install
```

This installs the binary, desktop entry, icon, and metainfo into `~/.local`.
Make sure `~/.local/bin` is on your `PATH`, then log out and back in so COSMIC
picks up the applet.

### System-wide (needs root)

```bash
just install
```

### Uninstalling

```bash
just rootdir="$HOME" prefix=.local uninstall   # local
just uninstall                                 # system-wide
```

### Flatpak (build from source)

To build the Flatpak yourself from this repository instead of installing the
prebuilt bundle:

```bash
flatpak-builder --user --force-clean --install --repo=build-repo \
    build-dir flatpak/io.github.AnyookDev.cosmic-ext-net-info.json
```

It runs on `org.freedesktop.Platform` 25.08 with the Rust SDK extension — no
COSMIC runtime needed. Prebuilt bundles for releases are attached to the
[releases page](https://github.com/AnyookDev/cosmic-ext-net-info/releases)
(see above); not yet published to Flathub.

## Configuration

Left-click the applet to open its settings. That covers the common cases:
which elements are shown, their order (drag a row to move it), and each
element's accent colour.

Everything else lives in config files. COSMIC stores config as **one file per
key**, not a single file — each key is pretty-printed RON in its own
extensionless file:

```
~/.config/cosmic/io.github.AnyookDev.cosmic-ext-net-info/v1/<field_name>
```

For example, to change the text shown when there is no connection, edit
`.../v1/offline_text` and set it to `"No connection"`.

Available keys:

| Key | Type | Default | Meaning |
|-----|------|---------|---------|
| `segments` | list | see below | The panel elements, **in display order** |
| `offline_text` | string | `"Offline"` | Shown when there is no connection |

Each entry in `segments` has:

| Field | Type | Meaning |
|-------|------|---------|
| `segment` | enum | `Network`, `PublicIp`, or `LocalIp` |
| `enabled` | bool | Whether it appears in the panel |
| `accent` | bool | Whether it is accent-coloured |

The **order of `segments` is the order they appear in the panel**. The default
is `Network, PublicIp, LocalIp` with only `PublicIp` enabled.

**VPN is not a panel element.** Its state is detail rather than a glance-value,
so it appears only in the popup's "Current" section (click the applet), listed
last below the IP addresses, with each tunnel's transfer totals, current rate
and address. The section refreshes about every five seconds while the popup is
open. There is no VPN entry to enable, disable, reorder, or recolour.

A malformed `segments` list is repaired on load rather than rejected:
duplicates are dropped (keeping the first), and any missing segment is appended
with defaults — so a hand-edited file cannot leave the panel in a broken state.

### Schema version

The config folder is named for the schema version, currently `v1`. The version
changes only if an existing key's meaning changes, so settings carry over
between releases.

## Known limitations

**VPN detection is by interface name.** A tunnel is recognised if its interface
is up and named `wg*`, `tun*` or `tap*`. That covers WireGuard (wg-quick or
NetworkManager) and OpenVPN. It does **not** detect products that name their
interface differently, such as Tailscale (`tailscale0`), ZeroTier (`zt*`),
Netbird (`wt0`) or Nebula, and tunnels running in userspace mode have no network
interface to find at all.

**VPN health is traffic, not handshake.** The "Current" section shows how many
bytes have moved through a tunnel and the current rate, read from world-readable
interface counters, so no root access is needed. Rising numbers mean traffic is
flowing; they do not prove the tunnel is healthy. Handshake status needs root
and is not shown. A tunnel that is up but idle correctly reads `0 B`.

## How it works

The applet spawns no subprocesses and requires no root privileges. It reads
system state directly:

- interface state, VPN tunnels and their byte counters from `/sys/class/net`
- the default route from `/proc/net/route`
- interface addresses from `getifaddrs(3)`
- connection names and WiFi SSIDs from NetworkManager over D-Bus

The public IP is fetched over HTTPS. Because nothing depends on external
binaries, it works unchanged inside a Flatpak sandbox, whose runtime ships
neither `ip` nor `nmcli`.

## Licence

GPL-3.0-only. See [LICENSE](LICENSE).
