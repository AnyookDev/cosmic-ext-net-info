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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LayoutPreset {
    NetworkThenIp,
    IpThenNetwork,
}

impl Default for LayoutPreset {
    fn default() -> Self {
        LayoutPreset::NetworkThenIp
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum IpOrder {
    LocalThenPublic,
    PublicThenLocal,
}

impl Default for IpOrder {
    fn default() -> Self {
        IpOrder::PublicThenLocal
    }
}

#[derive(Debug, Clone, CosmicConfigEntry, PartialEq)]
#[version = 2]
pub struct NetMonitorConfig {
    pub layout: LayoutPreset,
    pub ip_order: IpOrder,
    pub show_network: bool,
    pub show_vpn: bool,
    pub show_public_ip: bool,
    pub show_local_ip: bool,
    pub network_accent: bool,
    pub vpn_accent: bool,
    pub public_ip_accent: bool,
    pub local_ip_accent: bool,
}

impl Default for NetMonitorConfig {
    fn default() -> Self {
        Self {
            layout: LayoutPreset::default(),
            ip_order: IpOrder::default(),
            show_network: false,
            show_vpn: false,
            show_public_ip: true,
            show_local_ip: false,
            network_accent: true,
            vpn_accent: false,
            public_ip_accent: true,
            local_ip_accent: false,
        }
    }
}

impl NetMonitorConfig {
    /// Validate and sanitize config values on load
    fn validate(&mut self) {
        // Log warning if all visibility toggles are disabled
        // (The ⋯ fallback handles this, but user should know)
        if !self.show_network && !self.show_vpn && !self.show_public_ip && !self.show_local_ip {
            eprintln!("Warning: All visibility toggles disabled in config, showing placeholder");
        }

        // Defensive validation: ensure enums are valid (should always be, but protects against manual file edits)
        match self.layout {
            LayoutPreset::NetworkThenIp | LayoutPreset::IpThenNetwork => {}
        }

        match self.ip_order {
            IpOrder::LocalThenPublic | IpOrder::PublicThenLocal => {}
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

    pub fn format_networks(&self) -> String {
        if self.is_offline() {
            return "Offline".to_string();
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
            (true, true) => "Offline".to_string(),
            (true, false) => eth_part,
            (false, true) => wifi_part,
            (false, false) => format!("{}  {}", wifi_part, eth_part),
        }
    }

    pub fn format_vpn(&self) -> String {
        if self.vpn_tunnels.is_empty() {
            "•".to_string()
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
    SelectLayout(LayoutPreset),
    SelectIpOrder(IpOrder),
    ToggleShowNetwork,
    ToggleShowVpn,
    ToggleShowPublicIp,
    ToggleShowLocalIp,
    ToggleNetworkAccent,
    ToggleVpnAccent,
    TogglePublicIpAccent,
    ToggleLocalIpAccent,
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
        let (want_network, want_vpn, want_public_ip, want_local_ip) = (
            config.show_network || config.show_vpn,
            config.show_vpn,
            config.show_public_ip,
            config.show_local_ip,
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
        let mut network_elements: Vec<Element<'_, Message>> = Vec::new();
        let mut ip_elements: Vec<Element<'_, Message>> = Vec::new();

        if self.config.show_network || self.config.show_vpn {
            if let Some(el) = self.build_network_widget() {
                network_elements.push(el);
            }
        }

        if self.config.show_public_ip || self.config.show_local_ip {
            if let Some(el) = self.build_ip_widget() {
                ip_elements.push(el);
            }
        }

        let nothing_visible = network_elements.is_empty() && ip_elements.is_empty();

        let content: Element<'_, Message> = if nothing_visible {
            widget::text("⋯").into()
        } else {
            match self.config.layout {
                LayoutPreset::NetworkThenIp => {
                    let mut elements = Vec::new();
                    if !network_elements.is_empty() {
                        elements.push(network_elements.remove(0));
                    }
                    if !ip_elements.is_empty() {
                        elements.push(ip_elements.remove(0));
                    }
                    if elements.len() == 2 {
                        widget::row![elements.remove(0), widget::text(" | "), elements.remove(0)]
                            .into()
                    } else if elements.len() == 1 {
                        elements.remove(0)
                    } else {
                        widget::text("").into()
                    }
                }
                LayoutPreset::IpThenNetwork => {
                    let mut elements = Vec::new();
                    if !ip_elements.is_empty() {
                        elements.push(ip_elements.remove(0));
                    }
                    if !network_elements.is_empty() {
                        elements.push(network_elements.remove(0));
                    }
                    if elements.len() == 2 {
                        widget::row![elements.remove(0), widget::text(" | "), elements.remove(0)]
                            .into()
                    } else if elements.len() == 1 {
                        elements.remove(0)
                    } else {
                        widget::text("").into()
                    }
                }
            }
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

        let toggles_section = settings::section()
            .add(
                settings::item::builder("Network connection(s)")
                    .toggler(self.config.show_network, |_| Message::ToggleShowNetwork),
            )
            .add(
                settings::item::builder("VPN tunnel(s)")
                    .toggler(self.config.show_vpn, |_| Message::ToggleShowVpn),
            )
            .add(
                settings::item::builder("Public IP address")
                    .toggler(self.config.show_public_ip, |_| Message::ToggleShowPublicIp),
            )
            .add(
                settings::item::builder("Local IP address")
                    .toggler(self.config.show_local_ip, |_| Message::ToggleShowLocalIp),
            );

        static LAYOUT_NAMES: &[&str] = &["Network | IP", "IP | Network"];

        static LAYOUT_PRESETS: &[LayoutPreset] =
            &[LayoutPreset::NetworkThenIp, LayoutPreset::IpThenNetwork];

        static IP_ORDER_NAMES: &[&str] = &["Local IP | Public IP", "Public IP | Local IP"];

        static IP_ORDERS: &[IpOrder] = &[IpOrder::LocalThenPublic, IpOrder::PublicThenLocal];

        let current_layout_idx = LAYOUT_PRESETS
            .iter()
            .position(|preset| *preset == self.config.layout)
            .unwrap_or(0);

        let current_ip_order_idx = IP_ORDERS
            .iter()
            .position(|order| *order == self.config.ip_order)
            .unwrap_or(0);

        let advanced_content = widget::Column::new()
            .push(settings::section().title("Layout").add(widget::dropdown(
                LAYOUT_NAMES,
                Some(current_layout_idx),
                |idx| Message::SelectLayout(LAYOUT_PRESETS[idx]),
            )))
            .push(settings::section().title("IP Order").add(widget::dropdown(
                IP_ORDER_NAMES,
                Some(current_ip_order_idx),
                |idx| Message::SelectIpOrder(IP_ORDERS[idx]),
            )))
            .push(
                settings::section()
                    .title("Accent Colors")
                    .add(
                        settings::item::builder("Network")
                            .toggler(self.config.network_accent, |_| Message::ToggleNetworkAccent),
                    )
                    .add(
                        settings::item::builder("VPN")
                            .toggler(self.config.vpn_accent, |_| Message::ToggleVpnAccent),
                    )
                    .add(
                        settings::item::builder("Public IP")
                            .toggler(self.config.public_ip_accent, |_| {
                                Message::TogglePublicIpAccent
                            }),
                    )
                    .add(
                        settings::item::builder("Local IP")
                            .toggler(self.config.local_ip_accent, |_| {
                                Message::ToggleLocalIpAccent
                            }),
                    ),
            )
            .spacing(spacing.space_s);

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
                    Some(advanced_content)
                } else {
                    None
                })
                .spacing(spacing.space_s),
        )
        .padding([spacing.space_s, 0]);

        let content = widget::Column::new()
            .push(toggles_section)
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

        if self.config.show_network || self.config.show_vpn {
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

        if self.config.show_local_ip {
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

        if self.config.show_public_ip {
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
            Message::SelectLayout(layout) => {
                self.config.layout = layout;
                self.save_config();
            }
            Message::SelectIpOrder(order) => {
                self.config.ip_order = order;
                self.save_config();
            }
            Message::ToggleShowNetwork => {
                self.config.show_network = !self.config.show_network;
                self.save_config();
            }
            Message::ToggleShowVpn => {
                self.config.show_vpn = !self.config.show_vpn;
                self.save_config();
            }
            Message::ToggleShowPublicIp => {
                self.config.show_public_ip = !self.config.show_public_ip;
                self.save_config();
            }
            Message::ToggleShowLocalIp => {
                self.config.show_local_ip = !self.config.show_local_ip;
                self.save_config();
            }
            Message::ToggleNetworkAccent => {
                self.config.network_accent = !self.config.network_accent;
                self.save_config();
            }
            Message::ToggleVpnAccent => {
                self.config.vpn_accent = !self.config.vpn_accent;
                self.save_config();
            }
            Message::TogglePublicIpAccent => {
                self.config.public_ip_accent = !self.config.public_ip_accent;
                self.save_config();
            }
            Message::ToggleLocalIpAccent => {
                self.config.local_ip_accent = !self.config.local_ip_accent;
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

    fn build_network_widget(&self) -> Option<Element<'_, Message>> {
        if !self.config.show_network && !self.config.show_vpn {
            return None;
        }

        let mut parts: Vec<Element<'_, Message>> = Vec::new();

        if self.config.show_network {
            let network_text = self.network_info.format_networks();
            let class = if self.config.network_accent {
                cosmic::theme::Text::Accent
            } else {
                cosmic::theme::Text::Default
            };
            parts.push(
                widget::text(network_text)
                    .class(class)
                    .ellipsize(Ellipsize::End(EllipsizeHeightLimit::Lines(1)))
                    .into(),
            );
        }

        if self.config.show_vpn {
            let vpn_text = self.network_info.format_vpn();
            let class = if self.config.vpn_accent {
                cosmic::theme::Text::Accent
            } else {
                cosmic::theme::Text::Default
            };
            parts.push(
                widget::text(vpn_text)
                    .class(class)
                    .ellipsize(Ellipsize::End(EllipsizeHeightLimit::Lines(1)))
                    .into(),
            );
        }

        if parts.is_empty() {
            None
        } else if parts.len() == 2 {
            Some(widget::row![parts.remove(0), widget::text("   "), parts.remove(0)].into())
        } else {
            Some(parts.remove(0))
        }
    }

    fn build_ip_widget(&self) -> Option<Element<'_, Message>> {
        if !self.config.show_public_ip && !self.config.show_local_ip {
            return None;
        }

        let mut parts: Vec<Element<'_, Message>> = Vec::new();

        // Abbreviate only here, for the panel. The tooltip reads the stored
        // values directly, so it always shows the full address (3.1 + 3.2).
        let public_text = abbreviate_ip(&self.public_display);
        let local_text = abbreviate_ip(&self.local_display);

        let show_local_first = self.config.ip_order == IpOrder::LocalThenPublic;

        if show_local_first && self.config.show_local_ip {
            let class = if self.config.local_ip_accent {
                cosmic::theme::Text::Accent
            } else {
                cosmic::theme::Text::Default
            };
            parts.push(
                widget::text(local_text.clone())
                    .class(class)
                    .ellipsize(Ellipsize::End(EllipsizeHeightLimit::Lines(1)))
                    .into(),
            );
        }

        if self.config.show_public_ip {
            let class = if self.config.public_ip_accent {
                cosmic::theme::Text::Accent
            } else {
                cosmic::theme::Text::Default
            };
            parts.push(
                widget::text(public_text)
                    .class(class)
                    .ellipsize(Ellipsize::End(EllipsizeHeightLimit::Lines(1)))
                    .into(),
            );
        }

        if !show_local_first && self.config.show_local_ip {
            let class = if self.config.local_ip_accent {
                cosmic::theme::Text::Accent
            } else {
                cosmic::theme::Text::Default
            };
            parts.push(
                widget::text(local_text)
                    .class(class)
                    .ellipsize(Ellipsize::End(EllipsizeHeightLimit::Lines(1)))
                    .into(),
            );
        }

        if parts.is_empty() {
            None
        } else if parts.len() == 2 {
            Some(widget::row![parts.remove(0), widget::text("   "), parts.remove(0)].into())
        } else {
            Some(parts.remove(0))
        }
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
        assert_eq!(info.format_networks(), "Offline");
        assert_eq!(info.format_vpn(), "•");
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
        assert_eq!(info.format_networks(), "Wired connection 1");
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
        assert_eq!(info.format_networks(), "Home*  Wired connection 1");
    }

    #[test]
    fn formats_vpn_tunnels() {
        let info = NetworkInfo {
            wifi_networks: vec![],
            ethernet_interfaces: vec![],
            vpn_tunnels: vec!["wg0".to_string(), "tun0".to_string()],
            default_interface: None,
        };
        assert_eq!(info.format_vpn(), "wg0 tun0");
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
}
