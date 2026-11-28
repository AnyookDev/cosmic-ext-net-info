# Network Info

A [COSMIC](https://system76.com/cosmic) panel applet that shows your network
connection, VPN tunnel state, public IP address, and local IP address, so you
can glance at the panel and confirm what you are on.

Written for people who switch between WiFi, wired Ethernet, and VPN tunnels
through the day.

## Features

- WiFi and Ethernet connection display, with a `*` marker on the default route
- VPN tunnel detection (WireGuard, OpenVPN, and anything else with a netdev)
- Public IP address, fetched over HTTPS with a fallback endpoint
- Local IP address
- Per-element visibility toggles, accent colours, and drag-to-reorder
- Sensible defaults; the rest is configurable via the config files (below)

## Screenshot

<!-- TODO: add a panel screenshot once the UI work (Phase 3) lands and a
     COSMIC session is available to capture one. -->

## Requirements

- The COSMIC desktop
- NetworkManager (`nmcli`) and `iproute2` (`ip`) at runtime — both are standard
  on COSMIC systems
- Rust **1.71+** to build from source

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

### Locally (no sudo)

```bash
just install
```

This installs the binary, desktop entry, icon, and metainfo into `~/.local`.
Make sure `~/.local/bin` is on your `PATH`, then log out and back in so COSMIC
picks up the applet.

### System-wide

```bash
just install-system
```

### Uninstalling

```bash
just uninstall          # local
just uninstall-system   # system-wide
```

### Flatpak

Not yet available — Flatpak packaging is planned (see the roadmap). This section
will be updated when the Flathub submission lands.

## Configuration

Left-click the applet to open its settings. That covers the common cases:
which elements are shown, their order (drag a row to move it), and each
element's accent colour.

Everything else lives in config files. COSMIC stores config as **one file per
key**, not a single file — each key is pretty-printed RON in its own
extensionless file:

```
~/.config/cosmic/io.github.AnyookDev.cosmic-ext-net-info/v3/<field_name>
```

For example, to change the text shown when there is no connection, edit
`.../v3/offline_text` and set it to `"No connection"`.

Available keys:

| Key | Type | Default | Meaning |
|-----|------|---------|---------|
| `segments` | list | see below | The panel elements, **in display order** |
| `separator` | string | `""` (none) | Text between adjacent panel items |
| `offline_text` | string | `"Offline"` | Shown when there is no connection |
| `vpn_idle_text` | string | `"•"` | Shown when no tunnel is up |

Each entry in `segments` has:

| Field | Type | Meaning |
|-------|------|---------|
| `segment` | enum | `Network`, `Vpn`, `PublicIp`, or `LocalIp` |
| `enabled` | bool | Whether it appears in the panel |
| `accent` | bool | Whether it is accent-coloured |
| `label` | string | Optional override; empty uses the built-in name |

The **order of `segments` is the order they appear in the panel**. The default
is `Network, Vpn, PublicIp, LocalIp` with only `PublicIp` enabled.

A malformed `segments` list is repaired on load rather than rejected:
duplicates are dropped (keeping the first), and any missing segment is appended
with defaults — so a hand-edited file cannot leave the panel in a broken state.

### Version note

The schema is at `v3`. The `v2` layout used separate `show_*` and `*_accent`
booleans and could not express a free ordering; **v2 settings are not migrated**,
so a customised v2 configuration returns to defaults once. The defaults did not
change, so most users will notice nothing.

## How it works

The applet reads system state from `ip` and `nmcli`, and fetches the public IP
over HTTPS. It spawns no shell — every subprocess is invoked with an argument
array — and requires no root privileges.

## Licence

GPL-3.0-only. See [LICENSE](LICENSE).
