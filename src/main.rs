use cosmic::app::Core;
use cosmic::cosmic_config::{self, cosmic_config_derive::CosmicConfigEntry, CosmicConfigEntry};
use cosmic::iced::core::text::{Ellipsize, EllipsizeHeightLimit};
use cosmic::iced::futures::SinkExt;
use cosmic::iced::platform_specific::shell::commands::popup::{destroy_popup, get_popup};
use cosmic::iced::{window::Id, Alignment, Length, Limits, Subscription};
use cosmic::prelude::*;
use cosmic::widget::{self, settings};
use serde::{Deserialize, Serialize};
use std::net::IpAddr;
use std::time::{Duration, Instant};
use tokio::time;

mod net;

const APP_ID: &str = "io.github.AnyookDev.cosmic-ext-net-info";
const NETWORK_REFRESH_INTERVAL: Duration = Duration::from_secs(5);
const PUBLIC_IP_REFRESH_INTERVAL: Duration = Duration::from_secs(30);
/// A public-IP fetch that has not reported back within this window is treated
/// as lost. Two sequential 5s HTTP timeouts plus process overhead fit
/// comfortably; anything longer means the task was dropped. See `ip_fetch_in_flight`.
const PUBLIC_IP_FETCH_TIMEOUT: Duration = Duration::from_secs(20);

type Error = Box<dyn std::error::Error + Send + Sync>;

/// One element the panel can display.
///
/// The order of segments in the config *is* the order they appear in the panel.
/// This replaces the earlier two-group model (a network group and an IP group,
/// swappable as wholes), which could not express "VPN before network" — the
/// concrete gap this phase exists to close.
///
/// VPN is deliberately **not** a panel segment. A tunnel's state is detail, not
/// a glance-value, so it lives in the popup's "Current" section only; the panel
/// carries Network, PublicIp and LocalIp. See `format_current`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Segment {
    Network,
    PublicIp,
    LocalIp,
}

impl Segment {
    /// Every segment, in the default order.
    pub const ALL: [Segment; 3] = [Segment::Network, Segment::PublicIp, Segment::LocalIp];

    /// Short human-readable name, for the settings UI.
    pub fn label(self) -> &'static str {
        match self {
            Segment::Network => "Network",
            Segment::PublicIp => "Public IP",
            Segment::LocalIp => "Local IP",
        }
    }

    /// Whether this segment is shown by default.
    pub fn default_enabled(self) -> bool {
        matches!(self, Segment::PublicIp)
    }

    /// Whether this segment is accent-coloured by default.
    pub fn default_accent(self) -> bool {
        matches!(self, Segment::Network | Segment::PublicIp)
    }
}

/// A segment plus its per-segment settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SegmentConfig {
    pub segment: Segment,
    pub enabled: bool,
    pub accent: bool,
}

impl SegmentConfig {
    /// Defaults for `segment`: only the public IP is shown, matching the
    /// applet's long-standing default.
    pub fn new(segment: Segment) -> Self {
        Self {
            segment,
            enabled: segment.default_enabled(),
            accent: segment.default_accent(),
        }
    }
}

/// Panel configuration.
///
/// **The schema version below is a promise to users.** It names the config
/// folder (`.../v1/`), and a change to the *shape* of an existing key — removing
/// or renaming a key or enum variant, or changing a type — needs a bump and a
/// decision about migrating what users already have. Adding a new key does not:
/// a missing file falls back to its default. Do not bump casually.
#[derive(Debug, Clone, CosmicConfigEntry, PartialEq, Serialize, Deserialize)]
#[version = 1]
pub struct NetMonitorConfig {
    /// Segments in display order. `validate` guarantees this holds each of the
    /// three segments exactly once.
    pub segments: Vec<SegmentConfig>,

    /// Shown for the network element when there is no connection.
    #[serde(default = "default_offline_text")]
    pub offline_text: String,
}

fn default_offline_text() -> String {
    "Offline".to_string()
}

impl Default for NetMonitorConfig {
    fn default() -> Self {
        Self {
            segments: Segment::ALL
                .iter()
                .copied()
                .map(SegmentConfig::new)
                .collect(),
            offline_text: default_offline_text(),
        }
    }
}

impl NetMonitorConfig {
    /// Validate and repair config on load.
    ///
    /// Manual edits, a truncated file, or a future schema change could leave the
    /// list missing a segment, holding duplicates, or empty. Rather than trust
    /// it, rebuild a well-formed list: any segment present keeps its settings,
    /// and anything missing is appended with defaults. Order is preserved.
    fn validate(&mut self) {
        let mut repaired: Vec<SegmentConfig> = Vec::with_capacity(Segment::ALL.len());

        // Keep the user's order and settings for each segment seen once.
        for existing in &self.segments {
            if repaired.iter().any(|s| s.segment == existing.segment) {
                continue; // duplicate — drop it
            }
            repaired.push(existing.clone());
        }

        // Append anything missing, so the picker and panel always have all three.
        for segment in Segment::ALL {
            if !repaired.iter().any(|s| s.segment == segment) {
                repaired.push(SegmentConfig::new(segment));
            }
        }

        self.segments = repaired;

        if self.enabled_segments().next().is_none() {
            eprintln!("Warning: All segments disabled in config, showing placeholder");
        }
    }

    /// The enabled segments, in display order.
    pub fn enabled_segments(&self) -> impl Iterator<Item = &SegmentConfig> {
        self.segments.iter().filter(|s| s.enabled)
    }

    /// Apply a new display order (Phase 3.4).
    ///
    /// Called with the key order a drag produced. Any segment missing from
    /// `order` keeps its current settings and is appended, so a stale or
    /// partial list cannot drop an element. Unknown orderings are ignored
    /// rather than trusted.
    pub fn reorder_segments(&mut self, order: &[Segment]) {
        let mut reordered: Vec<SegmentConfig> = Vec::with_capacity(self.segments.len());

        // Take segments in the requested order, keeping each one's settings.
        for segment in order {
            if reordered.iter().any(|s| s.segment == *segment) {
                continue; // duplicate in the incoming order
            }
            if let Some(existing) = self.segments.iter().find(|s| s.segment == *segment) {
                reordered.push(existing.clone());
            }
        }

        // Append anything the caller left out, in its previous relative order.
        for existing in &self.segments {
            if !reordered.iter().any(|s| s.segment == existing.segment) {
                reordered.push(existing.clone());
            }
        }

        // Only accept the change if it still holds every segment exactly once.
        if reordered.len() == Segment::ALL.len() {
            self.segments = reordered;
        }
    }
}

// Security: strict validation for values that reach argv or a filesystem path.
// ROADMAP §3: "Strict means ASCII" — `is_alphanumeric()` is Unicode-aware and
// would accept `é`, `²`, Arabic-Indic digits. Not exploitable for argv (no shell
// is spawned), but wrong for a boundary check, and wrong for the /sys paths that
// arrive in Phase 4.
//
// Deliberately NOT used for display-only values such as nmcli *connection names*
// (`Wired connection 1`) or WiFi SSIDs — those are never passed to argv or a path,
// and filtering them only drops legitimate entries from the panel. See 0.2.
fn validate_device_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() < 64
        // `.` is allowed because kernel interface names use it for VLAN
        // subinterfaces (`eth0.100`); rejecting it would drop legitimate
        // interfaces, the same failure mode as 0.2. A single `.` cannot traverse
        // a path — that needs `/`, which is still rejected — but `..` can, so it
        // is blocked explicitly below.
        && !name.contains("..")
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.')
}

/// What the popup shows about one live VPN tunnel (Phase 4).
///
/// Deliberately vendor-neutral: everything here comes from the interface itself
/// (sysfs counters, `getifaddrs`), so it works for any tunnel the detection
/// finds, whether wg-quick, NetworkManager-managed, or OpenVPN.
#[derive(Debug, Clone, PartialEq)]
pub struct TunnelStats {
    pub name: String,
    /// Cumulative `(rx, tx)` bytes since the interface came up. `None` if the
    /// counters could not be read — which is not the same as `Some((0, 0))`, an
    /// idle tunnel.
    pub counters: Option<(u64, u64)>,
    /// When `counters` was read, so a rate can be derived between two samples.
    pub sampled_at: Instant,
    /// Combined throughput in bytes/second over the last interval. `None` until
    /// there are two samples to compare — never a misleading `0 B/s`.
    pub rate: Option<u64>,
    /// The tunnel's own address, from `getifaddrs`.
    pub ip: Option<IpAddr>,
}

/// Shortest gap between two samples that still yields a rate. Well under the 5 s
/// refresh interval, so normal refreshes always qualify; it only filters the
/// back-to-back fetches at startup or after a VPN state change.
const MIN_RATE_INTERVAL: Duration = Duration::from_secs(2);

/// Fill in `rate` on `new` by comparing against the previous sample of the same
/// tunnel. Pure so the edge cases are unit-tested.
///
/// A rate is left `None` when the tunnel is new, when the two samples are less
/// than `MIN_RATE_INTERVAL` apart, or when a counter went *backwards* — the
/// interface was taken down and up, which resets its counters, and a negative
/// delta must not become a huge unsigned rate.
///
/// The minimum interval matters: at startup the initial fetch and the refresh
/// timer's first tick land milliseconds apart, and the counters have barely moved
/// between them, so the "rate" came out as 0 B/s on a busy tunnel — exactly the
/// misleading reading a missing rate is meant to avoid. Samples that close
/// together say nothing reliable about throughput, so no rate is shown until a
/// proper interval has passed.
fn apply_rates(prev: &[TunnelStats], new: &mut [TunnelStats]) {
    for stats in new.iter_mut() {
        stats.rate = prev.iter().find(|p| p.name == stats.name).and_then(|p| {
            let (old_rx, old_tx) = p.counters?;
            let (rx, tx) = stats.counters?;
            let elapsed = stats.sampled_at.checked_duration_since(p.sampled_at)?;
            if elapsed < MIN_RATE_INTERVAL || rx < old_rx || tx < old_tx {
                return None;
            }
            let secs = elapsed.as_secs_f64();
            Some((((rx - old_rx) + (tx - old_tx)) as f64 / secs) as u64)
        });
    }
}

/// Human-readable byte count, 1024-based: `820 B`, `1.2 KB`, `340.0 MB`.
/// Human-readable byte count, 1024-based: `820 B`, `1.2 KB`, `340.0 MB`.
///
/// Value and unit are joined with a non-breaking space so a line containing
/// several of these never wraps between a number and its unit (`· 12` on one
/// line, `KB/s` on the next), which reads as broken text. Wrapping only ever
/// happens between complete tokens.
fn format_bytes(bytes: u64) -> String {
    const NBSP: char = '\u{a0}'; // value and unit must not separate when wrapping
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    if bytes < 1024 {
        return format!("{bytes}{NBSP}B");
    }
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1}{NBSP}{}", UNITS[unit])
}

impl TunnelStats {
    /// The transfer line, Android-style: cumulative totals plus, when known,
    /// the current rate. No prefix: the popup is only 360px wide, and the
    /// heading bought nothing the arrows do not. `None` if the counters were
    /// unreadable, so the line is omitted rather than showing a zero that looks
    /// like an idle tunnel.
    fn transfer_line(&self) -> Option<String> {
        let (rx, tx) = self.counters?;
        let mut line = format!("↑{} ↓{}", format_bytes(tx), format_bytes(rx));
        if let Some(rate) = self.rate {
            line.push_str(&format!(" · {}/s", format_bytes(rate)));
        }
        Some(line)
    }
}

/// Marker line `format_current` emits between the IP lines and the VPN section.
/// The popup renders it as a real horizontal rule; as plain text it is a row of
/// `─`, so the string stays readable on its own.
const CURRENT_DIVIDER: &str = "────────────────────────";

#[derive(Debug, Clone)]
pub struct NetworkInfo {
    pub wifi_networks: Vec<String>,
    pub ethernet_interfaces: Vec<String>,
    pub vpn_tunnels: Vec<String>,
    /// Per-tunnel detail for the popup's "Current" section; one entry per name in `vpn_tunnels`.
    pub vpn_stats: Vec<TunnelStats>,
    pub default_interface: Option<String>,
}

impl NetworkInfo {
    pub fn is_offline(&self) -> bool {
        self.wifi_networks.is_empty() && self.ethernet_interfaces.is_empty()
    }

    /// Full detail for the popup's "Current" section (formerly the Phase 3.2
    /// hover tooltip, moved because a tooltip cannot refresh while open).
    ///
    /// The panel item must stay narrow, so it shows an abbreviated form; this is
    /// where the complete picture goes — every connection, both full IPs, and
    /// tunnel state. Pure, so it is unit-tested like the other formatters.
    ///
    /// `public_ip` is `None` when the Public IP segment is off: the applet
    /// does not contact external servers for an address the user has hidden, so
    /// there is nothing to show, and the line is omitted rather than stuck on
    /// "Loading...".
    pub fn format_current(&self, public_ip: Option<&str>, local_ip: &str) -> String {
        let mut lines: Vec<String> = Vec::new();

        if self.wifi_networks.is_empty() {
            lines.push("WiFi: —".to_string());
        } else {
            lines.push(format!("WiFi: {}", self.wifi_networks.join(", ")));
        }

        if self.ethernet_interfaces.is_empty() {
            lines.push("Ethernet: —".to_string());
        } else {
            lines.push(format!("Ethernet: {}", self.ethernet_interfaces.join(", ")));
        }

        match self.default_interface.as_deref() {
            Some(iface) => lines.push(format!("Default route: {iface}")),
            None => lines.push("Default route: —".to_string()),
        }

        if let Some(public_ip) = public_ip {
            lines.push(format!("Public IP: {public_ip}"));
        }
        lines.push(format!("Local IP: {local_ip}"));

        // VPN last: it is the least glanceable detail, and keeping it below the
        // addresses means the common lines never move as tunnels come and go.
        if self.vpn_tunnels.is_empty() {
            lines.push("VPN: none".to_string());
        } else {
            lines.push(CURRENT_DIVIDER.to_string());
            lines.push(format!("VPN: {}", self.vpn_tunnels.join(", ")));

            // Per-tunnel detail (not summed: a total would hide which tunnel is
            // carrying traffic). With one tunnel the lines stand alone; with
            // several each block is labelled with the tunnel's name.
            let labelled = self.vpn_stats.len() > 1;
            for stats in &self.vpn_stats {
                if labelled {
                    lines.push(stats.name.clone());
                }
                if let Some(transfer) = stats.transfer_line() {
                    lines.push(transfer);
                }
                if let Some(ip) = stats.ip {
                    lines.push(format!("IP: {ip}"));
                }
            }
        }

        lines.join("\n")
    }

    pub fn format_networks(&self, offline_text: &str) -> String {
        if self.is_offline() {
            return offline_text.to_string();
        }

        let total_connections = self.wifi_networks.len() + self.ethernet_interfaces.len();
        let show_indicator = total_connections > 1;

        let wifi_part = self
            .wifi_networks
            .iter()
            .map(|wifi| {
                if show_indicator && Some(wifi.as_str()) == self.default_interface.as_deref() {
                    format!("{}*", wifi)
                } else {
                    wifi.clone()
                }
            })
            .collect::<Vec<_>>()
            .join(" ");

        let eth_part = self
            .ethernet_interfaces
            .iter()
            .map(|eth| {
                if show_indicator && Some(eth.as_str()) == self.default_interface.as_deref() {
                    format!("{}*", eth)
                } else {
                    eth.clone()
                }
            })
            .collect::<Vec<_>>()
            .join(" ");

        match (wifi_part.is_empty(), eth_part.is_empty()) {
            (true, true) => offline_text.to_string(),
            (true, false) => eth_part,
            (false, true) => wifi_part,
            // Two spaces between the WiFi and Ethernet groups, one between names
            // of the same kind (the `join(" ")`s above).
            //
            // This is the boundary *between* connection kinds, and it should
            // read as such: at ~8px, two spaces land on one theme spacing step
            // (`space_xxs`, the same 8px the Row puts between the panel's
            // segments), so the kinds look grouped without looking like two
            // applets. A single space (~4px) read as crowded — visibly tighter
            // than the gap between the Public IP and Local IP segments — and
            // gave no signal that `Home*` and `Wired connection 1` were
            // different kinds of connection.
            //
            // This restores the width this join had before Phase 3.5, which
            // collapsed it to one space only to match the duplicate widget
            // copies that Phase 3.4 had already removed. The kinds are still
            // told apart by colour where the user sets an accent, so the
            // spacing is a hint, not the only cue.
            //
            // Plain spaces, not NBSPs: this is a *between-groups* boundary, so
            // a wrap here is the right place for one to fall (it keeps each
            // kind's name intact), unlike the value/unit pairs in the transfer
            // line, which must never break.
            (false, false) => format!("{wifi_part}  {eth_part}"),
        }
    }
}

/// Maximum characters of an IP address shown in the panel before it is
/// abbreviated. An IPv6 address can be 39 characters and visibly balloons the
/// panel item; 18 fits a typical IPv4 with room to spare and truncates IPv6.
const MAX_PANEL_IP_CHARS: usize = 18;

/// Abbreviate an IP address for display in the narrow panel (Phase 3.1).
///
/// IPv4 is returned untouched — it is at most 15 characters and always fits, and
/// mangling it would be worse than useless. Longer addresses (in practice IPv6)
/// are middle-truncated so both the network prefix and the host part stay
/// visible, e.g. `2001:0db8:85a3:0000:0000:8a2e:0370:7334` becomes
/// `2001:0db8:85…7334`.
///
/// The drag-handle glyph for a draggable item row, compiled in.
const GRIP_ICON: &[u8] = include_bytes!("../data/icons/grip-lines-symbolic.svg");

/// A hairline outline for a draggable item row (Phase 3.4).
///
/// Follows libcosmic's own convention (see `spin_button::container_style`):
/// the border uses the theme's component border colour, and is thickened only
/// under high contrast. That keeps the row visible in every theme without
/// drawing a heavy box.
fn item_outline(theme: &cosmic::Theme) -> cosmic::iced::widget::container::Style {
    let cosmic_theme = theme.cosmic();
    let current = theme.current_container();

    let width = if theme.theme_type.is_high_contrast() {
        2.0
    } else {
        1.0
    };

    cosmic::iced::widget::container::Style {
        text_color: Some(current.on.into()),
        icon_color: Some(current.on.into()),
        background: None,
        border: cosmic::iced::Border {
            radius: cosmic_theme.corner_radii.radius_s.into(),
            width,
            color: current.component.border.into(),
        },
        ..Default::default()
    }
}

/// Text shown when an IP could not be determined.
const IP_UNAVAILABLE_TEXT: &str = "—";

/// Where an IP address display stands. Replaces the old scheme of storing the
/// placeholder *as the value* (`"Loading..."`, `"Offline"`, `"No Network"`), which
/// had two problems: code had to compare against magic strings to tell a real
/// address from a placeholder, and the placeholders were wrong. A public-IP fetch
/// fails with a perfectly working network (broken DNS, split tunnel, rate limit),
/// so "Offline" told the user something false.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IpState {
    /// No result yet.
    Loading,
    Ready(String),
    /// The lookup failed. Deliberately says nothing about *why*: the Network
    /// segment is what reports whether there is a connection.
    Unavailable,
}

impl IpState {
    fn from_fetch(result: Option<String>) -> Self {
        result.map_or(IpState::Unavailable, IpState::Ready)
    }

    /// The text to show, for the panel and the popup.
    fn display(&self) -> &str {
        match self {
            IpState::Loading => "Loading...",
            IpState::Ready(ip) => ip,
            IpState::Unavailable => IP_UNAVAILABLE_TEXT,
        }
    }
}

/// Whether a change of local address means the public address may have changed.
/// Regaining an address after having none counts, as does losing it. The first
/// result after startup does not: `Loading` is not an address that went away.
fn local_ip_change_needs_refresh(old: &IpState, new: &IpState) -> bool {
    old != new && *old != IpState::Loading
}

/// The full address remains available in the popup's "Current" section, which is why this
/// is applied at render time rather than to the stored value.
fn abbreviate_ip(ip: &str) -> String {
    // Anything that parses as IPv4 is short enough to show whole. Non-IP
    // placeholder text ("Loading...", "—") is also returned as-is unless over
    // the limit.
    if ip.parse::<std::net::Ipv4Addr>().is_ok() {
        return ip.to_string();
    }
    if ip.chars().count() <= MAX_PANEL_IP_CHARS {
        return ip.to_string();
    }

    // Keep a prefix and a suffix, joined by a single ellipsis character.
    let chars: Vec<char> = ip.chars().collect();
    let keep = MAX_PANEL_IP_CHARS - 1; // one char for '…'
    let head = keep / 2;
    let tail = keep - head;
    let prefix: String = chars[..head].iter().collect();
    let suffix: String = chars[chars.len() - tail..].iter().collect();
    format!("{prefix}…{suffix}")
}

pub struct Window {
    core: Core,
    popup: Option<Id>,
    config: NetMonitorConfig,
    network_info: NetworkInfo,
    last_network_refresh: Instant,
    public_display: IpState,
    local_display: IpState,
    last_ip_refresh: Instant,
    /// When the in-flight public-IP fetch started, or `None` if none is running.
    /// Replaces a bare `refresh_in_progress` bool that could wedge permanently if
    /// the task was dropped before `UpdatePublicIp` arrived (0.5). The timestamp
    /// lets `ip_fetch_in_flight` time the fetch out instead of trusting it forever.
    ip_fetch_started: Option<Instant>,
    /// Stable autosize cache key. `widget::Id::unique()` mints a *new* id every
    /// call, so calling it inside `view()` gave the autosize cache a fresh key
    /// each frame — the cache never hit and entries accumulated (0.3). Created
    /// once in `init` and reused.
    autosize_id: widget::Id,
}

#[derive(Debug, Clone)]
pub enum Message {
    TogglePopup,
    PopupClosed(Id),
    /// Enable/disable one segment (Phase 3.4).
    ToggleSegment(Segment),
    /// Accent-colour one segment.
    ToggleSegmentAccent(Segment),
    /// A drag-reorder finished; carries the new segment order (Phase 3.4).
    ReorderSegments(Vec<Segment>),
    UpdateConfig(NetMonitorConfig),
    RefreshNetwork,
    RefreshIp,
    UpdateNetworkInfo(NetworkInfo),
    /// `None` means the lookup failed.
    UpdatePublicIp(Option<String>),
    UpdateLocalIp(Option<String>),
}

impl cosmic::Application for Window {
    type Executor = cosmic::executor::Default;
    type Flags = ();
    type Message = Message;

    const APP_ID: &'static str = APP_ID;

    fn core(&self) -> &Core {
        &self.core
    }

    fn core_mut(&mut self) -> &mut Core {
        &mut self.core
    }

    fn init(core: Core, _flags: ()) -> (Self, cosmic::Task<cosmic::Action<Message>>) {
        let mut config = cosmic_config::Config::new(Self::APP_ID, NetMonitorConfig::VERSION)
            .map(|context| match NetMonitorConfig::get_entry(&context) {
                Ok(config) => config,
                Err((errors, mut config)) => {
                    eprintln!(
                        "Config load errors (using defaults for invalid values): {:?}",
                        errors
                    );
                    config.validate(); // Sanitize what we can from the partial config
                    config
                }
            })
            .unwrap_or_default();

        // Always validate on load to handle edge cases (manual edits, all-false toggles, etc.)
        config.validate();

        // Snapshot visibility before `config` moves into the window, so the
        // initial fetches can be gated the same way the subscriptions are (0.6).
        let enabled = |seg: Segment| {
            config
                .segments
                .iter()
                .any(|s| s.segment == seg && s.enabled)
        };
        let want_public_ip = enabled(Segment::PublicIp);

        let window = Window {
            core,
            popup: None,
            config,
            network_info: NetworkInfo {
                wifi_networks: Vec::new(),
                ethernet_interfaces: Vec::new(),
                vpn_tunnels: Vec::new(),
                vpn_stats: Vec::new(),
                default_interface: None,
            },
            // `init` fetches network info itself, so mark it as just refreshed:
            // otherwise the refresh timer's immediate first tick fetches again a
            // few milliseconds later, which is redundant work and (before the
            // rate had a minimum interval) produced a bogus 0 B/s.
            last_network_refresh: Instant::now(),
            public_display: IpState::Loading,
            local_display: IpState::Loading,
            last_ip_refresh: Instant::now() - PUBLIC_IP_REFRESH_INTERVAL,
            ip_fetch_started: None,
            autosize_id: widget::Id::unique(),
        };

        // 0.6: only fetch what is actually displayed. Previously all four ran
        // unconditionally regardless of the `show_*` flags.
        //
        // The exception is network info: the popup's "Current" section reads it (connection names,
        // default route, VPN tunnels and their transfer) whichever panel segments
        // are enabled, so it is always fetched. Gating it on the Network segment
        // left that section permanently empty in the default config.
        let mut initial_tasks = vec![cosmic::Task::perform(fetch_network_info(), |info| {
            cosmic::Action::App(Message::UpdateNetworkInfo(info))
        })];
        if want_public_ip {
            initial_tasks.push(cosmic::Task::perform(fetch_public_ip(), |ip| {
                cosmic::Action::App(Message::UpdatePublicIp(ip))
            }));
        }
        // The local IP is also always fetched: the popup's "Current" section shows
        // it whichever segments are on, and a change of local address is what
        // triggers a public-IP refetch. It is one getifaddrs call, with no
        // external traffic.
        initial_tasks.push(cosmic::Task::perform(fetch_local_ip(), |ip| {
            cosmic::Action::App(Message::UpdateLocalIp(ip))
        }));

        (window, cosmic::Task::batch(initial_tasks))
    }

    fn on_close_requested(&self, id: Id) -> Option<Message> {
        Some(Message::PopupClosed(id))
    }

    fn view(&self) -> Element<'_, Message> {
        // Build one element per enabled segment, in configured order. The order
        // of `config.segments` *is* the panel order (Phase 3.4).
        let mut elements: Vec<Element<'_, Message>> = Vec::new();
        for seg in self.config.enabled_segments() {
            if let Some(el) = self.build_segment(seg) {
                elements.push(el);
            }
        }

        let content: Element<'_, Message> = if elements.is_empty() {
            // Nothing enabled. Previously this was a bare "⋯", which was too
            // small to reliably click — disabling every item left the applet
            // unconfigurable, with no way back through the UI.
            //
            // Show the applet's own icon at the panel's normal applet size
            // instead: it is the icon the panel picker shows, so it is
            // recognisable, and at this size it is comfortably clickable.
            let (w, h) = self.core.applet.suggested_size(true);
            widget::icon::from_name(Self::APP_ID)
                .size(w.max(16))
                .icon()
                .width(Length::Fixed(f32::from(w.max(16))))
                .height(Length::Fixed(f32::from(h.max(16))))
                .into()
        } else if elements.len() == 1 {
            elements.remove(0)
        } else {
            // Space the items apart with the Row's own spacing.
            //
            // `space_xxs` (8px on Standard density), not `space_xs` (12px).
            // v0.1.0's internal gap was the two literal spaces in
            // `text("  ")` — about 8px — and 12px read as though each item
            // were its own applet. For reference, the panel puts *separate*
            // applets 0px apart (`panel_config.rs` spacing default is 0), so a
            // gap wider than that made the items look further apart than
            // genuinely distinct applets are. The token still tracks the
            // user's density setting rather than being a fixed pixel value.
            //
            // There is deliberately no separator between items: the accent
            // colours already tell them apart, and items can be freely ordered,
            // so no pairing can be assumed.
            let mut row = widget::Row::new().spacing(cosmic::theme::spacing().space_xxs);
            for el in elements {
                row = row.push(el);
            }
            row.into()
        };

        // The applet sizes to its own content, exactly as v0.1.0 did. It does
        // not cap itself to the width the panel has allocated, and its items do
        // not ellipsize.
        //
        // Phase 3.3 added a `max_width` cap (fed by `on_window_resize`) plus a
        // per-item `ellipsize`, so that long content would fold into a trailing
        // "…" inside Network Info's own slot. That was the wrong fix: the
        // applet's desktop entry carries only `X-OverflowPriority`, which puts
        // it in the panel's MOVABLE list, so the panel relocates *other*
        // applets into its overflow popup when space runs short — it never
        // shrinks Network Info in place. Capping our width therefore only made
        // Network Info truncate its own text while the panel was perfectly
        // willing to give it the room. Content-sized is both simpler and what
        // the panel expects from an applet with this overflow priority.
        //
        // Do not re-add a width cap without also re-adding `X-OverflowMinSize`
        // and re-testing under a real panel (see the desktop entry's comment).
        let autosize = widget::autosize::autosize(
            widget::mouse_area(content).on_press(Message::TogglePopup),
            self.autosize_id.clone(),
        );

        // No hover tooltip. The full detail (every connection, full IPs, VPN
        // transfer) lives in the click popup's "Current" section instead. A
        // libcosmic tooltip is a snapshot: its text is captured when the hover
        // surface is created and never re-rendered while it is open, so a
        // cumulative total and a rate sat frozen and read as a dead tunnel. The
        // popup is an ordinary window and re-renders on every refresh.
        autosize.into()
    }
    fn view_window(&self, _id: Id) -> Element<'_, Message> {
        let spacing = cosmic::theme::spacing();

        // Phase 3.4: one draggable row per segment, in display order. Each row
        // is outlined, carries a drag handle, an "Accent" checkbox, and a
        // visibility toggle.
        //
        // The outline matters: without it the four rows read as one
        // undifferentiated field, and nothing signals that they are separate
        // items that can be dragged.
        //
        // The accent control is a *labelled checkbox*, not a colour swatch.
        // The previous swatch was confusing because the visibility toggler's
        // "on" state is itself the theme accent colour (see the Toggler style
        // in libcosmic), so two controls showed the same colour for different
        // reasons. A checkbox with a word next to it cannot be misread.
        //
        // Each row is `Length::Fill` on purpose: `ReorderableFlexRow` wraps when
        // `x + width > wrap_width`, so a full-width child wraps onto its own
        // line every time. That is what turns the widget's wrapping row into a
        // single vertical column.
        let mut rows = widget::reorderable_flex_row::reorderable_flex_row(Message::ReorderSegments)
            .spacing(spacing.space_xxs);

        for seg in &self.config.segments {
            let segment = seg.segment;

            let row = widget::Row::new()
                .push(
                    // Bundled grip glyph. No installed theme has one that both
                    // Adwaita and COSMIC provide, so relying on a named icon
                    // would risk a missing-icon box. `include_bytes!` compiles
                    // it in, so nothing needs shipping at runtime.
                    //
                    // `symbolic` is set on the Handle directly: at this libcosmic
                    // rev there is no `.symbolic()` builder (minimon has one,
                    // being on a newer rev).
                    {
                        let mut handle = widget::icon::from_svg_bytes(GRIP_ICON);
                        handle.symbolic = true;
                        handle.icon().size(16)
                    },
                )
                .push(
                    widget::text(seg.segment.label().to_string())
                        .width(Length::Fill)
                        .ellipsize(Ellipsize::End(EllipsizeHeightLimit::Lines(1))),
                )
                .push(
                    widget::checkbox(seg.accent)
                        .label("Accent")
                        .on_toggle(move |_| Message::ToggleSegmentAccent(segment)),
                )
                .push(
                    widget::toggler(seg.enabled)
                        .on_toggle(move |_| Message::ToggleSegment(segment)),
                )
                .align_y(Alignment::Center)
                .spacing(spacing.space_xs)
                // Full width, so the widget wraps this row onto its own line.
                .width(Length::Fill);

            // Outline each row so the items are visibly distinct and obviously
            // draggable. Uses the theme's divider colour at hairline width, and
            // thickens it only under high contrast, so it stays subtle.
            let row = widget::container(row)
                .class(cosmic::theme::Container::custom(item_outline))
                .padding([spacing.space_xxs, spacing.space_xs])
                .width(Length::Fill);

            rows = rows.push(segment, row);
        }

        let segment_section = settings::section()
            .title("Network Info")
            .add(widget::text("Drag to reorder."))
            .add(rows);

        // "Current": live detail, re-rendered on every refresh because the popup
        // is an ordinary window. Each line of `format_current` is its own text
        // item so the divider can be a real rule rather than a row of `─`.
        let mut current = widget::Column::new().spacing(spacing.space_xxs);
        for line in self
            .network_info
            .format_current(
                self.segment_enabled(Segment::PublicIp)
                    .then(|| self.public_display.display()),
                self.local_display.display(),
            )
            .lines()
        {
            if line == CURRENT_DIVIDER {
                current = current.push(widget::divider::horizontal::default());
            } else {
                current = current.push(widget::text(line.to_string()));
            }
        }
        let current_section = settings::section().title("Current").add(current);

        let content = widget::Column::new()
            .push(segment_section)
            .push(current_section)
            .spacing(spacing.space_m)
            .padding(spacing.space_m);

        self.core.applet.popup_container(content).into()
    }

    fn subscription(&self) -> Subscription<Message> {
        // 0.6: gate each poll on the field it feeds. Previously all three ran
        // unconditionally — with the stock defaults (public IP only) that was
        // ~8 `ip`/`nmcli` subprocesses every 5s computing strings nobody showed.
        let mut subscriptions = Vec::new();

        let enabled = |seg: Segment| {
            self.config
                .segments
                .iter()
                .any(|s| s.segment == seg && s.enabled)
        };

        // The network refresh is unconditional. The "Current" section renders connection
        // names, the default route and the VPN section (tunnels, transfer, rate)
        // from it whichever panel segments are enabled, and the rate needs
        // periodic samples. Gating it on the Network segment would leave the
        // section stale or empty in the default config (public IP only).
        subscriptions.push(Subscription::run(|| {
            cosmic::iced::stream::channel(4, move |mut channel: cosmic::iced::futures::channel::mpsc::Sender<Message>| async move {
                let mut interval = time::interval(NETWORK_REFRESH_INTERVAL);
                loop {
                    interval.tick().await;
                    let _ = channel.send(Message::RefreshNetwork).await;
                }
            })
        }));

        if enabled(Segment::PublicIp) {
            subscriptions.push(Subscription::run(|| {
                cosmic::iced::stream::channel(4, move |mut channel: cosmic::iced::futures::channel::mpsc::Sender<Message>| async move {
                    let mut interval = time::interval(PUBLIC_IP_REFRESH_INTERVAL);
                    loop {
                        interval.tick().await;
                        let _ = channel.send(Message::RefreshIp).await;
                    }
                })
            }));
        }

        // Config watching is always on — it is how the gates above change.
        subscriptions.push(
            self.core()
                .watch_config::<NetMonitorConfig>(Self::APP_ID)
                .map(|update| Message::UpdateConfig(update.config)),
        );

        Subscription::batch(subscriptions)
    }

    fn update(&mut self, message: Message) -> cosmic::Task<cosmic::Action<Message>> {
        match message {
            Message::TogglePopup => {
                return if let Some(p) = self.popup.take() {
                    destroy_popup(p)
                } else {
                    let new_id = Id::unique();
                    self.popup.replace(new_id);
                    let mut popup_settings = self.core.applet.get_popup_settings(
                        self.core.main_window_id().unwrap(),
                        new_id,
                        None,
                        None,
                        None,
                    );
                    popup_settings.positioner.size_limits = Limits::NONE
                        .max_width(400.0)
                        .min_width(360.0)
                        .min_height(200.0)
                        .max_height(600.0);
                    get_popup(popup_settings)
                };
            }
            Message::PopupClosed(id) => {
                if self.popup.as_ref() == Some(&id) {
                    self.popup = None;
                }
            }
            Message::ToggleSegment(segment) => {
                if let Some(seg) = self
                    .config
                    .segments
                    .iter_mut()
                    .find(|s| s.segment == segment)
                {
                    seg.enabled = !seg.enabled;
                }
                self.save_config();
            }
            Message::ToggleSegmentAccent(segment) => {
                if let Some(seg) = self
                    .config
                    .segments
                    .iter_mut()
                    .find(|s| s.segment == segment)
                {
                    seg.accent = !seg.accent;
                }
                self.save_config();
            }
            Message::ReorderSegments(order) => {
                self.config.reorder_segments(&order);
                self.save_config();
            }
            Message::RefreshNetwork => {
                if self.last_network_refresh.elapsed() >= NETWORK_REFRESH_INTERVAL {
                    self.last_network_refresh = Instant::now();
                    // The local address rides on the same cycle as the network
                    // info, replacing its own timer.
                    return cosmic::Task::batch([
                        cosmic::Task::perform(fetch_network_info(), |info| {
                            cosmic::Action::App(Message::UpdateNetworkInfo(info))
                        }),
                        cosmic::Task::perform(fetch_local_ip(), |ip| {
                            cosmic::Action::App(Message::UpdateLocalIp(ip))
                        }),
                    ]);
                }
            }
            Message::RefreshIp => {
                if self.last_ip_refresh.elapsed() >= PUBLIC_IP_REFRESH_INTERVAL
                    && !self.ip_fetch_in_flight()
                {
                    self.last_ip_refresh = Instant::now();
                    self.begin_ip_fetch();
                    return cosmic::Task::perform(fetch_public_ip(), |ip| {
                        cosmic::Action::App(Message::UpdatePublicIp(ip))
                    });
                }
            }
            Message::UpdateNetworkInfo(mut info) => {
                let had_vpn = !self.network_info.vpn_tunnels.is_empty();
                // The fetch is stateless, so the rate is derived here, where the
                // previous sample is still available.
                apply_rates(&self.network_info.vpn_stats, &mut info.vpn_stats);
                self.network_info = info;
                let has_vpn_now = !self.network_info.vpn_tunnels.is_empty();

                // A tunnel coming or going changes the public address.
                if had_vpn != has_vpn_now {
                    return self.refetch_public_ip();
                }
            }
            Message::UpdatePublicIp(result) => {
                self.public_display = IpState::from_fetch(result);
                self.end_ip_fetch();
            }
            Message::UpdateLocalIp(result) => {
                let old_ip = self.local_display.clone();
                self.local_display = IpState::from_fetch(result);

                // A change of local address (including regaining one after having
                // none) means the public address may have changed too.
                if local_ip_change_needs_refresh(&old_ip, &self.local_display) {
                    return self.refetch_public_ip();
                }
            }
            Message::UpdateConfig(mut config) => {
                // Validate here too, not just in `init`. `watch_config` emits
                // immediately on subscribe, so a config loaded and validated at
                // startup was being replaced a moment later by the raw on-disk
                // value — silently undoing every repair `validate` makes
                // (duplicate/missing segment repair). Validating on every update
                // is what makes those repairs actually stick.
                config.validate();
                self.config = config;
            }
        }
        cosmic::Task::none()
    }

    fn style(&self) -> Option<cosmic::iced::theme::Style> {
        Some(cosmic::applet::style())
    }
}

impl Window {
    fn save_config(&self) {
        if let Ok(context) = cosmic_config::Config::new(APP_ID, NetMonitorConfig::VERSION) {
            let _ = self.config.write_entry(&context);
        }
    }

    /// Whether a segment is switched on in the config.
    fn segment_enabled(&self, seg: Segment) -> bool {
        self.config
            .segments
            .iter()
            .any(|s| s.segment == seg && s.enabled)
    }

    /// Refetch the public IP now, if it is wanted and no fetch is in flight.
    ///
    /// "Wanted" means the Public IP segment is on. With it off the applet makes no
    /// external requests at all, so a tunnel or address change does not trigger
    /// one either.
    fn refetch_public_ip(&mut self) -> cosmic::Task<cosmic::Action<Message>> {
        if !self.segment_enabled(Segment::PublicIp) || self.ip_fetch_in_flight() {
            return cosmic::Task::none();
        }
        self.begin_ip_fetch();
        self.last_ip_refresh = Instant::now();
        cosmic::Task::perform(fetch_public_ip(), |ip| {
            cosmic::Action::App(Message::UpdatePublicIp(ip))
        })
    }

    /// Whether a public-IP fetch is currently in flight. A fetch is considered
    /// in flight only until `PUBLIC_IP_FETCH_TIMEOUT` has elapsed since it
    /// started; after that it is presumed lost (task dropped, runtime issue) and
    /// a new fetch is allowed. This is the 0.5 fix: the old bare bool was cleared
    /// only by `UpdatePublicIp`, so a fetch whose result never arrived wedged
    /// public-IP refresh forever with no recovery path.
    fn ip_fetch_in_flight(&self) -> bool {
        self.ip_fetch_started
            .is_some_and(|started| started.elapsed() < PUBLIC_IP_FETCH_TIMEOUT)
    }

    /// Mark a public-IP fetch as started.
    fn begin_ip_fetch(&mut self) {
        self.ip_fetch_started = Some(Instant::now());
    }

    /// Mark the in-flight public-IP fetch as settled (success or error).
    fn end_ip_fetch(&mut self) {
        self.ip_fetch_started = None;
    }

    /// Build the panel element for one segment.
    ///
    /// Returns `None` only if the segment has nothing to show, so a segment can
    /// be enabled yet render nothing (e.g. VPN with no tunnel would still show
    /// its placeholder, so in practice this is unreachable today — but the
    /// signature keeps that possibility open rather than panicking).
    fn build_segment(&self, seg: &SegmentConfig) -> Option<Element<'_, Message>> {
        let class = if seg.accent {
            cosmic::theme::Text::Accent
        } else {
            cosmic::theme::Text::Default
        };

        // IP segments are abbreviated for the panel; the popup shows the full
        // values (3.1 + 3.2).
        let text = match seg.segment {
            Segment::Network => self.network_info.format_networks(&self.config.offline_text),
            Segment::PublicIp => abbreviate_ip(self.public_display.display()),
            Segment::LocalIp => abbreviate_ip(self.local_display.display()),
        };

        Some(widget::text(text).class(class).into())
    }
}

/// Gather everything the panel shows about the local network.
///
/// Sandbox-native (Phase 2.4): no subprocesses. Interface state comes from sysfs,
/// the default route from /proc/net/route, addresses from getifaddrs(3), and
/// connection names/types from NetworkManager over D-Bus. Each source degrades
/// independently — a missing NetworkManager yields no names rather than an error.
async fn fetch_network_info() -> NetworkInfo {
    let mut info = NetworkInfo {
        wifi_networks: Vec::new(),
        ethernet_interfaces: Vec::new(),
        vpn_tunnels: Vec::new(),
        vpn_stats: Vec::new(),
        default_interface: None,
    };

    // The sysfs half: tunnels, their counters and addresses. Kept apart from the
    // NetworkManager half below because Phase 5.1 will move NM to D-Bus signals,
    // but byte counters have no signal and wg-quick tunnels are invisible to NM,
    // so this half stays on a timer regardless.
    info.vpn_stats = fetch_vpn_stats();
    info.vpn_tunnels = info.vpn_stats.iter().map(|s| s.name.clone()).collect();

    // Connection names and types need NetworkManager. `default_interface` is the
    // *connection* name when known (e.g. `Wired connection 1`), else the device.
    let default_dev = net::default_interface();
    let bus = net::system_bus().await;
    let connections = match &bus {
        Some(bus) => net::active_connections(bus).await,
        None => Vec::new(),
    };

    // Resolve the default route's connection name.
    if let Some(dev) = &default_dev {
        let name = connections
            .iter()
            .find(|c| c.device.as_deref() == Some(dev.as_str()))
            .map(|c| c.name.clone())
            .unwrap_or_else(|| dev.clone());
        info.default_interface = Some(name);
    }

    // WiFi: prefer the live SSID, fall back to the connection name. SSIDs are
    // display-only and may contain any characters.
    for conn in connections.iter().filter(|c| c.is_wifi()) {
        let ssid = match (&bus, conn.device.as_deref()) {
            (Some(bus), Some(dev)) => net::wifi_ssid(bus, dev).await,
            _ => None,
        };
        info.wifi_networks
            .push(ssid.unwrap_or_else(|| conn.name.clone()));
    }

    // Ethernet: connection names, display-only, so no validation (Phase 0.2).
    info.ethernet_interfaces = connections
        .iter()
        .filter(|c| c.is_ethernet())
        .map(|c| c.name.clone())
        .collect();

    info
}

/// Live VPN tunnels with their counters and addresses (sysfs + getifaddrs, no
/// subprocess, no privileges). `rate` is left empty: it needs two samples, so it
/// is filled in by `UpdateNetworkInfo`, which holds the previous one.
fn fetch_vpn_stats() -> Vec<TunnelStats> {
    let sampled_at = Instant::now();
    net::vpn_tunnels()
        .into_iter()
        .map(|name| TunnelStats {
            counters: net::read_interface_counters(&name),
            sampled_at,
            rate: None,
            ip: net::interface_ip(&name),
            name,
        })
        .collect()
}

/// The local IP of the default-route interface, from getifaddrs(3).
fn get_default_interface_ip() -> Result<String, Error> {
    let iface = net::default_interface().ok_or("No default interface found")?;
    let ip = net::interface_ip(&iface).ok_or("No address for default interface")?;
    Ok(ip.to_string())
}

/// Endpoints that return the caller's public IP as plain text, tried in order.
const PUBLIC_IP_ENDPOINTS: [&str; 2] = ["https://checkip.dedyn.io/", "https://am.i.mullvad.net/ip"];

/// Per-request timeout for a public-IP lookup.
const PUBLIC_IP_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// The public IP, trying each endpoint in order. `None` if all fail.
async fn fetch_public_ip() -> Option<String> {
    for url in PUBLIC_IP_ENDPOINTS {
        if let Ok(ip) = fetch_ip_from(url).await {
            return Some(ip);
        }
    }
    None
}

/// The local IP of the default-route interface. `None` if there is none.
async fn fetch_local_ip() -> Option<String> {
    get_default_interface_ip().ok()
}

/// The configuration of the shared HTTP client, separate from `http_client` so a
/// test can build exactly this client (plus `no_proxy`) against a local server.
///
/// `pool_max_idle_per_host(0)` turns connection reuse off, deliberately. Both
/// lookup endpoints speak HTTP/2, and a timed-out HTTP/2 request resets its
/// stream but leaves the *connection* pooled. After a network switch (say one
/// WiFi network to another) the pooled connection is bound to an address that
/// no longer exists. It never errors; every later lookup is queued onto it and
/// times out, and with both endpoints pooled the fallback has nowhere to go, so
/// the Public IP segment sat on `—` until the kernel gave up on the socket, about
/// 15 minutes later. Nothing in the applet's own timeouts or refetch triggers can
/// help, because a refetch reuses the same dead connection.
///
/// A fresh connection per lookup binds to whatever address is current. At one
/// lookup per 30 s the lost reuse costs one TLS handshake, which is what
/// v0.1.0 paid on every lookup. The client itself is still shared, so the TLS
/// configuration and resolver state are still built once.
fn client_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .timeout(PUBLIC_IP_REQUEST_TIMEOUT)
        .pool_max_idle_per_host(0)
}

/// The shared HTTP client. Building one per lookup discarded the TLS
/// configuration and the resolver state every 30 s; reusing one builds them once.
/// Connections are *not* reused; see `client_builder`.
///
/// Built lazily, and a failed build is *not* cached: it is retried on the next
/// lookup, so a transient failure cannot disable public-IP lookups for the life
/// of the process.
fn http_client() -> Option<&'static reqwest::Client> {
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    if let Some(client) = CLIENT.get() {
        return Some(client);
    }
    let client = client_builder().build().ok()?;
    Some(CLIENT.get_or_init(|| client))
}

/// Accept an endpoint's response body only if it is exactly an IP address.
/// Anything else (an HTML error page, a captive portal, an empty body) is
/// rejected so it can never be displayed as though it were the address.
fn parse_ip_response(body: &str) -> Option<String> {
    let ip = body.trim();
    ip.parse::<IpAddr>().ok().map(|_| ip.to_string())
}

async fn fetch_ip_from(url: &str) -> Result<String, &'static str> {
    let client = http_client().ok_or("Client build failed")?;

    let response = client.get(url).send().await.map_err(|_| "Request failed")?;

    if response.status() == 429 {
        return Err("Rate limited");
    }

    if !response.status().is_success() {
        return Err("HTTP error");
    }

    let text = response.text().await.map_err(|_| "Read failed")?;
    parse_ip_response(&text).ok_or("Invalid IP")
}

fn main() -> cosmic::iced::Result {
    cosmic::applet::run::<Window>(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // Parser tests for the sandbox-native sources live in `src/net.rs`, next to
    // the code they cover. What remains here is the logic that stayed in main:
    // the device-name validator and the display formatting.

    // ---- validate_device_name ---------------------------------------------

    #[test]
    fn accepts_real_device_names() {
        for name in ["enp1s0", "wlan0", "wg0", "tun0", "eth0.100", "br-1a2b"] {
            assert!(validate_device_name(name), "{name} should be valid");
        }
    }

    #[test]
    fn rejects_connection_names_with_spaces() {
        // Phase 0.2: `Wired connection 1` is an nmcli *connection name* and must
        // NOT go through this validator — that is what dropped it from the panel.
        // Kept to document why the two purposes need two functions.
        assert!(!validate_device_name("Wired connection 1"));
    }

    #[test]
    fn rejects_empty_and_overlong() {
        assert!(!validate_device_name(""));
        assert!(!validate_device_name(&"a".repeat(64)));
    }

    #[test]
    fn rejects_path_traversal_and_shell_metacharacters() {
        for name in [
            "../etc/shadow",
            "a/b",
            "a\\b",
            "wg0;rm -rf ~",
            "wg0$(id)",
            "wg0`id`",
            "wg0|x",
        ] {
            assert!(!validate_device_name(name), "{name} must be rejected");
        }
    }

    #[test]
    fn rejects_dotdot_even_though_single_dots_are_allowed() {
        // `.` is admitted for VLAN names, but `..` must never pass.
        for name in ["..", "a..b", "wg0..", "..wg0", "..."] {
            assert!(!validate_device_name(name), "{name} must be rejected");
        }
        assert!(validate_device_name("eth0.100"));
    }

    #[test]
    fn rejects_non_ascii_alphanumerics() {
        // ROADMAP §3 rule 3: a boundary check must be ASCII-only.
        for name in ["café", "²", "wg٠", "ü0"] {
            assert!(!validate_device_name(name), "{name} must be rejected");
        }
    }

    // ---- NetworkInfo formatting -------------------------------------------

    #[test]
    fn formats_offline() {
        let info = NetworkInfo {
            wifi_networks: vec![],
            ethernet_interfaces: vec![],
            vpn_tunnels: vec![],
            vpn_stats: vec![],
            default_interface: None,
        };
        assert!(info.is_offline());
        assert_eq!(info.format_networks("Offline"), "Offline");
    }

    #[test]
    fn formats_connection_name_with_spaces() {
        // Regression for Phase 0.2: a stock wired connection must render.
        let info = NetworkInfo {
            wifi_networks: vec![],
            ethernet_interfaces: vec!["Wired connection 1".to_string()],
            vpn_tunnels: vec![],
            vpn_stats: vec![],
            default_interface: Some("Wired connection 1".to_string()),
        };
        assert!(!info.is_offline());
        assert_eq!(info.format_networks("Offline"), "Wired connection 1");
    }

    #[test]
    fn formats_multiple_connections_with_default_marker() {
        let info = NetworkInfo {
            wifi_networks: vec!["Home".to_string()],
            ethernet_interfaces: vec!["Wired connection 1".to_string()],
            vpn_tunnels: vec![],
            vpn_stats: vec![],
            default_interface: Some("Home".to_string()),
        };
        // Two connections -> the default one is marked with `*`, and the WiFi
        // and Ethernet groups are separated by two spaces (one kind boundary),
        // against a single space between names of the same kind.
        assert_eq!(info.format_networks("Offline"), "Home*  Wired connection 1");
    }

    #[test]
    fn network_join_widths_are_kind_aware() {
        // The kind boundary (WiFi | Ethernet) is two spaces; names of the same
        // kind are one space apart. This is the item-11 spacing fix: a single
        // space at the boundary read as crowded next to the 8px the Row puts
        // between the panel's segments. Pinned because the distinction is
        // invisible to any test that only checks the names are present.
        let info = NetworkInfo {
            wifi_networks: vec!["Home".to_string(), "Guest".to_string()],
            ethernet_interfaces: vec!["Wired connection 1".to_string()],
            vpn_tunnels: vec![],
            vpn_stats: vec![],
            default_interface: Some("Wired connection 1".to_string()),
        };
        let out = info.format_networks("Offline");
        // Same-kind names: single space, so `Guest` is *not* the default and is
        // unmarked; `Wired connection 1` is the default and takes the `*`.
        assert_eq!(out, "Home Guest  Wired connection 1*");
        assert!(
            out.contains("Home Guest "),
            "same-kind join must be one space"
        );
        assert!(
            out.contains("Guest  Wired"),
            "kind boundary must be two spaces"
        );
    }

    // ---- "Current" section (Phase 3.2, now in the popup) ----------------------------------------------

    #[test]
    fn current_lists_all_detail() {
        let info = NetworkInfo {
            wifi_networks: vec!["Home".to_string()],
            ethernet_interfaces: vec!["Wired connection 1".to_string()],
            vpn_tunnels: vec!["wg0".to_string()],
            vpn_stats: vec![],
            default_interface: Some("Wired connection 1".to_string()),
        };
        let tip = info.format_current(Some("203.0.113.5"), "192.168.1.20");
        assert!(tip.contains("WiFi: Home"), "{tip}");
        assert!(tip.contains("Ethernet: Wired connection 1"), "{tip}");
        assert!(tip.contains("Default route: Wired connection 1"), "{tip}");
        assert!(tip.contains("VPN: wg0"), "{tip}");
        assert!(tip.contains("Public IP: 203.0.113.5"), "{tip}");
        assert!(tip.contains("Local IP: 192.168.1.20"), "{tip}");
    }

    #[test]
    fn current_marks_absent_things_as_dashes() {
        // Offline with no VPN: every section still appears, so the section does
        // not change shape between states.
        let info = NetworkInfo {
            wifi_networks: vec![],
            ethernet_interfaces: vec![],
            vpn_tunnels: vec![],
            vpn_stats: vec![],
            default_interface: None,
        };
        let tip = info.format_current(Some(IP_UNAVAILABLE_TEXT), IP_UNAVAILABLE_TEXT);
        assert!(tip.contains("WiFi: —"), "{tip}");
        assert!(tip.contains("Ethernet: —"), "{tip}");
        assert!(tip.contains("Default route: —"), "{tip}");
        assert!(tip.contains("VPN: none"), "{tip}");
    }

    // ---- public IP response parsing (Phase 5.2) ---------------------------

    #[test]
    fn accepts_a_bare_ip_response() {
        assert_eq!(
            parse_ip_response("203.0.113.7"),
            Some("203.0.113.7".to_string())
        );
        assert_eq!(
            parse_ip_response("2001:db8::1"),
            Some("2001:db8::1".to_string())
        );
    }

    #[test]
    fn trims_the_trailing_newline_endpoints_send() {
        assert_eq!(
            parse_ip_response("203.0.113.7\n"),
            Some("203.0.113.7".to_string())
        );
        assert_eq!(
            parse_ip_response("  203.0.113.7 \r\n"),
            Some("203.0.113.7".to_string())
        );
    }

    #[test]
    fn rejects_anything_that_is_not_exactly_an_ip() {
        // A captive portal or error page must never be shown as the address.
        for body in [
            "",
            "   ",
            "<html>Sign in to continue</html>",
            "Too Many Requests",
            "203.0.113.7 and more",
            "203.0.113.7\n203.0.113.8",
            "999.1.1.1",
            "203.0.113.7:80",
        ] {
            assert_eq!(parse_ip_response(body), None, "{body:?}");
        }
    }

    #[test]
    fn the_fallback_order_is_desec_then_mullvad() {
        assert_eq!(PUBLIC_IP_ENDPOINTS.len(), 2);
        assert!(PUBLIC_IP_ENDPOINTS[0].contains("dedyn.io"));
        assert!(PUBLIC_IP_ENDPOINTS[1].contains("mullvad.net"));
        assert!(PUBLIC_IP_ENDPOINTS
            .iter()
            .all(|u| u.starts_with("https://")));
    }

    #[test]
    fn the_shared_client_is_built_once_and_reused() {
        let a = http_client().expect("client builds");
        let b = http_client().expect("client builds");
        assert!(
            std::ptr::eq(a, b),
            "second call must return the same client"
        );
    }

    #[test]
    fn the_client_opens_a_new_connection_for_every_lookup() {
        // Regression for the Public IP segment sticking on "—" after a network
        // switch: a pooled connection outlived the network it was made on and
        // swallowed every later lookup. A local keep-alive server counts the
        // connections it accepts; with pooling on, two sequential requests share
        // one, and with it off they take two. Uses the real `client_builder`,
        // with only `no_proxy` added so a proxy variable in the environment
        // cannot divert loopback traffic.
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let port = listener.local_addr().unwrap().port();
        let accepted = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&accepted);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { return };
                counter.fetch_add(1, Ordering::SeqCst);
                std::thread::spawn(move || {
                    // HTTP/1.1 keep-alive: answer each request on this connection
                    // until the client closes it.
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut stream = stream;
                    loop {
                        let mut line = String::new();
                        loop {
                            line.clear();
                            match reader.read_line(&mut line) {
                                Ok(0) | Err(_) => return,
                                Ok(_) if line == "\r\n" => break,
                                Ok(_) => {}
                            }
                        }
                        let reply = "HTTP/1.1 200 OK\r\nContent-Length: 12\r\n\r\n203.0.113.7\n";
                        if stream.write_all(reply.as_bytes()).is_err() {
                            return;
                        }
                    }
                });
            }
        });

        let client = client_builder().no_proxy().build().expect("client builds");
        let url = format!("http://127.0.0.1:{port}/");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            for _ in 0..2 {
                let body = client.get(&url).send().await.unwrap().text().await.unwrap();
                assert_eq!(parse_ip_response(&body), Some("203.0.113.7".to_string()));
            }
        });

        assert_eq!(
            accepted.load(Ordering::SeqCst),
            2,
            "each lookup must open its own connection"
        );
    }

    // ---- Current section follows the Public IP segment (Phase 5.3) ---------

    #[test]
    fn current_omits_public_ip_when_the_segment_is_off() {
        // With the segment off the applet makes no external request, so there is
        // no value; the line must be absent, not stuck on "Loading...".
        let tip = info_with(vec![]).format_current(None, "192.168.1.20");
        assert!(!tip.contains("Public IP"), "{tip}");
        assert!(tip.contains("Local IP: 192.168.1.20"), "{tip}");
    }

    #[test]
    fn current_shows_public_ip_when_the_segment_is_on() {
        let tip = info_with(vec![]).format_current(Some("203.0.113.5"), "192.168.1.20");
        assert!(tip.contains("Public IP: 203.0.113.5"), "{tip}");
    }

    #[test]
    fn current_keeps_the_public_ip_line_when_the_lookup_failed() {
        // Off is not the same as failed: a failed lookup shows the dash.
        let tip = info_with(vec![]).format_current(Some(IP_UNAVAILABLE_TEXT), "192.168.1.20");
        assert!(tip.contains("Public IP: —"), "{tip}");
    }

    #[test]
    fn current_still_orders_local_ip_before_the_vpn_section() {
        let mut s = stats("wg0", Some((1, 1)), Instant::now());
        s.ip = Some("10.0.0.2".parse().unwrap());
        let tip = info_with(vec![s]).format_current(None, "192.168.1.20");
        let lines: Vec<&str> = tip.lines().collect();
        let local = lines
            .iter()
            .position(|l| l.starts_with("Local IP"))
            .unwrap();
        assert_eq!(lines[local + 1], CURRENT_DIVIDER);
        assert_eq!(lines[local + 2], "VPN: wg0");
    }

    // ---- IP state (Phase 5.4) ---------------------------------------------

    #[test]
    fn ip_state_displays_each_case() {
        assert_eq!(IpState::Loading.display(), "Loading...");
        assert_eq!(
            IpState::Ready("203.0.113.7".into()).display(),
            "203.0.113.7"
        );
        assert_eq!(IpState::Unavailable.display(), "—");
    }

    #[test]
    fn a_failed_fetch_is_unavailable_not_offline() {
        // The public-IP lookup fails with a working network (broken DNS, split
        // tunnel, rate limit), so it must not claim the network is down.
        assert_eq!(IpState::from_fetch(None), IpState::Unavailable);
        for text in [IpState::Unavailable.display(), IpState::Loading.display()] {
            assert!(!text.contains("Offline"), "{text}");
            assert!(!text.contains("No Network"), "{text}");
        }
    }

    #[test]
    fn a_successful_fetch_is_ready() {
        assert_eq!(
            IpState::from_fetch(Some("10.0.0.2".into())),
            IpState::Ready("10.0.0.2".into())
        );
    }

    #[test]
    fn a_real_address_can_never_be_mistaken_for_a_placeholder() {
        // The old scheme compared against the string "Loading...", so a value
        // that happened to equal it was indistinguishable. A typed state cannot be.
        assert_ne!(IpState::Ready("Loading...".into()), IpState::Loading);
        assert_ne!(IpState::Ready("—".into()), IpState::Unavailable);
    }

    #[test]
    fn regaining_an_address_counts_as_a_change() {
        // The local-address handler refetches the public IP when the address changes,
        // except for the first result after startup. Coming back from "none" to a
        // real address is a genuine change and must trigger it.
        let refreshes = local_ip_change_needs_refresh;
        let none = IpState::Unavailable;
        let addr = IpState::Ready("192.168.1.5".into());
        assert!(refreshes(&none, &addr), "reconnecting");
        assert!(refreshes(&addr, &none), "losing the address");
        assert!(
            refreshes(&addr, &IpState::Ready("192.168.1.9".into())),
            "new address"
        );
        assert!(!refreshes(&addr, &addr), "unchanged");
        assert!(
            !refreshes(&IpState::Loading, &addr),
            "first result after startup"
        );
        assert!(
            !refreshes(&IpState::Loading, &none),
            "first result, no address"
        );
    }

    // ---- VPN transfer (Phase 4) -------------------------------------------

    fn stats(name: &str, counters: Option<(u64, u64)>, at: Instant) -> TunnelStats {
        TunnelStats {
            name: name.to_string(),
            counters,
            sampled_at: at,
            rate: None,
            ip: None,
        }
    }

    fn info_with(vpn_stats: Vec<TunnelStats>) -> NetworkInfo {
        NetworkInfo {
            wifi_networks: vec![],
            ethernet_interfaces: vec![],
            vpn_tunnels: vpn_stats.iter().map(|s| s.name.clone()).collect(),
            vpn_stats,
            default_interface: None,
        }
    }

    #[test]
    fn formats_bytes_at_unit_boundaries() {
        // NBSP between value and unit so wrapping can never split them.
        assert_eq!(format_bytes(0), "0\u{a0}B");
        assert_eq!(format_bytes(820), "820\u{a0}B");
        assert_eq!(format_bytes(1023), "1023\u{a0}B");
        assert_eq!(format_bytes(1024), "1.0\u{a0}KB");
        assert_eq!(format_bytes(1536), "1.5\u{a0}KB");
        assert_eq!(format_bytes(1024 * 1024), "1.0\u{a0}MB");
        assert_eq!(format_bytes(1024 * 1024 * 1024), "1.0\u{a0}GB");
        // Never runs off the end of the unit table.
        assert_eq!(format_bytes(u64::MAX), "16777216.0\u{a0}TB");
    }

    #[test]
    fn transfer_line_shows_totals_and_rate() {
        let mut s = stats("wg0", Some((340 * 1024 * 1024, 1288490189)), Instant::now());
        s.rate = Some(12 * 1024);
        assert_eq!(
            s.transfer_line().unwrap(),
            "↑1.2\u{a0}GB ↓340.0\u{a0}MB · 12.0\u{a0}KB/s"
        );
    }

    #[test]
    fn transfer_line_without_a_rate_omits_it() {
        // No second sample yet: show the totals, not a misleading "0 B/s".
        let s = stats("wg0", Some((2268, 2484)), Instant::now());
        assert_eq!(s.transfer_line().unwrap(), "↑2.4\u{a0}KB ↓2.2\u{a0}KB");
    }

    #[test]
    fn an_idle_tunnel_shows_zero_rather_than_hiding() {
        // A tunnel that is up but unused genuinely reads 0 (verified live).
        let mut s = stats("wg0", Some((0, 0)), Instant::now());
        s.rate = Some(0);
        assert_eq!(
            s.transfer_line().unwrap(),
            "↑0\u{a0}B ↓0\u{a0}B · 0\u{a0}B/s"
        );
    }

    #[test]
    fn unreadable_counters_omit_the_transfer_line() {
        // None is not an idle tunnel; showing zero would be a lie.
        let s = stats("wg0", None, Instant::now());
        assert_eq!(s.transfer_line(), None);
    }

    #[test]
    fn rate_is_the_combined_delta_over_elapsed_time() {
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_secs(2);
        let prev = vec![stats("wg0", Some((1000, 2000)), t0)];
        let mut new = vec![stats("wg0", Some((1256, 2256)), t1)];
        apply_rates(&prev, &mut new);
        // (256 + 256) bytes over 2 s.
        assert_eq!(new[0].rate, Some(256));
    }

    #[test]
    fn a_new_tunnel_has_no_rate() {
        let t0 = Instant::now();
        let prev = vec![stats("tun0", Some((1, 1)), t0)];
        let mut new = vec![stats("wg0", Some((500, 500)), t0 + Duration::from_secs(5))];
        apply_rates(&prev, &mut new);
        assert_eq!(new[0].rate, None);
    }

    #[test]
    fn first_sample_has_no_rate() {
        let mut new = vec![stats("wg0", Some((500, 500)), Instant::now())];
        apply_rates(&[], &mut new);
        assert_eq!(new[0].rate, None);
    }

    #[test]
    fn a_counter_reset_is_not_a_huge_rate() {
        // The interface bounced: counters restart near zero. Unsigned subtraction
        // would wrap into an enormous bogus rate; it must be None instead.
        let t0 = Instant::now();
        let prev = vec![stats("wg0", Some((9_000_000, 9_000_000)), t0)];
        let mut new = vec![stats("wg0", Some((100, 100)), t0 + Duration::from_secs(5))];
        apply_rates(&prev, &mut new);
        assert_eq!(new[0].rate, None);
    }

    #[test]
    fn samples_too_close_together_give_no_rate() {
        // The startup case: the initial fetch and the timer's first tick land
        // milliseconds apart with barely any traffic between them. That is not a
        // measurement, and reporting "0 B/s" would read as a dead tunnel.
        let t0 = Instant::now();
        let prev = vec![stats("wg0", Some((1000, 1000)), t0)];
        let mut new = vec![stats(
            "wg0",
            Some((1000, 1000)),
            t0 + MIN_RATE_INTERVAL - Duration::from_millis(1),
        )];
        apply_rates(&prev, &mut new);
        assert_eq!(new[0].rate, None);
    }

    #[test]
    fn samples_at_the_minimum_interval_give_a_rate() {
        let t0 = Instant::now();
        let prev = vec![stats("wg0", Some((0, 0)), t0)];
        let mut new = vec![stats("wg0", Some((1024, 1024)), t0 + MIN_RATE_INTERVAL)];
        apply_rates(&prev, &mut new);
        // 2048 bytes over 2 s.
        assert_eq!(new[0].rate, Some(1024));
    }

    #[test]
    fn byte_values_and_units_never_separate_when_wrapping() {
        // The popup wraps at spaces; a value split from its unit
        // (`· 12` / `KB/s`) reads as broken text.
        for s in [
            format_bytes(820),
            format_bytes(1024),
            format_bytes(1024 * 1024 * 1024),
            format_bytes(u64::MAX),
        ] {
            assert!(!s.contains(' '), "{s}");
            assert!(s.contains('\u{a0}'), "{s}");
        }
        // Space inside format_bytes' return exists only as NBSP, so a
        // transfer line's normal spaces are the only wrap points.
        let mut s = stats("wg0", Some((12288, 12288)), Instant::now());
        s.rate = Some(12288);
        let line = s.transfer_line().unwrap();
        let real: Vec<&str> = line.split(' ').collect();
        // ↑… ↓… · rate → four tokens, so wrapping only ever lands on boundaries
        assert_eq!(real.len(), 4, "{line}");
        for token in real {
            assert!(token.matches('\u{a0}').count() <= 2, "{token}");
        }
    }

    #[test]
    fn the_regular_refresh_interval_always_qualifies() {
        // The normal 5 s cadence must never be filtered out by the minimum.
        assert!(MIN_RATE_INTERVAL < NETWORK_REFRESH_INTERVAL);
    }

    #[test]
    fn no_elapsed_time_gives_no_rate() {
        // Guards the division by zero.
        let t0 = Instant::now();
        let prev = vec![stats("wg0", Some((0, 0)), t0)];
        let mut new = vec![stats("wg0", Some((10, 10)), t0)];
        apply_rates(&prev, &mut new);
        assert_eq!(new[0].rate, None);
    }

    #[test]
    fn unreadable_counters_on_either_side_give_no_rate() {
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_secs(5);
        let mut new = vec![stats("wg0", Some((10, 10)), t1)];
        apply_rates(&[stats("wg0", None, t0)], &mut new);
        assert_eq!(new[0].rate, None);
        let mut new = vec![stats("wg0", None, t1)];
        apply_rates(&[stats("wg0", Some((10, 10)), t0)], &mut new);
        assert_eq!(new[0].rate, None);
    }

    #[test]
    fn current_vpn_section_has_divider_transfer_and_ip() {
        let mut s = stats("wg0", Some((1000, 2000)), Instant::now());
        s.rate = Some(128);
        s.ip = Some("10.65.124.95".parse().unwrap());
        let tip = info_with(vec![s]).format_current(Some("203.0.113.5"), "192.168.1.20");
        let lines: Vec<&str> = tip.lines().collect();
        let local = lines
            .iter()
            .position(|l| l.starts_with("Local IP"))
            .unwrap();
        // Divider immediately after Local IP, then the VPN block in order.
        assert_eq!(lines[local + 1], CURRENT_DIVIDER);
        assert_eq!(lines[local + 2], "VPN: wg0");
        // 2000 B is 1.95 KB, which rounds to 2.0 at one decimal.
        assert_eq!(lines[local + 3], "↑2.0\u{a0}KB ↓1000\u{a0}B · 128\u{a0}B/s");
        assert_eq!(lines[local + 4], "IP: 10.65.124.95");
        assert_eq!(lines.len(), local + 5);
    }

    #[test]
    fn current_without_a_tunnel_has_no_divider() {
        let tip = info_with(vec![]).format_current(Some("203.0.113.5"), "192.168.1.20");
        assert!(!tip.contains(CURRENT_DIVIDER), "{tip}");
        assert!(tip.ends_with("VPN: none"), "{tip}");
    }

    #[test]
    fn current_lists_each_tunnel_separately_not_summed() {
        let a = stats("wg0", Some((1000, 1000)), Instant::now());
        let b = stats("tun0", Some((5000, 5000)), Instant::now());
        let tip = info_with(vec![a, b]).format_current(Some("x"), "y");
        assert!(tip.contains("VPN: wg0, tun0"), "{tip}");
        // Each block is labelled, and each carries its own totals.
        assert!(tip.contains("\nwg0\n↑1000\u{a0}B ↓1000\u{a0}B"), "{tip}");
        assert!(tip.contains("\ntun0\n↑4.9\u{a0}KB ↓4.9\u{a0}KB"), "{tip}");
        assert_eq!(tip.matches("↓").count(), 2); // one per tunnel
    }

    #[test]
    fn a_single_tunnel_is_not_labelled_redundantly() {
        let s = stats("wg0", Some((1, 1)), Instant::now());
        let tip = info_with(vec![s]).format_current(Some("x"), "y");
        // "VPN: wg0" already names it; no bare "wg0" line.
        assert!(!tip.lines().any(|l| l == "wg0"), "{tip}");
    }

    #[test]
    fn current_omits_ip_and_transfer_when_unavailable() {
        // Detected, but nothing readable: still listed, nothing invented.
        let s = stats("wg0", None, Instant::now());
        let tip = info_with(vec![s]).format_current(Some("x"), "y");
        assert!(tip.contains("VPN: wg0"), "{tip}");
        assert!(!tip.contains('↑'), "{tip}"); // no transfer line at all
        assert!(!tip.contains("IP: 1"), "{tip}");
    }

    #[test]
    fn current_shows_full_ipv6_unabbreviated() {
        // The "Current" section is the reveal surface for 3.1's abbreviation: the full
        // address must appear here even when the panel shows a shortened form.
        let info = NetworkInfo {
            wifi_networks: vec![],
            ethernet_interfaces: vec!["enp1s0".to_string()],
            vpn_tunnels: vec![],
            vpn_stats: vec![],
            default_interface: Some("enp1s0".to_string()),
        };
        let full = "2001:0db8:85a3:0000:0000:8a2e:0370:7334";
        let tip = info.format_current(Some(full), full);
        assert!(tip.contains(full), "{tip}");
    }

    // ---- IPv6 abbreviation (Phase 3.1) ------------------------------------

    #[test]
    fn abbreviates_long_ipv6() {
        let long = "2001:0db8:85a3:0000:0000:8a2e:0370:7334"; // 39 chars
        let short = abbreviate_ip(long);
        assert_eq!(short.chars().count(), MAX_PANEL_IP_CHARS, "{short}");
        assert_eq!(short, "2001:0db…0370:7334");
        // Both ends survive, so the network prefix and host part stay readable.
        assert!(short.starts_with("2001:0db"), "{short}");
        assert!(short.ends_with("7334"), "{short}");
    }

    #[test]
    fn leaves_ipv4_untouched() {
        // IPv4 is at most 15 chars; mangling it would be worse than useless.
        for ip in ["192.168.1.1", "10.0.0.1", "255.255.255.255"] {
            assert_eq!(abbreviate_ip(ip), ip);
        }
    }

    #[test]
    fn leaves_short_ipv6_untouched() {
        // A compressed IPv6 can be short enough to show whole.
        assert_eq!(abbreviate_ip("fe80::1"), "fe80::1");
        assert_eq!(abbreviate_ip("2001:db8::1"), "2001:db8::1");
    }

    #[test]
    fn leaves_placeholder_strings_untouched() {
        // "Loading..." and the unavailable dash are not IPs and are short.
        for s in ["Loading...", IP_UNAVAILABLE_TEXT] {
            assert_eq!(abbreviate_ip(s), s);
        }
    }

    #[test]
    fn abbreviation_is_multibyte_safe() {
        // Must not panic or split a char boundary; uses chars, not bytes.
        let s = abbreviate_ip("2001:0db8:85a3:0000:0000:8a2e:0370:7334");
        assert!(s.is_char_boundary(s.len()));
    }

    #[test]
    fn abbreviation_never_grows_the_string() {
        for ip in [
            "192.168.1.1",
            "fe80::1",
            "2001:0db8:85a3:0000:0000:8a2e:0370:7334",
            "::1",
        ] {
            let out = abbreviate_ip(ip);
            assert!(
                out.chars().count() <= ip.chars().count().max(MAX_PANEL_IP_CHARS),
                "{ip} -> {out}"
            );
        }
    }

    // ---- segment model (Phase 3.4) ----------------------------------------

    #[test]
    fn default_config_shows_only_public_ip() {
        let config = NetMonitorConfig::default();
        assert_eq!(config.segments.len(), 3);
        let enabled: Vec<Segment> = config.enabled_segments().map(|s| s.segment).collect();
        assert_eq!(enabled, vec![Segment::PublicIp]);
    }

    #[test]
    fn default_order_is_network_public_local() {
        let config = NetMonitorConfig::default();
        let order: Vec<Segment> = config.segments.iter().map(|s| s.segment).collect();
        assert_eq!(order, Segment::ALL.to_vec());
    }

    #[test]
    fn reorder_applies_a_dragged_order() {
        let mut config = NetMonitorConfig::default();
        // Drag Local IP to the front — the case the old two-group model could
        // not express, and now the only way ordering changes.
        config.reorder_segments(&[Segment::LocalIp, Segment::Network, Segment::PublicIp]);
        let order: Vec<Segment> = config.segments.iter().map(|s| s.segment).collect();
        assert_eq!(
            order,
            vec![Segment::LocalIp, Segment::Network, Segment::PublicIp]
        );
    }

    #[test]
    fn reorder_preserves_each_segments_settings() {
        let mut config = NetMonitorConfig::default();
        // Turn something on and accent it, then reorder.
        for s in config.segments.iter_mut() {
            if s.segment == Segment::LocalIp {
                s.enabled = true;
                s.accent = true;
            }
        }
        config.reorder_segments(&[Segment::LocalIp, Segment::Network, Segment::PublicIp]);
        let local = config
            .segments
            .iter()
            .find(|s| s.segment == Segment::LocalIp)
            .unwrap();
        assert!(
            local.enabled && local.accent,
            "settings must survive a move"
        );
        assert_eq!(config.segments[0].segment, Segment::LocalIp);
    }

    #[test]
    fn reorder_appends_anything_the_order_left_out() {
        // A partial order (e.g. a stale drag) must not drop segments.
        let mut config = NetMonitorConfig::default();
        config.reorder_segments(&[Segment::LocalIp]);
        let order: Vec<Segment> = config.segments.iter().map(|s| s.segment).collect();
        assert_eq!(order.len(), 3);
        assert_eq!(order[0], Segment::LocalIp);
        // The rest keep their previous relative order.
        assert_eq!(&order[1..], &[Segment::Network, Segment::PublicIp]);
    }

    #[test]
    fn reorder_ignores_duplicates_in_the_incoming_order() {
        let mut config = NetMonitorConfig::default();
        config.reorder_segments(&[Segment::LocalIp, Segment::LocalIp, Segment::Network]);
        let order: Vec<Segment> = config.segments.iter().map(|s| s.segment).collect();
        assert_eq!(order.len(), 3);
        assert_eq!(order[0], Segment::LocalIp);
        assert_eq!(order[1], Segment::Network);
    }

    #[test]
    fn reorder_ignores_unknown_segments() {
        let mut config = NetMonitorConfig::default();
        let before: Vec<Segment> = config.segments.iter().map(|s| s.segment).collect();
        // An order made entirely of segments we do not have leaves the list
        // intact (everything is appended in its previous order).
        config.reorder_segments(&[]);
        let after: Vec<Segment> = config.segments.iter().map(|s| s.segment).collect();
        assert_eq!(before, after);
    }

    #[test]
    fn validate_repairs_an_empty_list() {
        let mut config = NetMonitorConfig {
            segments: vec![],
            ..Default::default()
        };
        config.validate();
        let order: Vec<Segment> = config.segments.iter().map(|s| s.segment).collect();
        assert_eq!(order, Segment::ALL.to_vec());
    }

    #[test]
    fn validate_drops_duplicates_keeping_the_first() {
        let mut config = NetMonitorConfig {
            segments: vec![
                SegmentConfig {
                    segment: Segment::LocalIp,
                    enabled: true,
                    accent: true,
                },
                SegmentConfig {
                    segment: Segment::LocalIp,
                    enabled: false,
                    accent: false,
                },
            ],
            ..Default::default()
        };
        config.validate();
        let locals: Vec<&SegmentConfig> = config
            .segments
            .iter()
            .filter(|s| s.segment == Segment::LocalIp)
            .collect();
        assert_eq!(locals.len(), 1);
        // The first occurrence's settings survive.
        assert!(locals[0].enabled);
        assert!(locals[0].accent);
        // And the missing two were appended.
        assert_eq!(config.segments.len(), 3);
    }

    #[test]
    fn validate_preserves_custom_order_and_settings() {
        let mut config = NetMonitorConfig {
            segments: vec![
                SegmentConfig {
                    segment: Segment::LocalIp,
                    enabled: true,
                    accent: true,
                },
                SegmentConfig {
                    segment: Segment::Network,
                    enabled: true,
                    accent: false,
                },
            ],
            ..Default::default()
        };
        config.validate();
        // The two the user had keep their relative order and their settings.
        assert_eq!(config.segments[0].segment, Segment::LocalIp);
        assert!(config.segments[0].enabled && config.segments[0].accent);
        assert_eq!(config.segments[1].segment, Segment::Network);
        assert!(config.segments[1].enabled && !config.segments[1].accent);
        assert_eq!(config.segments.len(), 3);
    }

    #[test]
    fn enabled_segments_respects_order_and_flags() {
        let mut config = NetMonitorConfig::default();
        for s in config.segments.iter_mut() {
            s.enabled = true;
        }
        // Put LocalIp before PublicIp by reordering.
        config.reorder_segments(&[Segment::Network, Segment::LocalIp, Segment::PublicIp]);
        let enabled: Vec<Segment> = config.enabled_segments().map(|s| s.segment).collect();
        assert_eq!(
            enabled,
            vec![Segment::Network, Segment::LocalIp, Segment::PublicIp]
        );
    }

    // ---- configurable text (Phase 3.5) ------------------------------------

    #[test]
    fn default_text_values() {
        let config = NetMonitorConfig::default();
        assert_eq!(config.offline_text, "Offline");
    }

    #[test]
    fn offline_text_is_configurable() {
        let info = NetworkInfo {
            wifi_networks: vec![],
            ethernet_interfaces: vec![],
            vpn_tunnels: vec![],
            vpn_stats: vec![],
            default_interface: None,
        };
        assert_eq!(info.format_networks("Sin conexión"), "Sin conexión");
    }

    #[test]
    fn segments_use_their_built_in_labels() {
        assert_eq!(Segment::Network.label(), "Network");
        assert_eq!(Segment::PublicIp.label(), "Public IP");
        assert_eq!(Segment::LocalIp.label(), "Local IP");
    }
}
