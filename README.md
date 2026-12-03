# Network Info

[![CI](https://github.com/AnyookDev/cosmic-ext-net-info/actions/workflows/ci.yml/badge.svg)](https://github.com/AnyookDev/cosmic-ext-net-info/actions/workflows/ci.yml)

A [COSMIC](https://system76.com/cosmic) panel applet that shows your network
connection, public IP address, and local IP address. VPN tunnel state and live
transfer are shown in the settings popup.

Written for people who switch between WiFi, wired Ethernet, and VPN tunnels
through the day.

## Features

- WiFi and Ethernet connection names in the panel, with a `*` marker on the default route
- Public IP address and local IP address, each toggleable and accent-colorable
- IPv6 addresses abbreviated in the panel, shown in full in the popup
- VPN tunnel detection (WireGuard, OpenVPN, and anything else with a netdev),
  with live transfer totals and rate, shown in the popup
- Drag-to-reorder segments; sensible defaults, with the rest configurable
  through config files (below)

## Screenshot

Network, Public IP and Local IP segments in the COSMIC panel:

![Network Info in the panel: Cafe_Clients  185.213.154.180  192.168.13.2](screenshot.png)

## Requirements

- The COSMIC desktop
- NetworkManager, running, for connection names and WiFi SSIDs. Without it the
  applet still runs, but shows no connection names. No `nmcli` or `ip` binaries
  are needed
- Rust **1.93+** — only needed to build from source; the prebuilt installs
  require neither this nor the build dependencies below

## Installing

Every [release](https://github.com/AnyookDev/cosmic-ext-net-info/releases)
carries two ready-made installs — a Flatpak and a native tarball — each with
its `sha256` file. No build required for either; see [Building from
source](#building-from-source) if you would rather compile it.

### Flatpak

```bash
sha256sum -c cosmic-ext-net-info-0.3.0.flatpak.sha256   # must print OK
flatpak install --user ./cosmic-ext-net-info-0.3.0.flatpak
```

The sandboxed install. The `org.freedesktop.Platform` 25.08 runtime is
fetched automatically if it is missing.

### Tarball (native install)

```bash
sha256sum -c cosmic-ext-net-info-0.3.0.tar.gz.sha256   # must print OK
tar -xzf cosmic-ext-net-info-0.3.0.tar.gz
./cosmic-ext-net-info-0.3.0/install.sh
```

Runs natively with full access to the host. The installer writes into
`~/.local` and needs no root.

### Finish either install

Log out and back in so COSMIC picks up the applet, then open the panel
settings applet picker and add "Network Info".

### Uninstalling

```bash
flatpak uninstall --user io.github.AnyookDev.cosmic-ext-net-info   # Flatpak

# Tarball / local install (also printed by the installer):
rm -f ~/.local/bin/cosmic-ext-net-info \
      ~/.local/share/applications/io.github.AnyookDev.cosmic-ext-net-info.desktop \
      ~/.local/share/metainfo/io.github.AnyookDev.cosmic-ext-net-info.metainfo.xml \
      ~/.local/share/icons/hicolor/scalable/apps/io.github.AnyookDev.cosmic-ext-net-info.svg

just rootdir="$HOME" prefix=.local uninstall   # built from source, local
just uninstall                                 # built from source, system-wide
```

## Building from source

Only needed if you prefer compiling over the two release artifacts above.

### Tarball (native binary)

The project uses a [`justfile`](https://github.com/casey/just). Install `just`,
then:

```bash
just                # release build -> target/release/cosmic-ext-net-info
just test           # run the test suite
just check          # clippy
just fmt            # format
```

Or without `just`:

```bash
cargo build --release
```

Install your build with `just rootdir="$HOME" prefix=.local install` (no sudo)
or `just install` (system-wide).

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

### Flatpak

To build the Flatpak yourself from this repository instead of installing the
prebuilt bundle:

```bash
flatpak-builder --user --force-clean --install --repo=build-repo \
    build-dir io.github.AnyookDev.cosmic-ext-net-info.json
```

It runs on `org.freedesktop.Platform` 25.08 with the Rust SDK extension — no
COSMIC runtime needed.

The manifest at the repository root carries a `dir` source so it builds from
this checkout. The copy submitted to the
[COSMIC Flatpak repository](https://github.com/pop-os/cosmic-flatpak) replaces
that source with a pinned `git` source (repository URL, release tag, and
commit), so the build is reproducible and offline.

## Configuration

Left-click the applet to open its settings. That covers the common cases:
which elements are shown, their order (drag a row to move it), and each
element's accent color.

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
| `accent` | bool | Whether it is accent-colored |

The **order of `segments` is the order they appear in the panel**. The default
is `Network, PublicIp, LocalIp` with only `PublicIp` enabled.

**VPN is not a panel element.** Its state is detail rather than a glance-value,
so it appears only in the popup's "Current" section (click the applet), listed
last below the IP addresses, with each tunnel's transfer totals, current rate
and address. The section refreshes about every five seconds while the popup is
open. There is no VPN entry to enable, disable, reorder, or recolor.

A malformed `segments` list is repaired on load rather than rejected:
duplicates are dropped (keeping the first), and any missing segment is appended
with defaults — so a hand-edited file cannot leave the panel in a broken state.

### Schema version

The config folder is named for the schema version, currently `v1`. The version
changes only if an existing key's meaning changes, so settings carry over
between releases.

## Known limitations

**VPN detection is by interface name.** A tunnel is recognized if its interface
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

The public IP is fetched over HTTPS every 30 seconds **while the Public IP
segment is enabled**, from `checkip.dedyn.io` (deSEC), falling back to
`am.i.mullvad.net`. Both are third-party services that see your IP address for
the request; switching the segment off stops all external requests. Because
nothing else depends on external binaries, the applet works unchanged inside a
Flatpak sandbox, whose runtime ships neither `ip` nor `nmcli`.

## License

GPL-3.0-only. See [LICENSE](LICENSE).