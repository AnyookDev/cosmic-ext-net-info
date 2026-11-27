use cosmic::app::Core;
use cosmic::cosmic_config::{self, cosmic_config_derive::CosmicConfigEntry, CosmicConfigEntry};
use cosmic::iced::platform_specific::shell::commands::popup::{destroy_popup, get_popup};
use cosmic::iced::{window::Id, Alignment, Length, Limits, Subscription};
use cosmic::iced::futures::SinkExt;
use cosmic::prelude::*;
use cosmic::widget::{self, settings};
use serde::{Deserialize, Serialize};
use std::net::IpAddr;
use std::time::{Duration, Instant};
use tokio::time;

const APP_ID: &str = "io.github.AnyookDev.cosmic-ext-net-info";
const NETWORK_REFRESH_INTERVAL: Duration = Duration::from_secs(5);
const PUBLIC_IP_REFRESH_INTERVAL: Duration = Duration::from_secs(30);
const CMD_TIMEOUT: Duration = Duration::from_secs(2);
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

/// A parsed entry from `ip link show`: the interface name and its `<FLAGS>` list.
#[derive(Debug, Clone, PartialEq, Eq)]
struct IpLinkEntry {
    name: String,
    flags: Vec<String>,
}

impl IpLinkEntry {
    fn has_flag(&self, flag: &str) -> bool {
        self.flags.iter().any(|f| f == flag)
    }

    /// Whether the interface is operationally usable.
    ///
    /// NOT `line.contains("UP")`: a disconnected NIC renders as
    /// `<NO-CARRIER,BROADCAST,MULTICAST,UP> ... state DOWN` — the raw line
    /// contains the substring `UP` (in `UP` and in `LOWER_UP`) yet the link is
    /// down, so the old check reported unplugged interfaces as active tunnels.
    ///
    /// NOT `state UP` either: a live WireGuard interface reports `state UNKNOWN`,
    /// so keying on `state` would break VPN detection — the applet's whole point.
    ///
    /// The carrier signal is `NO-CARRIER` (equivalently, absence of `LOWER_UP`).
    /// `UP` means administratively up; `LOWER_UP` means the link layer is up.
    /// Require `UP` and the absence of `NO-CARRIER`, which fails *open*: if a
    /// future kernel stops emitting one of these flags, a live tunnel still shows
    /// rather than silently vanishing from the panel.
    fn is_up(&self) -> bool {
        self.has_flag("UP") && !self.has_flag("NO-CARRIER")
    }

    /// Container/bridge/loopback interfaces that are never a user-facing
    /// connection or VPN tunnel.
    fn is_virtual(&self) -> bool {
        self.name.starts_with("docker")
            || self.name.starts_with("veth")
            || self.name.starts_with("br-")
            || self.name.starts_with("virbr")
            || self.name.starts_with("vnet")
            || self.name.starts_with("lo")
    }

    /// Interface-name prefixes that indicate a VPN tunnel. Phase 4 must keep this
    /// vendor-neutral (a tunnel can be `tun*`/`tap*` for OpenVPN and others).
    fn is_tunnel_name(&self) -> bool {
        self.name.starts_with("wg") || self.name.starts_with("tun") || self.name.starts_with("tap")
    }
}

/// Parse `ip link show` output into entries. Pure, so it is unit-testable —
/// every Phase 0 bug was a pure-function bug a test would have caught (§10).
///
/// Only the header lines carry the name and flags; detail lines (indented) are
/// skipped. Example header:
/// `2: enp1s0: <BROADCAST,MULTICAST,UP,LOWER_UP> mtu 1500 ... state UP ...`
fn parse_ip_link(stdout: &str) -> Vec<IpLinkEntry> {
    let mut entries = Vec::new();

    for line in stdout.lines() {
        // Detail lines are indented; headers start at column 0.
        if line.starts_with(char::is_whitespace) {
            continue;
        }

        // Split "N: NAME: <FLAGS> ..." — the name is between the first two colons.
        let Some(first_colon) = line.find(':') else { continue };
        let rest = line[first_colon + 1..].trim_start();
        let Some(second_colon) = rest.find(':') else { continue };
        let name = rest[..second_colon].trim();

        // Interface names are kernel-controlled and argv/path-safe, but the
        // parser is the sink for that assumption, so verify it here.
        if !validate_device_name(name) {
            continue;
        }

        let Some(flags_start) = rest[second_colon + 1..].find('<') else { continue };
        let after_lt = &rest[second_colon + 1 + flags_start + 1..];
        let Some(flags_end) = after_lt.find('>') else { continue };
        let flags: Vec<String> = after_lt[..flags_end]
            .split(',')
            .map(|f| f.trim().to_string())
            .filter(|f| !f.is_empty())
            .collect();

        entries.push(IpLinkEntry {
            name: name.to_string(),
            flags,
        });
    }

    entries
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
    
    pub fn format_networks(&self) -> String {
        if self.is_offline() {
            return "Offline".to_string();
        }
        
        let total_connections = self.wifi_networks.len() + self.ethernet_interfaces.len();
        let show_indicator = total_connections > 1;
        
        let wifi_part = self.wifi_networks.iter().map(|wifi| {
            if show_indicator && Some(wifi.as_str()) == self.default_interface.as_deref() {
                format!("{}*", wifi)
            } else {
                wifi.clone()
            }
        }).collect::<Vec<_>>().join(" ");
        
        let eth_part = self.ethernet_interfaces.iter().map(|eth| {
            if show_indicator && Some(eth.as_str()) == self.default_interface.as_deref() {
                format!("{}*", eth)
            } else {
                eth.clone()
            }
        }).collect::<Vec<_>>().join(" ");
        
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
    ProcessVpnAndIp { old_ip: String, new_ip: String, vpn_active: bool },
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
                    eprintln!("Config load errors (using defaults for invalid values): {:?}", errors);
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
            initial_tasks.push(cosmic::Task::perform(is_vpn_active(), |active| {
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
                        widget::row![elements.remove(0), widget::text(" | "), elements.remove(0)].into()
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
                        widget::row![elements.remove(0), widget::text(" | "), elements.remove(0)].into()
                    } else if elements.len() == 1 {
                        elements.remove(0)
                    } else {
                        widget::text("").into()
                    }
                }
            }
        };
        
        widget::autosize::autosize(
            widget::mouse_area(content).on_press(Message::TogglePopup),
            self.autosize_id.clone()
        ).into()
    }
fn view_window(&self, _id: Id) -> Element<'_, Message> {
    let spacing = cosmic::theme::spacing();
    
    let toggles_section = settings::section()
        .add(settings::item::builder("Network connection(s)")
            .toggler(self.config.show_network, |_| Message::ToggleShowNetwork))
        .add(settings::item::builder("VPN tunnel(s)")
            .toggler(self.config.show_vpn, |_| Message::ToggleShowVpn))
        .add(settings::item::builder("Public IP address")
            .toggler(self.config.show_public_ip, |_| Message::ToggleShowPublicIp))
        .add(settings::item::builder("Local IP address")
            .toggler(self.config.show_local_ip, |_| Message::ToggleShowLocalIp));
    
    static LAYOUT_NAMES: &[&str] = &[
        "Network | IP",
        "IP | Network",
    ];
    
    static LAYOUT_PRESETS: &[LayoutPreset] = &[
        LayoutPreset::NetworkThenIp,
        LayoutPreset::IpThenNetwork,
    ];
    
    static IP_ORDER_NAMES: &[&str] = &[
        "Local IP | Public IP",
        "Public IP | Local IP",
    ];
    
    static IP_ORDERS: &[IpOrder] = &[
        IpOrder::LocalThenPublic,
        IpOrder::PublicThenLocal,
    ];
    
    let current_layout_idx = LAYOUT_PRESETS
        .iter()
        .position(|preset| *preset == self.config.layout)
        .unwrap_or(0);
        
    let current_ip_order_idx = IP_ORDERS
        .iter()
        .position(|order| *order == self.config.ip_order)
        .unwrap_or(0);
    
    let advanced_content = widget::Column::new()
        .push(
            settings::section()
                .title("Layout")
                .add(widget::dropdown(
                    LAYOUT_NAMES,
                    Some(current_layout_idx),
                    |idx| Message::SelectLayout(LAYOUT_PRESETS[idx])
                ))
        )
        .push(
            settings::section()
                .title("IP Order")
                .add(widget::dropdown(
                    IP_ORDER_NAMES,
                    Some(current_ip_order_idx),
                    |idx| Message::SelectIpOrder(IP_ORDERS[idx])
                ))
        )
        .push(
            settings::section()
                .title("Accent Colors")
                .add(settings::item::builder("Network")
                    .toggler(self.config.network_accent, |_| Message::ToggleNetworkAccent))
                .add(settings::item::builder("VPN")
                    .toggler(self.config.vpn_accent, |_| Message::ToggleVpnAccent))
                .add(settings::item::builder("Public IP")
                    .toggler(self.config.public_ip_accent, |_| Message::TogglePublicIpAccent))
                .add(settings::item::builder("Local IP")
                    .toggler(self.config.local_ip_accent, |_| Message::ToggleLocalIpAccent))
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
                    .align_y(Alignment::Center)
                )
                .on_press(Message::ToggleAdvancedSection)
                .width(Length::Fill)
            )
            .push_maybe(if self.advanced_expanded {
                Some(advanced_content)
            } else {
                None
            })
            .spacing(spacing.space_s)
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
                if self.last_ip_refresh.elapsed() >= PUBLIC_IP_REFRESH_INTERVAL && !self.ip_fetch_in_flight() {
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
                        let vpn_active = is_vpn_active().await;
                        (old_ip, ip, vpn_active)
                    },
                    |(old_ip, new_ip, vpn_active)| {
                        cosmic::Action::App(Message::ProcessVpnAndIp {
                            old_ip,
                            new_ip,
                            vpn_active,
                        })
                    }
                );
            }
            Message::ProcessVpnAndIp { old_ip, new_ip: _, vpn_active } => {
                let vpn_state_changed = vpn_active != self.vpn_active;
                self.vpn_active = vpn_active;
                
                let should_refresh = (old_ip != self.local_display && old_ip != "Loading...") 
                    || vpn_state_changed;
                
                if vpn_state_changed {
                    let mut tasks = vec![
                        cosmic::Task::perform(fetch_network_info(), |info| {
                            cosmic::Action::App(Message::UpdateNetworkInfo(info))
                        })
                    ];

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
            parts.push(widget::text(network_text).class(class).into());
        }
        
        if self.config.show_vpn {
            let vpn_text = self.network_info.format_vpn();
            let class = if self.config.vpn_accent {
                cosmic::theme::Text::Accent
            } else {
                cosmic::theme::Text::Default
            };
            parts.push(widget::text(vpn_text).class(class).into());
        }
        
        if parts.is_empty() {
            None
        } else if parts.len() == 2 {
            Some(widget::row![
                parts.remove(0),
                widget::text("   "),
                parts.remove(0)
            ].into())
        } else {
            Some(parts.remove(0))
        }
    }
    
    fn build_ip_widget(&self) -> Option<Element<'_, Message>> {
        if !self.config.show_public_ip && !self.config.show_local_ip {
            return None;
        }
        
        let mut parts: Vec<Element<'_, Message>> = Vec::new();
        
        let show_local_first = self.config.ip_order == IpOrder::LocalThenPublic;
        
        if show_local_first && self.config.show_local_ip {
            let class = if self.config.local_ip_accent {
                cosmic::theme::Text::Accent
            } else {
                cosmic::theme::Text::Default
            };
            parts.push(widget::text(&self.local_display).class(class).into());
        }
        
        if self.config.show_public_ip {
            let class = if self.config.public_ip_accent {
                cosmic::theme::Text::Accent
            } else {
                cosmic::theme::Text::Default
            };
            parts.push(widget::text(&self.public_display).class(class).into());
        }
        
        if !show_local_first && self.config.show_local_ip {
            let class = if self.config.local_ip_accent {
                cosmic::theme::Text::Accent
            } else {
                cosmic::theme::Text::Default
            };
            parts.push(widget::text(&self.local_display).class(class).into());
        }
        
        if parts.is_empty() {
            None
        } else if parts.len() == 2 {
            Some(widget::row![
                parts.remove(0),
                widget::text("   "),
                parts.remove(0)
            ].into())
        } else {
            Some(parts.remove(0))
        }
    }
}

async fn run_ip_link_show() -> Result<String, Error> {
    let result = tokio::time::timeout(
        CMD_TIMEOUT,
        tokio::process::Command::new("ip")
            .args(["link", "show"])
            .kill_on_drop(true)
            .output()
    ).await;

    let output = match result {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => return Err(e.into()),
        Err(_) => return Err("Command timed out".into()),
    };

    if !output.status.success() {
        return Err("ip link show failed".into());
    }

    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Single source of truth for VPN tunnel enumeration (was two diverged copies:
/// `is_vpn_active` and `get_vpn_tunnels`, whose exclusion lists had already
/// drifted — one skipped `lo`, the other did not).
async fn list_vpn_tunnels() -> Vec<String> {
    let Ok(stdout) = run_ip_link_show().await else {
        return Vec::new();
    };

    parse_ip_link(&stdout)
        .into_iter()
        .filter(|e| !e.is_virtual() && e.is_tunnel_name() && e.is_up())
        .map(|e| e.name)
        .collect()
}

async fn is_vpn_active() -> bool {
    !list_vpn_tunnels().await.is_empty()
}

// FIXED: WiFi names (SSIDs) are NOT validated - they can contain any characters
async fn fetch_network_info() -> NetworkInfo {
    let mut info = NetworkInfo {
        wifi_networks: Vec::new(),
        ethernet_interfaces: Vec::new(),
        vpn_tunnels: Vec::new(),
        default_interface: None,
    };

    if let Ok(default_dev) = get_default_interface().await {
        if validate_device_name(&default_dev) {
            if let Ok(default_conn) = get_connection_name_for_device(&default_dev).await {
                info.default_interface = Some(default_conn);
            } else {
                info.default_interface = Some(default_dev);
            }
        }
    }

    // FIXED: Don't validate WiFi names (SSIDs) - they can have spaces, unicode, special chars
    if let Ok(wifi) = get_wifi_connection().await {
        if !wifi.is_empty() {
            info.wifi_networks.push(wifi);
        }
    }

    // FIXED (0.2): these are nmcli *connection names*, not device names. The stock
    // NetworkManager wired connection is literally `Wired connection 1`, whose space
    // failed the device-name validator and silently dropped it from the panel.
    // Connection names are display-only — never argv, never a path — so they take
    // no validation at all (ROADMAP §3: "nothing at all for display-only names").
    if let Ok(eths) = get_ethernet_interfaces().await {
        info.ethernet_interfaces = eths;
    }

    // These are real interface names from `ip link`, already validated by the
    // parser; re-checking at the sink is cheap and follows validate-at-the-sink.
    if let Ok(vpns) = get_vpn_tunnels().await {
        info.vpn_tunnels = vpns.into_iter()
            .filter(|v| validate_device_name(v))
            .collect();
    }

    info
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
    match get_default_interface_ip().await {
        Ok(ip) => ip,
        Err(_) => "No Network".to_string(),
    }
}

async fn get_default_interface() -> Result<String, Error> {
    let result = tokio::time::timeout(
        CMD_TIMEOUT,
        tokio::process::Command::new("ip")
            .args(["route", "show", "default"])
            .kill_on_drop(true)
            .output()
    ).await;
    
    let output = match result {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => return Err(e.into()),
        Err(_) => return Err("Command timed out".into()),
    };
    
    if !output.status.success() {
        return Err("ip route command failed".into());
    }
    
    let stdout = String::from_utf8_lossy(&output.stdout);
    
    for line in stdout.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        for (i, part) in parts.iter().enumerate() {
            if *part == "dev" && i + 1 < parts.len() {
                let iface = parts[i + 1].to_string();
                if validate_device_name(&iface) {
                    return Ok(iface);
                } else {
                    return Err("Invalid interface name".into());
                }
            }
        }
    }
    
    Err("No default interface found".into())
}

async fn get_connection_name_for_device(device: &str) -> Result<String, Error> {
    if !validate_device_name(device) {
        return Err("Invalid device name".into());
    }
    
    let result = tokio::time::timeout(
        CMD_TIMEOUT,
        tokio::process::Command::new("nmcli")
            .args(["-t", "-f", "NAME,DEVICE", "connection", "show", "--active"])
            .kill_on_drop(true)
            .output()
    ).await;
    
    let output = match result {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => return Err(e.into()),
        Err(_) => return Err("Command timed out".into()),
    };
    
    if !output.status.success() {
        return Err("nmcli failed".into());
    }
    
    let stdout = String::from_utf8_lossy(&output.stdout);
    
    for line in stdout.lines() {
        let parts: Vec<&str> = line.split(':').collect();
        if parts.len() >= 2 && parts[1] == device {
            return Ok(parts[0].to_string());
        }
    }
    
    Err("No connection found for device".into())
}

async fn get_wifi_connection() -> Result<String, Error> {
    let result = tokio::time::timeout(
        CMD_TIMEOUT,
        tokio::process::Command::new("nmcli")
            .args(["-t", "-f", "NAME,TYPE,DEVICE", "connection", "show", "--active"])
            .kill_on_drop(true)
            .output()
    ).await;
    
    let output = match result {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => return Err(e.into()),
        Err(_) => return Err("Command timed out".into()),
    };
    
    if !output.status.success() {
        return Err("nmcli connection show failed".into());
    }
    
    let stdout = String::from_utf8_lossy(&output.stdout);
    
    for line in stdout.lines() {
        let parts: Vec<&str> = line.split(':').collect();
        if parts.len() >= 3 {
            let conn_name = parts[0];
            let conn_type = parts[1];
            let device = parts[2];
            
            if conn_type == "802-11-wireless" || conn_type == "wifi" {
                if validate_device_name(device) {
                    if let Ok(ssid) = get_wifi_ssid(device).await {
                        return Ok(ssid);
                    }
                }
                return Ok(conn_name.to_string());
            }
        }
    }
    
    Err("No WiFi connection found".into())
}

async fn get_wifi_ssid(device: &str) -> Result<String, Error> {
    if !validate_device_name(device) {
        return Err("Invalid device name".into());
    }
    
    let result = tokio::time::timeout(
        CMD_TIMEOUT,
        tokio::process::Command::new("nmcli")
            .args(["-t", "-f", "ACTIVE,SSID", "dev", "wifi", "list", "ifname", device])
            .kill_on_drop(true)
            .output()
    ).await;
    
    let output = match result {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => return Err(e.into()),
        Err(_) => return Err("Command timed out".into()),
    };
    
    if !output.status.success() {
        return Err("nmcli wifi list failed".into());
    }
    
    let stdout = String::from_utf8_lossy(&output.stdout);
    
    for line in stdout.lines() {
        if line.starts_with("yes:") {
            let ssid = &line[4..];
            if !ssid.is_empty() {
                return Ok(ssid.to_string());
            }
        }
    }
    
    Err("No active WiFi SSID found".into())
}

async fn get_ethernet_interfaces() -> Result<Vec<String>, Error> {
    let result = tokio::time::timeout(
        CMD_TIMEOUT,
        tokio::process::Command::new("nmcli")
            .args(["-t", "-f", "NAME,TYPE", "connection", "show", "--active"])
            .kill_on_drop(true)
            .output()
    ).await;
    
    let output = match result {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => return Err(e.into()),
        Err(_) => return Err("Command timed out".into()),
    };
    
    if !output.status.success() {
        return Err("nmcli connection show failed".into());
    }
    
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut connections = Vec::new();
    
    for line in stdout.lines() {
        let parts: Vec<&str> = line.split(':').collect();
        if parts.len() >= 2 {
            let conn_name = parts[0];
            let conn_type = parts[1];
            
            if conn_type == "ethernet" || conn_type == "802-3-ethernet" {
                connections.push(conn_name.to_string());
            }
        }
    }
    
    Ok(connections)
}

async fn get_vpn_tunnels() -> Result<Vec<String>, Error> {
    Ok(list_vpn_tunnels().await)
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

async fn get_default_interface_ip() -> Result<String, Box<dyn std::error::Error>> {
    let result = tokio::time::timeout(
        CMD_TIMEOUT,
        tokio::process::Command::new("ip")
            .args(["route", "show", "default"])
            .kill_on_drop(true)
            .output()
    ).await;
    
    let output = match result {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => return Err(e.into()),
        Err(_) => return Err("Command timed out".into()),
    };
    
    if !output.status.success() {
        return Err("ip route command failed".into());
    }
    
    let stdout = String::from_utf8_lossy(&output.stdout);
    
    let parts: Vec<&str> = stdout.split_whitespace().collect();
    let mut dev_index = None;
    let mut src_ip = None;
    
    for (i, part) in parts.iter().enumerate() {
        if *part == "dev" && i + 1 < parts.len() {
            dev_index = Some(i + 1);
        }
        if *part == "src" && i + 1 < parts.len() {
            src_ip = Some(parts[i + 1]);
        }
    }
    
    if let Some(ip) = src_ip {
        return Ok(ip.to_string());
    }
    
    if let Some(idx) = dev_index {
        let interface = parts[idx];
        
        if !validate_device_name(interface) {
            return Err("Invalid interface name".into());
        }
        
        let result = tokio::time::timeout(
            CMD_TIMEOUT,
            tokio::process::Command::new("ip")
                .args(["-4", "addr", "show", interface])
                .kill_on_drop(true)
                .output()
        ).await;
        
        let output = match result {
            Ok(Ok(o)) => o,
            Ok(Err(e)) => return Err(e.into()),
            Err(_) => return Err("Command timed out".into()),
        };
        
        let stdout = String::from_utf8_lossy(&output.stdout);
        
        for line in stdout.lines() {
            if line.trim().starts_with("inet ") {
                let parts: Vec<&str> = line.trim().split_whitespace().collect();
                if parts.len() >= 2 {
                    let ip_with_mask = parts[1];
                    if let Some(ip) = ip_with_mask.split('/').next() {
                        return Ok(ip.to_string());
                    }
                }
            }
        }
    }
    
    Err("Could not determine default interface IP".into())
}

fn main() -> cosmic::iced::Result {
    cosmic::applet::run::<Window>(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- parse_ip_link ----------------------------------------------------
    //
    // Fixtures are real `ip link show` output, captured on Pop!_OS 24.04.

    const LO: &str = "1: lo: <LOOPBACK,UP,LOWER_UP> mtu 65536 qdisc noqueue state UNKNOWN mode DEFAULT group default qlen 1000\n    link/loopback 00:00:00:00:00:00 brd 00:00:00:00:00:00";
    const ETH_UP: &str = "2: enp1s0: <BROADCAST,MULTICAST,UP,LOWER_UP> mtu 1500 qdisc fq_codel state UP mode DEFAULT group default qlen 1000\n    link/ether 52:54:00:d4:3f:4d brd ff:ff:ff:ff:ff:ff";
    // A physically unplugged NIC: has the UP flag AND LOWER_UP, but NO-CARRIER
    // and state DOWN. The old `contains("UP")` test called this up.
    const ETH_NO_CARRIER: &str = "3: enp2s0: <NO-CARRIER,BROADCAST,MULTICAST,UP> mtu 1500 qdisc fq_codel state DOWN mode DEFAULT group default qlen 1000\n    link/ether aa:bb:cc:dd:ee:ff brd ff:ff:ff:ff:ff:ff";
    // WireGuard up: state is UNKNOWN (not UP), which is normal for wg.
    const WG_UP: &str = "5: wg0: <POINTOPOINT,NOARP,UP,LOWER_UP> mtu 1420 qdisc noqueue state UNKNOWN mode DEFAULT group default qlen 1000\n    link/none";
    // WireGuard down: no UP flag at all.
    const WG_DOWN: &str = "5: wg0: <POINTOPOINT,NOARP> mtu 1420 qdisc noqueue state DOWN mode DEFAULT group default qlen 1000\n    link/none";

    #[test]
    fn parses_name_and_flags_from_header_lines() {
        let entries = parse_ip_link(ETH_UP);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "enp1s0");
        assert_eq!(
            entries[0].flags,
            vec!["BROADCAST", "MULTICAST", "UP", "LOWER_UP"]
        );
    }

    #[test]
    fn ignores_indented_detail_lines() {
        // The `link/ether ...` line must not be mistaken for an interface.
        let entries = parse_ip_link(ETH_UP);
        assert_eq!(entries.len(), 1);
        assert!(entries.iter().all(|e| e.name == "enp1s0"));
    }

    #[test]
    fn parses_multiple_interfaces() {
        let combined = format!("{}\n{}\n", LO, ETH_UP);
        let entries = parse_ip_link(&combined);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name, "lo");
        assert_eq!(entries[1].name, "enp1s0");
    }

    #[test]
    fn empty_input_yields_no_entries() {
        assert!(parse_ip_link("").is_empty());
    }

    #[test]
    fn skips_header_without_flags() {
        assert!(parse_ip_link("1: weird: no angle brackets here").is_empty());
    }

    // ---- is_up (the 0.1 regression) ---------------------------------------

    #[test]
    fn up_interface_with_carrier_is_up() {
        let e = &parse_ip_link(ETH_UP)[0];
        assert!(e.is_up());
    }

    #[test]
    fn disconnected_interface_is_not_up() {
        // The headline 0.1 bug: `<...,UP>` with NO-CARRIER / state DOWN must NOT
        // read as up, or an unplugged NIC shows as an active VPN.
        let e = &parse_ip_link(ETH_NO_CARRIER)[0];
        assert!(!e.is_up());
    }

    #[test]
    fn wireguard_up_is_up_despite_state_unknown() {
        // The reason we cannot key on `state UP`: a live wg interface reports
        // state UNKNOWN. It must still be treated as up.
        let e = &parse_ip_link(WG_UP)[0];
        assert!(e.is_up());
    }

    #[test]
    fn wireguard_down_is_not_up() {
        let e = &parse_ip_link(WG_DOWN)[0];
        assert!(!e.is_up());
    }

    // ---- virtual / tunnel classification ----------------------------------

    #[test]
    fn classifies_virtual_interfaces() {
        for name in ["docker0", "veth1234", "br-abc", "virbr0", "vnet3", "lo"] {
            let src = format!("9: {name}: <BROADCAST,UP,LOWER_UP> mtu 1500 state UP");
            let e = &parse_ip_link(&src)[0];
            assert!(e.is_virtual(), "{name} should be virtual");
        }
    }

    #[test]
    fn classifies_tunnel_names() {
        for name in ["wg0", "tun0", "tap7"] {
            let src = format!("9: {name}: <POINTOPOINT,NOARP,UP,LOWER_UP> mtu 1420 state UNKNOWN");
            let e = &parse_ip_link(&src)[0];
            assert!(e.is_tunnel_name(), "{name} should be a tunnel");
        }
    }

    #[test]
    fn ethernet_is_not_a_tunnel() {
        let e = &parse_ip_link(ETH_UP)[0];
        assert!(!e.is_tunnel_name());
        assert!(!e.is_virtual());
    }

    // ---- validate_device_name ---------------------------------------------

    #[test]
    fn accepts_real_device_names() {
        for name in ["enp1s0", "wlan0", "wg0", "tun0", "eth0.100", "br-1a2b"] {
            assert!(validate_device_name(name), "{name} should be valid");
        }
    }

    #[test]
    fn rejects_connection_names_with_spaces() {
        // 0.2: `Wired connection 1` is an nmcli *connection name* and must NOT be
        // put through this validator — that is what dropped it from the panel.
        // Kept here to document why the two purposes need two functions.
        assert!(!validate_device_name("Wired connection 1"));
    }

    #[test]
    fn rejects_empty_and_overlong() {
        assert!(!validate_device_name(""));
        assert!(!validate_device_name(&"a".repeat(64)));
    }

    #[test]
    fn rejects_path_traversal_and_shell_metacharacters() {
        for name in ["../etc/shadow", "a/b", "a\\b", "wg0;rm -rf ~", "wg0$(id)", "wg0`id`", "wg0|x"] {
            assert!(!validate_device_name(name), "{name} must be rejected");
        }
    }

    #[test]
    fn rejects_dotdot_even_though_single_dots_are_allowed() {
        // `.` is admitted for VLAN names, but `..` must never pass — it is the
        // only traversal primitive that survives the no-slash rule.
        for name in ["..", "a..b", "wg0..", "..wg0", "..."] {
            assert!(!validate_device_name(name), "{name} must be rejected");
        }
        // And the legitimate VLAN case still works.
        assert!(validate_device_name("eth0.100"));
    }

    #[test]
    fn rejects_non_ascii_alphanumerics() {
        // ROADMAP §3 rule 3: `is_alphanumeric()` is Unicode-aware and would
        // accept these; a boundary check must be ASCII-only.
        for name in ["café", "²", "wg٠", "ü0"] {
            assert!(!validate_device_name(name), "{name} must be rejected");
        }
    }

    // ---- end-to-end filtering (mirrors list_vpn_tunnels) ------------------

    fn tunnel_names(stdout: &str) -> Vec<String> {
        parse_ip_link(stdout)
            .into_iter()
            .filter(|e| !e.is_virtual() && e.is_tunnel_name() && e.is_up())
            .map(|e| e.name)
            .collect()
    }

    #[test]
    fn only_live_tunnels_survive_filtering() {
        let stdout = format!("{LO}\n{ETH_UP}\n{ETH_NO_CARRIER}\n{WG_UP}\n");
        assert_eq!(tunnel_names(&stdout), vec!["wg0"]);
    }

    #[test]
    fn down_tunnel_is_excluded() {
        let stdout = format!("{ETH_UP}\n{WG_DOWN}\n");
        assert!(tunnel_names(&stdout).is_empty());
    }

    #[test]
    fn loopback_is_never_a_tunnel() {
        assert!(tunnel_names(LO).is_empty());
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
        // Regression for 0.2: a stock wired connection must render, not vanish.
        let info = NetworkInfo {
            wifi_networks: vec![],
            ethernet_interfaces: vec!["Wired connection 1".to_string()],
            vpn_tunnels: vec![],
            default_interface: Some("Wired connection 1".to_string()),
        };
        assert!(!info.is_offline());
        assert_eq!(info.format_networks(), "Wired connection 1");
    }
}
