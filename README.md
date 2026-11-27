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
- Per-element visibility toggles, accent colours, and layout presets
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

Right-click the applet and open its settings for the common options. Everything
else lives in config files.

COSMIC stores config as **one file per key**, not a single file — each key is
pretty-printed RON in its own extensionless file:

```
~/.config/cosmic/io.github.AnyookDev.cosmic-ext-net-info/v2/<field_name>
```

For example, to turn off accent colours for the VPN element, edit
`.../v2/vpn_accent` and set it to `false`.

Available keys:

| Key | Type | Default | Meaning |
|-----|------|---------|---------|
| `layout` | enum | `NetworkThenIp` | `NetworkThenIp` or `IpThenNetwork` |
| `ip_order` | enum | `PublicThenLocal` | `PublicThenLocal` or `LocalThenPublic` |
| `show_network` | bool | `false` | Show the network connection |
| `show_vpn` | bool | `false` | Show VPN tunnel state |
| `show_public_ip` | bool | `true` | Show the public IP |
| `show_local_ip` | bool | `false` | Show the local IP |
| `network_accent` | bool | `true` | Accent-colour the network element |
| `vpn_accent` | bool | `false` | Accent-colour the VPN element |
| `public_ip_accent` | bool | `true` | Accent-colour the public IP |
| `local_ip_accent` | bool | `false` | Accent-colour the local IP |

Changing the schema bumps the `v2` in the path; the loader migrates existing
config from the previous version automatically.

## How it works

The applet reads system state from `ip` and `nmcli`, and fetches the public IP
over HTTPS. It spawns no shell — every subprocess is invoked with an argument
array — and requires no root privileges.

## Licence

GPL-3.0-only. See [LICENSE](LICENSE).
