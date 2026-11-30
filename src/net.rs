//! Sandbox-native network data gathering.
//!
//! The applet must run inside a Flatpak sandbox, where the `org.freedesktop.Platform`
//! runtime provides neither `ip` (iproute2) nor `nmcli` (NetworkManager). This module
//! replaces those subprocess calls with sources that exist inside the sandbox:
//!
//! - `/sys/class/net/*/flags` + `operstate` — interface state (replaces `ip link show`)
//! - `/proc/net/route` — default route (replaces `ip route show default`)
//! - `getifaddrs(3)` — interface addresses (replaces `ip addr show`)
//! - NetworkManager D-Bus — connection names, types, SSIDs (replaces `nmcli`)
//!
//! Every parser here is a pure function over its input so it can be unit-tested
//! without a sandbox, a network, or a COSMIC session. Only the thin `read_*` wrappers
//! touch the filesystem or D-Bus.

use std::net::IpAddr;

/// `IFF_UP` — the interface is administratively up.
const IFF_UP: u32 = 0x1;

/// The subset of an interface's state this applet needs, read from sysfs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Interface {
    pub name: String,
    /// The raw bitmask from `/sys/class/net/<name>/flags`.
    pub flags: u32,
    /// The contents of `/sys/class/net/<name>/operstate`, trimmed.
    /// One of `up`, `down`, `unknown`, `dormant`, `lowerlayerdown`, `testing`,
    /// `notpresent`. Interfaces with no operstate file (some virtual devices)
    /// are treated as `unknown`.
    pub operstate: String,
}

impl Interface {
    /// Whether the interface is operationally usable.
    ///
    /// This is the sandbox-native equivalent of the Phase 0.1 fix. The kernel's own
    /// rule (`netif_oper_up()`) is `operstate == "up" || operstate == "unknown"`,
    /// and `ip`'s `LOWER_UP` flag is derived from exactly that — sysfs `flags` never
    /// carries `LOWER_UP`, so it cannot be read directly.
    ///
    /// Why this shape:
    /// - A disconnected NIC reports `flags` with `IFF_UP` set but `operstate = "down"`,
    ///   so it is correctly *not* up. The old `contains("UP")` text test called it up.
    /// - A live WireGuard interface reports `operstate = "unknown"`, so it *is* up.
    ///   Keying on `operstate == "up"` alone would break VPN detection.
    pub fn is_up(&self) -> bool {
        self.flags & IFF_UP != 0 && (self.operstate == "up" || self.operstate == "unknown")
    }

    /// Container/bridge/loopback interfaces that are never a user-facing connection.
    pub fn is_virtual(&self) -> bool {
        self.name.starts_with("docker")
            || self.name.starts_with("veth")
            || self.name.starts_with("br-")
            || self.name.starts_with("virbr")
            || self.name.starts_with("vnet")
            || self.name.starts_with("lo")
    }

    /// Interface-name prefixes indicating a VPN tunnel. Kept vendor-neutral: a tunnel
    /// may be `tun*`/`tap*` (OpenVPN and others) as well as `wg*`.
    pub fn is_tunnel_name(&self) -> bool {
        self.name.starts_with("wg") || self.name.starts_with("tun") || self.name.starts_with("tap")
    }
}

/// Read and parse `/proc/net/route`, returning the interface of the default route.
///
/// The file is a table; the default route is the row whose destination is
/// `00000000`. Fields are whitespace-separated: `Iface Destination Gateway ...`.
pub fn parse_proc_net_route(contents: &str) -> Option<String> {
    for line in contents.lines().skip(1) {
        let mut fields = line.split_whitespace();
        let Some(iface) = fields.next() else { continue };
        let Some(dest) = fields.next() else { continue };
        // Destination 0.0.0.0 in the file's hex format.
        if dest == "00000000" && !iface.is_empty() {
            return Some(iface.to_string());
        }
    }
    None
}

/// Read the sysfs interface list and their flags/operstate.
///
/// Reads `/sys/class/net/`, which the sandbox exposes read-only.
pub fn list_interfaces() -> Vec<Interface> {
    let Ok(entries) = std::fs::read_dir("/sys/class/net") else {
        return Vec::new();
    };

    let mut interfaces = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        // Interface names come from the kernel, but validate at the sink anyway
        // before building the sysfs paths below.
        if !crate::validate_device_name(&name) {
            continue;
        }

        let flags = std::fs::read_to_string(format!("/sys/class/net/{name}/flags"))
            .ok()
            .and_then(|s| u32::from_str_radix(s.trim().trim_start_matches("0x"), 16).ok())
            .unwrap_or(0);

        // Absent operstate (some virtual devices) is treated as "unknown", which
        // keeps such an interface visible rather than silently hiding it.
        let operstate = std::fs::read_to_string(format!("/sys/class/net/{name}/operstate"))
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|_| "unknown".to_string());

        interfaces.push(Interface {
            name,
            flags,
            operstate,
        });
    }

    interfaces.sort_by(|a, b| a.name.cmp(&b.name));
    interfaces
}

/// Live VPN tunnels: non-virtual interfaces whose name looks like a tunnel and which
/// are operationally up. Single source of truth (ROADMAP §5.3).
pub fn vpn_tunnels() -> Vec<String> {
    list_interfaces()
        .into_iter()
        .filter(|i| !i.is_virtual() && i.is_tunnel_name() && i.is_up())
        .map(|i| i.name)
        .collect()
}

/// Parse one `/sys/class/net/<if>/statistics/*_bytes` file: a decimal integer
/// followed by a newline. Anything else is `None` rather than a silent zero, so
/// an unreadable counter is never mistaken for an idle tunnel.
pub fn parse_counter(contents: &str) -> Option<u64> {
    contents.trim().parse().ok()
}

/// Cumulative `(rx_bytes, tx_bytes)` for an interface since it came up.
///
/// World-readable sysfs, so no privileges are needed, and visible inside the
/// Flatpak sandbox (verified against a live `wg0`). This is the one place the
/// applet builds a filesystem path from a name, so the name is validated here, at
/// the sink, before it is interpolated (ROADMAP §3). Returns `None` if the name is
/// rejected or either counter is missing or unparseable.
pub fn read_interface_counters(iface: &str) -> Option<(u64, u64)> {
    if !crate::validate_device_name(iface) {
        return None;
    }
    let read = |file: &str| {
        std::fs::read_to_string(format!("/sys/class/net/{iface}/statistics/{file}"))
            .ok()
            .and_then(|s| parse_counter(&s))
    };
    Some((read("rx_bytes")?, read("tx_bytes")?))
}

/// The interface carrying the default route, from `/proc/net/route`.
pub fn default_interface() -> Option<String> {
    let contents = std::fs::read_to_string("/proc/net/route").ok()?;
    parse_proc_net_route(&contents)
}

/// All interface addresses, from `getifaddrs(3)`.
///
/// `getifaddrs` is what `ip addr show` uses internally; it gives each interface's
/// IPv4 and IPv6 addresses with the interface name attached, which
/// `/proc/net/fib_trie` cannot do (it has addresses but no interface names).
///
/// # Safety
/// Calls `getifaddrs`/`freeifaddrs` and walks the returned linked list, dereferencing
/// each `sockaddr` according to its `sa_family`. The list is freed on every path
/// after a successful call.
pub fn interface_addresses() -> Vec<(String, IpAddr)> {
    let mut result = Vec::new();

    unsafe {
        let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut ifap) != 0 {
            return result;
        }

        let mut cur = ifap;
        while !cur.is_null() {
            let ifa = &*cur;
            if !ifa.ifa_addr.is_null() {
                if let Some(ip) = sockaddr_to_ip(ifa.ifa_addr) {
                    let name = std::ffi::CStr::from_ptr(ifa.ifa_name)
                        .to_string_lossy()
                        .into_owned();
                    result.push((name, ip));
                }
            }
            cur = ifa.ifa_next;
        }

        libc::freeifaddrs(ifap);
    }

    result
}

/// Convert a `sockaddr` to an `IpAddr`, for the address families we care about.
///
/// # Safety
/// `addr` must point to a valid `sockaddr` whose `sa_family` matches the cast made.
unsafe fn sockaddr_to_ip(addr: *const libc::sockaddr) -> Option<IpAddr> {
    match (*addr).sa_family as i32 {
        libc::AF_INET => {
            let sin = &*(addr as *const libc::sockaddr_in);
            // s_addr is network byte order; `Ipv4Addr::from(u32)` wants host order.
            Some(IpAddr::V4(std::net::Ipv4Addr::from(u32::from_be(
                sin.sin_addr.s_addr,
            ))))
        }
        libc::AF_INET6 => {
            let sin6 = &*(addr as *const libc::sockaddr_in6);
            Some(IpAddr::V6(std::net::Ipv6Addr::from(sin6.sin6_addr.s6_addr)))
        }
        _ => None,
    }
}

/// The IPv4 or IPv6 address of `iface`, preferring IPv4 (the applet's historical
/// behaviour and the more useful address to show).
pub fn interface_ip(iface: &str) -> Option<IpAddr> {
    let addrs: Vec<IpAddr> = interface_addresses()
        .into_iter()
        .filter(|(name, _)| name == iface)
        .map(|(_, ip)| ip)
        .filter(|ip| !ip.is_loopback())
        .collect();

    addrs
        .iter()
        .find(|ip| ip.is_ipv4())
        .or_else(|| addrs.first())
        .copied()
}

/// An active NetworkManager connection, as exposed over D-Bus.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveConnection {
    /// The connection name (e.g. `Wired connection 1`). Display-only.
    pub name: String,
    /// The NetworkManager connection type (e.g. `802-3-ethernet`, `802-11-wireless`,
    /// `wireguard`). NetworkManager reports these with dashes.
    pub conn_type: String,
    /// The interface name this connection is bound to, if any.
    pub device: Option<String>,
}

impl ActiveConnection {
    pub fn is_wifi(&self) -> bool {
        self.conn_type == "802-11-wireless"
    }

    pub fn is_ethernet(&self) -> bool {
        self.conn_type == "802-3-ethernet"
    }
}

/// NetworkManager D-Bus proxies. zbus generates typed async proxies from these
/// trait definitions at compile time.
mod nm {
    use zbus::zvariant::OwnedObjectPath;

    #[zbus::proxy(
        interface = "org.freedesktop.NetworkManager",
        default_service = "org.freedesktop.NetworkManager",
        default_path = "/org/freedesktop/NetworkManager"
    )]
    pub trait NetworkManager {
        #[zbus(property)]
        fn active_connections(&self) -> zbus::Result<Vec<OwnedObjectPath>>;
        #[zbus(property)]
        fn devices(&self) -> zbus::Result<Vec<OwnedObjectPath>>;
    }

    #[zbus::proxy(
        interface = "org.freedesktop.NetworkManager.Connection.Active",
        default_service = "org.freedesktop.NetworkManager"
    )]
    pub trait ActiveConnection {
        #[zbus(property)]
        fn id(&self) -> zbus::Result<String>;
        #[zbus(property, name = "Type")]
        fn conn_type(&self) -> zbus::Result<String>;
        #[zbus(property)]
        fn devices(&self) -> zbus::Result<Vec<OwnedObjectPath>>;
    }

    #[zbus::proxy(
        interface = "org.freedesktop.NetworkManager.Device",
        default_service = "org.freedesktop.NetworkManager"
    )]
    pub trait Device {
        #[zbus(property)]
        fn interface(&self) -> zbus::Result<String>;
    }
}

/// The system D-Bus connection, created once and reused.
///
/// `None` if the bus is unavailable (no NetworkManager, or a sandbox without
/// `--socket=system-bus`). Callers degrade gracefully.
///
/// This used to call `zbus::Connection::system()` on every invocation, which is
/// once per network refresh (every 5 s) plus once per `wifi_ssid` call. Each
/// call opens a fresh socket, runs the SASL handshake and spawns a zbus executor
/// task; nothing closed them, so they accumulated. Caching one connection is the
/// same thing the shared HTTP client below does, and for the same reason.
///
/// A cached connection is discarded once it reports `is_closed`, so a dropped
/// bus is rebuilt rather than wedging every NetworkManager query forever.
pub async fn system_bus() -> Option<zbus::Connection> {
    use std::sync::{Mutex, OnceLock};

    static BUS: OnceLock<Mutex<Option<zbus::Connection>>> = OnceLock::new();
    let slot = BUS.get_or_init(|| Mutex::new(None));

    // Return the cached connection if it is still open. The guard is dropped
    // before the `await` below, so this future stays `Send`.
    if let Some(bus) = slot.lock().unwrap().as_ref() {
        if !bus.is_closed() {
            return Some(bus.clone());
        }
    }

    let bus = zbus::Connection::system().await.ok()?;

    // Another caller may have won the race while we were connecting; keep the
    // first usable one and hand back a clone either way.
    let mut guard = slot.lock().unwrap();
    match guard.as_ref() {
        Some(existing) if !existing.is_closed() => return Some(existing.clone()),
        _ => *guard = Some(bus.clone()),
    }
    Some(bus)
}

/// Enumerate active connections over D-Bus. Replaces `nmcli connection show --active`.
///
/// Returns an empty list on any D-Bus failure, so a missing or unreachable
/// NetworkManager degrades to "no named connections" rather than an error.
pub async fn active_connections(bus: &zbus::Connection) -> Vec<ActiveConnection> {
    use nm::{ActiveConnectionProxy, DeviceProxy, NetworkManagerProxy};

    let Ok(nm) = NetworkManagerProxy::new(bus).await else {
        return Vec::new();
    };
    let Ok(paths) = nm.active_connections().await else {
        return Vec::new();
    };

    let mut connections = Vec::new();
    for path in paths {
        let Ok(proxy) = ActiveConnectionProxy::builder(bus).path(path.clone()) else {
            continue;
        };
        let Ok(proxy) = proxy.build().await else {
            continue;
        };

        let Ok(name) = proxy.id().await else { continue };
        let conn_type = proxy.conn_type().await.unwrap_or_default();

        // First device on the connection, if any.
        let device = match proxy.devices().await {
            Ok(devices) => {
                let mut found = None;
                for dev_path in devices {
                    let Ok(dev) = DeviceProxy::builder(bus).path(dev_path) else {
                        continue;
                    };
                    if let Ok(dev) = dev.build().await {
                        if let Ok(iface) = dev.interface().await {
                            found = Some(iface);
                            break;
                        }
                    }
                }
                found
            }
            Err(_) => None,
        };

        connections.push(ActiveConnection {
            name,
            conn_type,
            device,
        });
    }

    connections
}

/// The SSID of the WiFi device `iface` is connected to, over D-Bus.
///
/// Replaces `nmcli dev wifi list`. The SSID is an array of bytes on the wire and is
/// not guaranteed to be valid UTF-8, so it is decoded lossily.
pub async fn wifi_ssid(bus: &zbus::Connection, iface: &str) -> Option<String> {
    use nm::DeviceProxy;

    let Ok(nm) = nm::NetworkManagerProxy::new(bus).await else {
        return None;
    };
    let Ok(devices) = nm.devices().await else {
        return None;
    };

    for dev_path in devices {
        let Ok(dev) = DeviceProxy::builder(bus).path(dev_path.clone()) else {
            continue;
        };
        let Ok(dev) = dev.build().await else {
            continue;
        };
        if dev.interface().await.as_deref() != Ok(iface) {
            continue;
        }
        return active_ap_ssid(bus, &dev_path).await;
    }

    None
}

/// Read `Ssid` from a device's `ActiveAccessPoint`.
async fn active_ap_ssid(
    bus: &zbus::Connection,
    device: &zbus::zvariant::ObjectPath<'_>,
) -> Option<String> {
    use zbus::proxy;

    #[proxy(
        interface = "org.freedesktop.NetworkManager.Device.Wireless",
        default_service = "org.freedesktop.NetworkManager"
    )]
    trait Wireless {
        #[zbus(property)]
        fn active_access_point(&self) -> zbus::Result<zbus::zvariant::OwnedObjectPath>;
    }

    #[proxy(
        interface = "org.freedesktop.NetworkManager.AccessPoint",
        default_service = "org.freedesktop.NetworkManager"
    )]
    trait AccessPoint {
        #[zbus(property)]
        fn ssid(&self) -> zbus::Result<Vec<u8>>;
    }

    let wireless = WirelessProxy::builder(bus)
        .path(device.clone())
        .ok()?
        .build()
        .await
        .ok()?;
    let ap_path = wireless.active_access_point().await.ok()?;
    if ap_path.as_str() == "/" {
        return None;
    }
    let ap = AccessPointProxy::builder(bus)
        .path(ap_path)
        .ok()?
        .build()
        .await
        .ok()?;
    let bytes = ap.ssid().await.ok()?;
    if bytes.is_empty() {
        return None;
    }
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

// Phase 4 (VPN liveness) uses `/sys/class/net/<iface>/statistics/{rx,tx}_bytes`
// (`read_interface_counters`). NetworkManager's `Device.Statistics` D-Bus
// interface was the alternative, but it only exists for NM-managed devices, and
// wg-quick tunnels are not NM-managed — sysfs is the one source that covers every
// kind of tunnel.

#[cfg(test)]
mod tests {
    use super::*;

    // ---- byte counters ----------------------------------------------------

    #[test]
    fn parses_a_sysfs_counter() {
        // sysfs files end in a newline.
        assert_eq!(parse_counter("2268\n"), Some(2268));
        assert_eq!(parse_counter("0\n"), Some(0));
        assert_eq!(parse_counter("18446744073709551615"), Some(u64::MAX));
    }

    #[test]
    fn rejects_unparseable_counters() {
        // An unreadable counter must be None, never a silent 0 that would read
        // as an idle tunnel.
        assert_eq!(parse_counter(""), None);
        assert_eq!(parse_counter("abc"), None);
        assert_eq!(parse_counter("-5"), None);
        assert_eq!(parse_counter("12 34"), None);
    }

    #[test]
    fn counters_refuse_a_path_traversing_name() {
        // Validated at the sink (ROADMAP §3): these must never reach the filesystem.
        for name in ["../../etc/shadow", "wg0/../..", "..", "", "a/b"] {
            assert_eq!(read_interface_counters(name), None, "{name}");
        }
    }

    #[test]
    fn counters_for_a_missing_interface_are_none() {
        assert_eq!(read_interface_counters("nonexistent9"), None);
    }

    #[test]
    fn counters_for_loopback_are_readable() {
        // `lo` exists on every Linux host, so this exercises the real sysfs read.
        assert!(read_interface_counters("lo").is_some());
    }

    // ---- parse_proc_net_route --------------------------------------------

    // Real `/proc/net/route` from a machine with one default route.
    const ROUTE_TABLE: &str =
        "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT\n\
enp1s0\t00000000\t017AA8C0\t0003\t0\t0\t100\t00000000\t0\t0\t0\n\
enp1s0\t007AA8C0\t00000000\t0001\t0\t0\t100\t00FFFFFF\t0\t0\t0";

    #[test]
    fn finds_default_interface() {
        assert_eq!(
            parse_proc_net_route(ROUTE_TABLE),
            Some("enp1s0".to_string())
        );
    }

    #[test]
    fn no_default_route_yields_none() {
        let only_subnet = "Iface\tDestination\tGateway\nenp1s0\t007AA8C0\t00000000\t0001";
        assert_eq!(parse_proc_net_route(only_subnet), None);
    }

    #[test]
    fn empty_route_table_yields_none() {
        assert_eq!(parse_proc_net_route(""), None);
        assert_eq!(parse_proc_net_route("Iface\tDestination\n"), None);
    }

    #[test]
    fn default_route_not_in_first_row() {
        let table = "Iface\tDestination\tGateway\n\
wlan0\t007AA8C0\t00000000\t0001\n\
wg0\t00000000\t00000000\t0003";
        assert_eq!(parse_proc_net_route(table), Some("wg0".to_string()));
    }

    // ---- Interface::is_up -------------------------------------------------
    //
    // The flag values are real sysfs readings. Note sysfs `flags` never carries
    // LOWER_UP (0x10000) — `ip` derives that from operstate.

    fn iface(name: &str, flags: u32, operstate: &str) -> Interface {
        Interface {
            name: name.to_string(),
            flags,
            operstate: operstate.to_string(),
        }
    }

    #[test]
    fn up_interface_with_carrier_is_up() {
        // enp1s0: flags 0x1003 = UP|BROADCAST|MULTICAST, operstate up
        assert!(iface("enp1s0", 0x1003, "up").is_up());
    }

    #[test]
    fn disconnected_interface_is_not_up() {
        // The Phase 0.1 bug: IFF_UP set but operstate down. The old
        // `contains("UP")` text test called this up.
        assert!(!iface("enp2s0", 0x1003, "down").is_up());
    }

    #[test]
    fn wireguard_up_is_up_despite_operstate_unknown() {
        // A live wg interface reports operstate unknown; must still be up.
        assert!(iface("wg0", 0x10d1, "unknown").is_up());
    }

    #[test]
    fn wireguard_down_is_not_up() {
        // No IFF_UP bit.
        assert!(!iface("wg0", 0x10d0, "down").is_up());
    }

    #[test]
    fn loopback_is_up_but_virtual() {
        // lo: flags 0x9 = UP|LOOPBACK, operstate unknown
        let lo = iface("lo", 0x9, "unknown");
        assert!(lo.is_up());
        assert!(lo.is_virtual());
        assert!(!lo.is_tunnel_name());
    }

    #[test]
    fn missing_operstate_treated_as_unknown() {
        // Virtual devices may have no operstate file; that maps to "unknown".
        assert!(iface("veth0", 0x1003, "unknown").is_up());
    }

    // ---- classification ---------------------------------------------------

    #[test]
    fn classifies_virtual_interfaces() {
        for name in ["docker0", "veth1234", "br-abc", "virbr0", "vnet3", "lo"] {
            assert!(iface(name, 0x1003, "up").is_virtual(), "{name}");
        }
    }

    #[test]
    fn classifies_tunnel_names() {
        for name in ["wg0", "tun0", "tap7"] {
            assert!(iface(name, 0x10d1, "unknown").is_tunnel_name(), "{name}");
        }
    }

    #[test]
    fn ethernet_is_not_a_tunnel() {
        let eth = iface("enp1s0", 0x1003, "up");
        assert!(!eth.is_tunnel_name());
        assert!(!eth.is_virtual());
    }

    #[test]
    fn only_live_tunnels_survive_filtering() {
        let all = vec![
            iface("lo", 0x9, "unknown"),
            iface("enp1s0", 0x1003, "up"),
            iface("enp2s0", 0x1003, "down"), // disconnected NIC
            iface("wg0", 0x10d1, "unknown"), // live tunnel
            iface("wg1", 0x10d0, "down"),    // down tunnel
        ];
        let tunnels: Vec<String> = all
            .into_iter()
            .filter(|i| !i.is_virtual() && i.is_tunnel_name() && i.is_up())
            .map(|i| i.name)
            .collect();
        assert_eq!(tunnels, vec!["wg0"]);
    }

    // ---- ActiveConnection -------------------------------------------------

    #[test]
    fn classifies_connection_types() {
        let wifi = ActiveConnection {
            name: "Home".into(),
            conn_type: "802-11-wireless".into(),
            device: Some("wlan0".into()),
        };
        let eth = ActiveConnection {
            name: "Wired connection 1".into(),
            conn_type: "802-3-ethernet".into(),
            device: Some("enp1s0".into()),
        };
        assert!(wifi.is_wifi());
        assert!(!wifi.is_ethernet());
        assert!(eth.is_ethernet());
        assert!(!eth.is_wifi());
    }

    #[test]
    fn connection_name_with_spaces_is_preserved() {
        // Regression for Phase 0.2: the stock NM wired connection name must
        // survive. It is display-only, so it takes no validation.
        let conn = ActiveConnection {
            name: "Wired connection 1".into(),
            conn_type: "802-3-ethernet".into(),
            device: None,
        };
        assert_eq!(conn.name, "Wired connection 1");
    }

    // ---- system_bus -------------------------------------------------------

    /// The cached connection must be *reused*, not rebuilt. This is the fix for
    /// the panel CPU burn: every refresh used to open a new system bus
    /// connection, and the abandoned ones accumulated.
    ///
    /// Skips itself where there is no system bus (a sandbox without
    /// `--socket=system-bus`, or CI), since the function is documented to
    /// degrade to `None` there.
    #[test]
    fn system_bus_is_reused_across_calls() {
        // A manual current-thread runtime: `tokio` is declared with only
        // `rt` + `time`, so `#[tokio::test]` (which needs the `macros` feature)
        // is not available.
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let (first, second) = rt.block_on(async {
            let a = system_bus().await;
            let b = system_bus().await;
            (a, b)
        });

        let (Some(first), Some(second)) = (first, second) else {
            eprintln!("no system bus available; skipping");
            return;
        };
        // Same unique bus name == the same connection, reused.
        assert_eq!(first.unique_name(), second.unique_name());
    }
}
