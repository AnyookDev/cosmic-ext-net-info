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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Segment {
    Network,
    Vpn,
    PublicIp,
    LocalIp,
}

impl Segment {
    /// Every segment, in the default order.
    pub const ALL: [Segment; 4] = [
        Segment::Network,
        Segment::Vpn,
        Segment::PublicIp,
        Segment::LocalIp,
    ];

    /// Short human-readable name, for the settings UI.
    pub fn label(self) -> &'static str {
        match self {
            Segment::Network => "Network",
            Segment::Vpn => "VPN",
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
    /// Overrides `Segment::label()` when non-empty. Lets a user rename an
    /// element (e.g. show "Tunnel" instead of "VPN"). Empty means "use the
    /// default label", which keeps the common case zero-config.
    #[serde(default)]
    pub label: String,
}

impl SegmentConfig {
    /// Defaults for `segment`: only the public IP is shown, matching the
    /// applet's long-standing default.
    pub fn new(segment: Segment) -> Self {
        Self {
            segment,
            enabled: segment.default_enabled(),
            accent: segment.default_accent(),
            label: String::new(),
        }
    }

    /// The label to display for this segment, falling back to the built-in one.
    pub fn display_label(&self) -> &str {
        if self.label.is_empty() {
            self.segment.label()
        } else {
            &self.label
        }
    }
}

/// Panel configuration.
///
/// Version 3 replaced the flat set of `show_*`/`*_accent` booleans with an
/// ordered segment list. Existing v2 settings are **not** migrated: the fields
/// are entirely different, and the loader starts fresh at v3. Since the shipped
/// defaults were also the previous defaults, this only affects someone who had
/// customised, and they can re-apply their choices once.
#[derive(Debug, Clone, CosmicConfigEntry, PartialEq, Serialize, Deserialize)]
#[version = 3]
pub struct NetMonitorConfig {
    /// Segments in display order. `validate` guarantees this holds each of the
    /// four segments exactly once.
    pub segments: Vec<SegmentConfig>,

    /// Text placed between adjacent panel items (Phase 3.5).
    #[serde(default = "default_separator")]
    pub separator: String,

    /// Shown for the network element when there is no connection.
    #[serde(default = "default_offline_text")]
    pub offline_text: String,

    /// Shown for the VPN element when no tunnel is up.
    #[serde(default = "default_vpn_idle_text")]
    pub vpn_idle_text: String,
}

fn default_separator() -> String {
    " | ".to_string()
}

fn default_offline_text() -> String {
    "Offline".to_string()
}

fn default_vpn_idle_text() -> String {
    "•".to_string()
}

impl Default for NetMonitorConfig {
    fn default() -> Self {
        Self {
            segments: Segment::ALL
                .iter()
                .copied()
                .map(SegmentConfig::new)
                .collect(),
            separator: default_separator(),
            offline_text: default_offline_text(),
            vpn_idle_text: default_vpn_idle_text(),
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

        // Append anything missing, so the picker and panel always have all four.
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

    /// Move `segment` one position earlier (`delta < 0`) or later (`delta > 0`)
    /// in the display order. Out-of-range moves are no-ops.
    pub fn move_segment(&mut self, segment: Segment, delta: isize) {
        let Some(from) = self.segments.iter().position(|s| s.segment == segment) else {
            return;
        };
        let to = from as isize + delta;
        if to < 0 || to as usize >= self.segments.len() {
            return;
        }
        let to = to as usize;
        self.segments.swap(from, to);
    }

    /// Apply a named preset (Phase 3.7). Presets are the common configurations
    /// in one click; the per-segment controls remain for anything else.
    pub fn apply_preset(&mut self, preset: Preset) {
        for seg in self.segments.iter_mut() {
            match preset {
                Preset::PublicIpOnly => {
                    seg.enabled = seg.segment == Segment::PublicIp;
                }
                Preset::NetworkAndVpn => {
                    seg.enabled = matches!(seg.segment, Segment::Network | Segment::Vpn);
                }
                Preset::Everything => {
                    seg.enabled = true;
                }
            }
        }
    }
}

/// One-click configurations for the panel contents (Phase 3.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Preset {
    /// Just the public IP — the long-standing default.
    PublicIpOnly,
    /// Connection name and tunnel state, no addresses.
    NetworkAndVpn,
    /// All four elements.
    Everything,
}

impl Preset {
    pub const ALL: [Preset; 3] = [
        Preset::PublicIpOnly,
        Preset::NetworkAndVpn,
        Preset::Everything,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Preset::PublicIpOnly => "Public IP only",
            Preset::NetworkAndVpn => "Network + VPN",
            Preset::Everything => "Everything",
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

#[derive(Debug, Clone)]
pub struct NetworkInfo {
    pub wifi_networks: Vec<String>,
    pub ethernet_interfaces: Vec<String>,
    pub vpn_tunnels: Vec<String>,
    pub default_interface: Option<String>,
}

impl NetworkInfo {
    pub fn is_offline(&self) -> bool {
        self.wifi_networks.is_empty() && self.ethernet_interfaces.is_empty()
    }

    /// Full detail for the panel tooltip (Phase 3.2).
    ///
    /// The panel item must stay narrow, so it shows an abbreviated form; this is
    /// where the complete picture goes — every connection, both full IPs, and
    /// tunnel state. Pure, so it is unit-tested like the other formatters.
    pub fn format_tooltip(&self, public_ip: &str, local_ip: &str) -> String {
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

        if self.vpn_tunnels.is_empty() {
            lines.push("VPN: none".to_string());
        } else {
            lines.push(format!("VPN: {}", self.vpn_tunnels.join(", ")));
        }

        lines.push(format!("Public IP: {public_ip}"));
        lines.push(format!("Local IP: {local_ip}"));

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
            // Single space between WiFi and Ethernet within the network element.
            // (The ROADMAP noted this used to be two spaces here and three in
            // the widgets; 3.4 collapsed the widget copies, so this is now the
            // only inner separator.)
            (false, false) => format!("{wifi_part} {eth_part}"),
        }
    }

    pub fn format_vpn(&self, idle_text: &str) -> String {
        if self.vpn_tunnels.is_empty() {
            idle_text.to_string()
        } else {
            self.vpn_tunnels.join(" ")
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
/// The full address remains available in the tooltip (3.2), which is why this
/// is applied at render time rather than to the stored value.
fn abbreviate_ip(ip: &str) -> String {
    // Anything that parses as IPv4 is short enough to show whole. Non-IP
    // placeholder strings ("Loading...", "Offline", "No Network") are also
    // returned as-is unless over the limit.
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
    public_display: String,
    local_display: String,
    last_ip_refresh: Instant,
    /// When the in-flight public-IP fetch started, or `None` if none is running.
    /// Replaces a bare `refresh_in_progress` bool that could wedge permanently if
    /// the task was dropped before `UpdatePublicIp` arrived (0.5). The timestamp
    /// lets `ip_fetch_in_flight` time the fetch out instead of trusting it forever.
    ip_fetch_started: Option<Instant>,
    vpn_active: bool,
    advanced_expanded: bool,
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
    /// Surface actions from the tooltip widget (Phase 3.2). The tooltip is a
    /// Wayland subsurface, so it drives itself through the surface action API.
    Surface(cosmic::surface::Action<Message>),
    /// Enable/disable one segment (Phase 3.4).
    ToggleSegment(Segment),
    /// Accent-colour one segment.
    ToggleSegmentAccent(Segment),
    /// Move one segment earlier (`-1`) or later (`+1`) in the panel order.
    MoveSegment(Segment, isize),
    /// Apply a one-click preset (Phase 3.7).
    ApplyPreset(Preset),
    ToggleAdvancedSection,
    UpdateConfig(NetMonitorConfig),
    RefreshNetwork,
    RefreshIp,
    UpdateNetworkInfo(NetworkInfo),
    UpdatePublicIp(String),
    UpdateLocalIp(String),
    UpdateVpnActive(bool),
    ProcessVpnAndIp {
        old_ip: String,
        new_ip: String,
        vpn_active: bool,
    },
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
        let (want_network, want_vpn, want_public_ip, want_local_ip) = (
            enabled(Segment::Network),
            enabled(Segment::Vpn),
            enabled(Segment::PublicIp),
            enabled(Segment::LocalIp),
        );

        let window = Window {
            core,
            popup: None,
            config,
            network_info: NetworkInfo {
                wifi_networks: Vec::new(),
                ethernet_interfaces: Vec::new(),
                vpn_tunnels: Vec::new(),
                default_interface: None,
            },
            last_network_refresh: Instant::now() - NETWORK_REFRESH_INTERVAL,
            public_display: "Loading...".to_string(),
            local_display: "Loading...".to_string(),
            last_ip_refresh: Instant::now() - PUBLIC_IP_REFRESH_INTERVAL,
            ip_fetch_started: None,
            vpn_active: false,
            advanced_expanded: false,
            autosize_id: widget::Id::unique(),
        };

        // 0.6: only fetch what is actually displayed. Previously all four ran
        // unconditionally regardless of the `show_*` flags.
        let mut initial_tasks = Vec::new();
        if want_network {
            initial_tasks.push(cosmic::Task::perform(fetch_network_info(), |info| {
                cosmic::Action::App(Message::UpdateNetworkInfo(info))
            }));
        }
        if want_public_ip {
            initial_tasks.push(cosmic::Task::perform(fetch_public_ip(), |ip| {
                cosmic::Action::App(Message::UpdatePublicIp(ip))
            }));
        }
        if want_local_ip {
            initial_tasks.push(cosmic::Task::perform(fetch_local_ip(), |ip| {
                cosmic::Action::App(Message::UpdateLocalIp(ip))
            }));
        }
        if want_vpn {
            initial_tasks.push(cosmic::Task::perform(async { is_vpn_active() }, |active| {
                cosmic::Action::App(Message::UpdateVpnActive(active))
            }));
        }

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
            widget::text("⋯").into()
        } else if elements.len() == 1 {
            elements.remove(0)
        } else {
            // Join with a separator between each pair. Built as a single row so
            // the separator styling is one place, and so the whole item
            // ellipsizes as a unit.
            let mut row = widget::Row::new();
            let last = elements.len() - 1;
            for (i, el) in elements.into_iter().enumerate() {
                row = row.push(el);
                if i != last {
                    row = row.push(widget::text(self.config.separator.clone()));
                }
            }
            row.into()
        };

        // Phase 3.3: ellipsize against the width the panel actually offers.
        //
        // `autosize` sizes to content by default (`auto_width: true`), which is
        // what let long text stretch the panel. `suggested_bounds` is the width
        // the panel is willing to give us, so when it is known we stop
        // auto-sizing the width and cap it — the text then ellipsizes instead of
        // pushing the panel wider. When it is unknown we leave the previous
        // behaviour, so a missing hint cannot make the applet collapse to
        // nothing.
        let mut autosize = widget::autosize::autosize(
            widget::mouse_area(content).on_press(Message::TogglePopup),
            self.autosize_id.clone(),
        );
        if let Some(bounds) = self.core.applet.suggested_bounds {
            // Leave a small margin; the panel adds padding around the applet.
            let max_width = (bounds.width - 8.0).max(24.0);
            autosize = autosize.auto_width(false).max_width(max_width);
        }

        // Phase 3.2: full detail on hover. The tooltip is a Wayland subsurface
        // owned by the panel, so it is driven through surface actions rather
        // than by our own state. `has_popup` suppresses it while the settings
        // popup is open.
        self.core
            .applet
            .applet_tooltip::<Message>(
                autosize,
                self.network_info
                    .format_tooltip(&self.public_display, &self.local_display),
                self.popup.is_some(),
                Message::Surface,
                None,
            )
            .into()
    }
    fn view_window(&self, _id: Id) -> Element<'_, Message> {
        let spacing = cosmic::theme::spacing();

        // Phase 3.7: presets for the common configurations, so the usual cases
        // are one click. The per-segment controls below cover everything else.
        let mut preset_row = widget::Row::new().spacing(spacing.space_xxs);
        for preset in Preset::ALL {
            preset_row = preset_row.push(
                widget::button::standard(preset.label()).on_press(Message::ApplyPreset(preset)),
            );
        }
        let preset_section = settings::section().title("Presets").add(preset_row);

        // Phase 3.4: one row per segment, in display order, each with an
        // enable toggle, an accent toggle, and move up/down controls. This is
        // what lets the user order all four elements freely — the previous
        // group-swap model could not express "VPN before network".
        let mut segment_section = settings::section().title("Panel items");

        let count = self.config.segments.len();
        for (i, seg) in self.config.segments.iter().enumerate() {
            let segment = seg.segment;

            // Move controls, disabled at the ends.
            let mut controls = widget::Row::new().spacing(spacing.space_xxs);
            if i > 0 {
                controls = controls.push(
                    widget::button::icon(widget::icon::from_name("go-up-symbolic"))
                        .on_press(Message::MoveSegment(segment, -1)),
                );
            }
            if i + 1 < count {
                controls = controls.push(
                    widget::button::icon(widget::icon::from_name("go-down-symbolic"))
                        .on_press(Message::MoveSegment(segment, 1)),
                );
            }

            let item = widget::Row::new()
                .push(
                    // Show the label as it will appear in the panel, so a
                    // renamed segment is recognisable here too (3.5).
                    widget::text(seg.display_label().to_string())
                        .width(Length::Fill)
                        .ellipsize(Ellipsize::End(EllipsizeHeightLimit::Lines(1))),
                )
                .push(controls)
                .push(
                    // Accent toggle. Labelled by icon since space is tight at
                    // the popup's fixed 360px width.
                    widget::button::icon(widget::icon::from_name("applications-graphics-symbolic"))
                        .on_press(Message::ToggleSegmentAccent(segment))
                        .class(if seg.accent {
                            cosmic::theme::Button::Suggested
                        } else {
                            cosmic::theme::Button::Standard
                        }),
                )
                .push(
                    widget::toggler(seg.enabled)
                        .on_toggle(move |_| Message::ToggleSegment(segment)),
                )
                .align_y(Alignment::Center);

            segment_section = segment_section.add(item);
        }

        let advanced_section = widget::container(
            widget::Column::new()
                .push(
                    widget::button::custom(
                        widget::row![
                            widget::text("Advanced Settings"),
                            widget::Space::new().width(Length::Fill),
                            widget::icon::from_name(if self.advanced_expanded {
                                "pan-down-symbolic"
                            } else {
                                "pan-end-symbolic"
                            })
                        ]
                        .align_y(Alignment::Center),
                    )
                    .on_press(Message::ToggleAdvancedSection)
                    .width(Length::Fill),
                )
                .push_maybe(if self.advanced_expanded {
                    Some(
                        widget::Column::new()
                            .push(widget::text(
                                "Use the arrows to arrange the panel items; the \
                                 order here is the order they appear.",
                            ))
                            .spacing(spacing.space_s),
                    )
                } else {
                    None
                })
                .spacing(spacing.space_s),
        )
        .padding([spacing.space_s, 0]);

        let content = widget::Column::new()
            .push(preset_section)
            .push(segment_section)
            .push(advanced_section)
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

        if enabled(Segment::Network) || enabled(Segment::Vpn) {
            subscriptions.push(Subscription::run(|| {
                cosmic::iced::stream::channel(4, move |mut channel: cosmic::iced::futures::channel::mpsc::Sender<Message>| async move {
                    let mut interval = time::interval(NETWORK_REFRESH_INTERVAL);
                    loop {
                        interval.tick().await;
                        let _ = channel.send(Message::RefreshNetwork).await;
                    }
                })
            }));
        }

        if enabled(Segment::LocalIp) {
            subscriptions.push(Subscription::run(|| {
                cosmic::iced::stream::channel(4, move |mut channel: cosmic::iced::futures::channel::mpsc::Sender<Message>| async move {
                    // 0.4: was a hardcoded `Duration::from_secs(5)`, a second
                    // copy of the local-IP interval that could drift from the
                    // constant. Use the constant.
                    let mut interval = time::interval(NETWORK_REFRESH_INTERVAL);
                    loop {
                        interval.tick().await;
                        let ip = fetch_local_ip().await;
                        let _ = channel.send(Message::UpdateLocalIp(ip)).await;
                    }
                })
            }));
        }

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
                    self.advanced_expanded = false;
                }
            }
            Message::Surface(action) => {
                return cosmic::task::message(cosmic::Action::Surface(action));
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
            Message::MoveSegment(segment, delta) => {
                self.config.move_segment(segment, delta);
                self.save_config();
            }
            Message::ApplyPreset(preset) => {
                self.config.apply_preset(preset);
                self.save_config();
            }
            Message::ToggleAdvancedSection => {
                self.advanced_expanded = !self.advanced_expanded;
            }
            Message::RefreshNetwork => {
                if self.last_network_refresh.elapsed() >= NETWORK_REFRESH_INTERVAL {
                    self.last_network_refresh = Instant::now();
                    return cosmic::Task::perform(fetch_network_info(), |info| {
                        cosmic::Action::App(Message::UpdateNetworkInfo(info))
                    });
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
            Message::UpdateNetworkInfo(info) => {
                let had_vpn = !self.network_info.vpn_tunnels.is_empty();
                self.network_info = info;
                let has_vpn_now = !self.network_info.vpn_tunnels.is_empty();

                if had_vpn != has_vpn_now && !self.ip_fetch_in_flight() {
                    self.begin_ip_fetch();
                    self.last_ip_refresh = Instant::now();
                    return cosmic::Task::perform(fetch_public_ip(), |ip| {
                        cosmic::Action::App(Message::UpdatePublicIp(ip))
                    });
                }
            }
            Message::UpdatePublicIp(ip) => {
                self.public_display = ip;
                self.end_ip_fetch();
            }
            Message::UpdateLocalIp(ip) => {
                let old_ip = self.local_display.clone();
                self.local_display = ip.clone();

                return cosmic::Task::perform(
                    async move {
                        let vpn_active = is_vpn_active();
                        (old_ip, ip, vpn_active)
                    },
                    |(old_ip, new_ip, vpn_active)| {
                        cosmic::Action::App(Message::ProcessVpnAndIp {
                            old_ip,
                            new_ip,
                            vpn_active,
                        })
                    },
                );
            }
            Message::ProcessVpnAndIp {
                old_ip,
                new_ip: _,
                vpn_active,
            } => {
                let vpn_state_changed = vpn_active != self.vpn_active;
                self.vpn_active = vpn_active;

                let should_refresh =
                    (old_ip != self.local_display && old_ip != "Loading...") || vpn_state_changed;

                if vpn_state_changed {
                    let mut tasks = vec![cosmic::Task::perform(fetch_network_info(), |info| {
                        cosmic::Action::App(Message::UpdateNetworkInfo(info))
                    })];

                    if should_refresh && !self.ip_fetch_in_flight() {
                        self.begin_ip_fetch();
                        self.last_ip_refresh = Instant::now();
                        tasks.push(cosmic::Task::perform(fetch_public_ip(), |new_ip| {
                            cosmic::Action::App(Message::UpdatePublicIp(new_ip))
                        }));
                    }

                    return cosmic::Task::batch(tasks);
                }

                if should_refresh && !self.ip_fetch_in_flight() {
                    self.begin_ip_fetch();
                    self.last_ip_refresh = Instant::now();
                    return cosmic::Task::perform(fetch_public_ip(), |new_ip| {
                        cosmic::Action::App(Message::UpdatePublicIp(new_ip))
                    });
                }
            }
            Message::UpdateVpnActive(active) => {
                self.vpn_active = active;
            }
            Message::UpdateConfig(config) => {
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

        // IP segments are abbreviated for the panel; the tooltip shows the full
        // values (3.1 + 3.2).
        let text = match seg.segment {
            Segment::Network => self.network_info.format_networks(&self.config.offline_text),
            Segment::Vpn => self.network_info.format_vpn(&self.config.vpn_idle_text),
            Segment::PublicIp => abbreviate_ip(&self.public_display),
            Segment::LocalIp => abbreviate_ip(&self.local_display),
        };

        Some(
            widget::text(text)
                .class(class)
                .ellipsize(Ellipsize::End(EllipsizeHeightLimit::Lines(1)))
                .into(),
        )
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
        default_interface: None,
    };

    // Live VPN tunnels straight from sysfs (single source of truth, ROADMAP §5.3).
    info.vpn_tunnels = net::vpn_tunnels();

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

/// The local IP of the default-route interface, from getifaddrs(3).
fn get_default_interface_ip() -> Result<String, Error> {
    let iface = net::default_interface().ok_or("No default interface found")?;
    let ip = net::interface_ip(&iface).ok_or("No address for default interface")?;
    Ok(ip.to_string())
}

async fn fetch_public_ip() -> String {
    match fetch_desec_ip().await {
        Ok(ip) => return ip,
        Err(_) => {}
    }

    match fetch_mullvad_ip().await {
        Ok(ip) => ip,
        Err(_) => "Offline".to_string(),
    }
}

async fn fetch_local_ip() -> String {
    match get_default_interface_ip() {
        Ok(ip) => ip,
        Err(_) => "No Network".to_string(),
    }
}

/// Whether any VPN tunnel is currently up (sysfs, no subprocess).
fn is_vpn_active() -> bool {
    !net::vpn_tunnels().is_empty()
}

async fn fetch_desec_ip() -> Result<String, &'static str> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|_| "Client build failed")?;

    let response = client
        .get("https://checkip.dedyn.io/")
        .send()
        .await
        .map_err(|_| "Request failed")?;

    if response.status() == 429 {
        return Err("Rate limited");
    }

    if !response.status().is_success() {
        return Err("HTTP error");
    }

    let text = response.text().await.map_err(|_| "Read failed")?;
    let ip = text.trim();

    if ip.parse::<IpAddr>().is_ok() {
        Ok(ip.to_string())
    } else {
        Err("Invalid IP")
    }
}

async fn fetch_mullvad_ip() -> Result<String, &'static str> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|_| "Client build failed")?;

    let response = client
        .get("https://am.i.mullvad.net/ip")
        .send()
        .await
        .map_err(|_| "Request failed")?;

    if response.status() == 429 {
        return Err("Rate limited");
    }

    if !response.status().is_success() {
        return Err("HTTP error");
    }

    let text = response.text().await.map_err(|_| "Read failed")?;
    let ip = text.trim();

    if ip.parse::<IpAddr>().is_ok() {
        Ok(ip.to_string())
    } else {
        Err("Invalid IP")
    }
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
            default_interface: None,
        };
        assert!(info.is_offline());
        assert_eq!(info.format_networks("Offline"), "Offline");
        assert_eq!(info.format_vpn("•"), "•");
    }

    #[test]
    fn formats_connection_name_with_spaces() {
        // Regression for Phase 0.2: a stock wired connection must render.
        let info = NetworkInfo {
            wifi_networks: vec![],
            ethernet_interfaces: vec!["Wired connection 1".to_string()],
            vpn_tunnels: vec![],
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
            default_interface: Some("Home".to_string()),
        };
        // Two connections -> the default one is marked with `*`.
        assert_eq!(info.format_networks("Offline"), "Home* Wired connection 1");
    }

    #[test]
    fn formats_vpn_tunnels() {
        let info = NetworkInfo {
            wifi_networks: vec![],
            ethernet_interfaces: vec![],
            vpn_tunnels: vec!["wg0".to_string(), "tun0".to_string()],
            default_interface: None,
        };
        assert_eq!(info.format_vpn("•"), "wg0 tun0");
    }

    // ---- tooltip (Phase 3.2) ----------------------------------------------

    #[test]
    fn tooltip_lists_all_detail() {
        let info = NetworkInfo {
            wifi_networks: vec!["Home".to_string()],
            ethernet_interfaces: vec!["Wired connection 1".to_string()],
            vpn_tunnels: vec!["wg0".to_string()],
            default_interface: Some("Wired connection 1".to_string()),
        };
        let tip = info.format_tooltip("203.0.113.5", "192.168.1.20");
        assert!(tip.contains("WiFi: Home"), "{tip}");
        assert!(tip.contains("Ethernet: Wired connection 1"), "{tip}");
        assert!(tip.contains("Default route: Wired connection 1"), "{tip}");
        assert!(tip.contains("VPN: wg0"), "{tip}");
        assert!(tip.contains("Public IP: 203.0.113.5"), "{tip}");
        assert!(tip.contains("Local IP: 192.168.1.20"), "{tip}");
    }

    #[test]
    fn tooltip_marks_absent_things_as_dashes() {
        // Offline with no VPN: every section still appears, so the tooltip does
        // not change shape between states.
        let info = NetworkInfo {
            wifi_networks: vec![],
            ethernet_interfaces: vec![],
            vpn_tunnels: vec![],
            default_interface: None,
        };
        let tip = info.format_tooltip("Offline", "No Network");
        assert!(tip.contains("WiFi: —"), "{tip}");
        assert!(tip.contains("Ethernet: —"), "{tip}");
        assert!(tip.contains("Default route: —"), "{tip}");
        assert!(tip.contains("VPN: none"), "{tip}");
    }

    #[test]
    fn tooltip_shows_full_ipv6_unabbreviated() {
        // The tooltip is the reveal surface for 3.1's abbreviation: the full
        // address must appear here even when the panel shows a shortened form.
        let info = NetworkInfo {
            wifi_networks: vec![],
            ethernet_interfaces: vec!["enp1s0".to_string()],
            vpn_tunnels: vec![],
            default_interface: Some("enp1s0".to_string()),
        };
        let full = "2001:0db8:85a3:0000:0000:8a2e:0370:7334";
        let tip = info.format_tooltip(full, full);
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
        // "Loading...", "Offline", "No Network" are not IPs and are short.
        for s in ["Loading...", "Offline", "No Network"] {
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
        assert_eq!(config.segments.len(), 4);
        let enabled: Vec<Segment> = config.enabled_segments().map(|s| s.segment).collect();
        assert_eq!(enabled, vec![Segment::PublicIp]);
    }

    #[test]
    fn default_order_is_network_vpn_public_local() {
        let config = NetMonitorConfig::default();
        let order: Vec<Segment> = config.segments.iter().map(|s| s.segment).collect();
        assert_eq!(order, Segment::ALL.to_vec());
    }

    #[test]
    fn moves_a_segment_earlier_and_later() {
        let mut config = NetMonitorConfig::default();
        // Move VPN (index 1) before Network (index 0) — the case the old
        // two-group model could not express.
        config.move_segment(Segment::Vpn, -1);
        let order: Vec<Segment> = config.segments.iter().map(|s| s.segment).collect();
        assert_eq!(
            order,
            vec![
                Segment::Vpn,
                Segment::Network,
                Segment::PublicIp,
                Segment::LocalIp
            ]
        );

        // And back.
        config.move_segment(Segment::Vpn, 1);
        let order: Vec<Segment> = config.segments.iter().map(|s| s.segment).collect();
        assert_eq!(order, Segment::ALL.to_vec());
    }

    #[test]
    fn moves_at_the_edges_are_no_ops() {
        let mut config = NetMonitorConfig::default();
        let before: Vec<Segment> = config.segments.iter().map(|s| s.segment).collect();

        config.move_segment(Segment::Network, -1); // already first
        config.move_segment(Segment::LocalIp, 1); // already last
        config.move_segment(Segment::Network, -100);
        config.move_segment(Segment::LocalIp, 100);

        let after: Vec<Segment> = config.segments.iter().map(|s| s.segment).collect();
        assert_eq!(before, after);
    }

    #[test]
    fn moving_an_absent_segment_is_a_no_op() {
        let mut config = NetMonitorConfig {
            segments: vec![SegmentConfig::new(Segment::PublicIp)],
            ..Default::default()
        };
        config.validate(); // repairs to all four
        config.move_segment(Segment::Vpn, -1);
        assert_eq!(config.segments.len(), 4);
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
                    segment: Segment::Vpn,
                    enabled: true,
                    accent: true,
                    label: String::new(),
                },
                SegmentConfig {
                    segment: Segment::Vpn,
                    enabled: false,
                    accent: false,
                    label: String::new(),
                },
            ],
            ..Default::default()
        };
        config.validate();
        let vpns: Vec<&SegmentConfig> = config
            .segments
            .iter()
            .filter(|s| s.segment == Segment::Vpn)
            .collect();
        assert_eq!(vpns.len(), 1);
        // The first occurrence's settings survive.
        assert!(vpns[0].enabled);
        assert!(vpns[0].accent);
        // And the missing three were appended.
        assert_eq!(config.segments.len(), 4);
    }

    #[test]
    fn validate_preserves_custom_order_and_settings() {
        let mut config = NetMonitorConfig {
            segments: vec![
                SegmentConfig {
                    segment: Segment::LocalIp,
                    enabled: true,
                    accent: true,
                    label: String::new(),
                },
                SegmentConfig {
                    segment: Segment::Network,
                    enabled: true,
                    accent: false,
                    label: String::new(),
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
        assert_eq!(config.segments.len(), 4);
    }

    #[test]
    fn enabled_segments_respects_order_and_flags() {
        let mut config = NetMonitorConfig::default();
        for s in config.segments.iter_mut() {
            s.enabled = true;
        }
        config.move_segment(Segment::LocalIp, -1); // ...PublicIp, LocalIp -> LocalIp, PublicIp
        let enabled: Vec<Segment> = config.enabled_segments().map(|s| s.segment).collect();
        assert_eq!(
            enabled,
            vec![
                Segment::Network,
                Segment::Vpn,
                Segment::LocalIp,
                Segment::PublicIp
            ]
        );
    }

    // ---- configurable text (Phase 3.5) ------------------------------------

    #[test]
    fn default_text_matches_previous_hardcoded_values() {
        let config = NetMonitorConfig::default();
        assert_eq!(config.separator, " | ");
        assert_eq!(config.offline_text, "Offline");
        assert_eq!(config.vpn_idle_text, "•");
    }

    #[test]
    fn offline_text_is_configurable() {
        let info = NetworkInfo {
            wifi_networks: vec![],
            ethernet_interfaces: vec![],
            vpn_tunnels: vec![],
            default_interface: None,
        };
        assert_eq!(info.format_networks("Sin conexión"), "Sin conexión");
    }

    #[test]
    fn vpn_idle_text_is_configurable() {
        let info = NetworkInfo {
            wifi_networks: vec![],
            ethernet_interfaces: vec![],
            vpn_tunnels: vec![],
            default_interface: None,
        };
        assert_eq!(info.format_vpn("—"), "—");
        assert_eq!(info.format_vpn(""), "");
    }

    // ---- presets (Phase 3.7) ----------------------------------------------

    #[test]
    fn preset_public_ip_only() {
        let mut config = NetMonitorConfig::default();
        for s in config.segments.iter_mut() {
            s.enabled = true;
        }
        config.apply_preset(Preset::PublicIpOnly);
        let on: Vec<Segment> = config.enabled_segments().map(|s| s.segment).collect();
        assert_eq!(on, vec![Segment::PublicIp]);
    }

    #[test]
    fn preset_network_and_vpn() {
        let mut config = NetMonitorConfig::default();
        config.apply_preset(Preset::NetworkAndVpn);
        let on: Vec<Segment> = config.enabled_segments().map(|s| s.segment).collect();
        assert_eq!(on, vec![Segment::Network, Segment::Vpn]);
    }

    #[test]
    fn preset_everything_enables_all_four() {
        let mut config = NetMonitorConfig::default();
        config.apply_preset(Preset::Everything);
        assert_eq!(config.enabled_segments().count(), 4);
    }

    #[test]
    fn preset_does_not_change_order() {
        let mut config = NetMonitorConfig::default();
        config.move_segment(Segment::Vpn, -1); // custom order
        let before: Vec<Segment> = config.segments.iter().map(|s| s.segment).collect();
        config.apply_preset(Preset::Everything);
        let after: Vec<Segment> = config.segments.iter().map(|s| s.segment).collect();
        assert_eq!(before, after);
    }

    #[test]
    fn segment_label_override_falls_back_when_empty() {
        let mut seg = SegmentConfig::new(Segment::Vpn);
        // Empty means "use the built-in label".
        assert_eq!(seg.display_label(), "VPN");
        // A non-empty override wins.
        seg.label = "Tunnel".to_string();
        assert_eq!(seg.display_label(), "Tunnel");
    }
}
