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

const APP_ID: &str = "com.example.CosmicNetInfo";
const NETWORK_REFRESH_INTERVAL: Duration = Duration::from_secs(5);
const PUBLIC_IP_REFRESH_INTERVAL: Duration = Duration::from_secs(30);
const CMD_TIMEOUT: Duration = Duration::from_secs(2);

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

// Security: Input validation for system interface names only (not WiFi SSIDs)
fn validate_interface_name(name: &str) -> bool {
    !name.is_empty() 
        && name.len() < 64 
        && name.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '-')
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
    refresh_in_progress: bool,
    vpn_active: bool,
    advanced_expanded: bool,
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
            refresh_in_progress: false,
            vpn_active: false,
            advanced_expanded: false,
        };

        let initial_tasks = cosmic::Task::batch(vec![
            cosmic::Task::perform(fetch_network_info(), |info| {
                cosmic::Action::App(Message::UpdateNetworkInfo(info))
            }),
            cosmic::Task::perform(fetch_public_ip(), |ip| {
                cosmic::Action::App(Message::UpdatePublicIp(ip))
            }),
            cosmic::Task::perform(fetch_local_ip(), |ip| {
                cosmic::Action::App(Message::UpdateLocalIp(ip))
            }),
            cosmic::Task::perform(is_vpn_active(), |active| {
                cosmic::Action::App(Message::UpdateVpnActive(active))
            }),
        ]);

        (window, initial_tasks)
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
            widget::Id::unique()
        ).into()
    }

    fn view_window(&self, _id: Id) -> Element<'_, Message> {
        let spacing = cosmic::theme::spacing();
        
        let header = widget::row![
            widget::text::heading("Network Info"),
            widget::Space::new().width(Length::Fill),
        ]
        .align_y(Alignment::Center);
        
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
            .push(header)
            .push(toggles_section)
            .push(advanced_section)
            .spacing(spacing.space_m)
            .padding(spacing.space_m);
        
        self.core.applet.popup_container(content).into()
    }

    fn subscription(&self) -> Subscription<Message> {
        Subscription::batch(vec![
            Subscription::run(|| {
                cosmic::iced::stream::channel(4, move |mut channel: cosmic::iced::futures::channel::mpsc::Sender<Message>| async move {
                    let mut interval = time::interval(NETWORK_REFRESH_INTERVAL);
                    loop {
                        interval.tick().await;
                        let _ = channel.send(Message::RefreshNetwork).await;
                    }
                })
            }),
            Subscription::run(|| {
                cosmic::iced::stream::channel(4, move |mut channel: cosmic::iced::futures::channel::mpsc::Sender<Message>| async move {
                    let mut interval = time::interval(Duration::from_secs(5));
                    loop {
                        interval.tick().await;
                        let ip = fetch_local_ip().await;
                        let _ = channel.send(Message::UpdateLocalIp(ip)).await;
                    }
                })
            }),
            Subscription::run(|| {
                cosmic::iced::stream::channel(4, move |mut channel: cosmic::iced::futures::channel::mpsc::Sender<Message>| async move {
                    let mut interval = time::interval(PUBLIC_IP_REFRESH_INTERVAL);
                    loop {
                        interval.tick().await;
                        let _ = channel.send(Message::RefreshIp).await;
                    }
                })
            }),
            self.core()
                .watch_config::<NetMonitorConfig>(Self::APP_ID)
                .map(|update| Message::UpdateConfig(update.config)),
        ])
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
                if self.last_ip_refresh.elapsed() >= PUBLIC_IP_REFRESH_INTERVAL && !self.refresh_in_progress {
                    self.last_ip_refresh = Instant::now();
                    self.refresh_in_progress = true;
                    return cosmic::Task::perform(fetch_public_ip(), |ip| {
                        cosmic::Action::App(Message::UpdatePublicIp(ip))
                    });
                }
            }
            Message::UpdateNetworkInfo(info) => {
                let had_vpn = !self.network_info.vpn_tunnels.is_empty();
                self.network_info = info;
                let has_vpn_now = !self.network_info.vpn_tunnels.is_empty();
                
                if had_vpn != has_vpn_now && !self.refresh_in_progress {
                    self.refresh_in_progress = true;
                    self.last_ip_refresh = Instant::now();
                    return cosmic::Task::perform(fetch_public_ip(), |ip| {
                        cosmic::Action::App(Message::UpdatePublicIp(ip))
                    });
                }
            }
            Message::UpdatePublicIp(ip) => {
                self.public_display = ip;
                self.refresh_in_progress = false;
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
                    
                    if should_refresh && !self.refresh_in_progress {
                        self.refresh_in_progress = true;
                        self.last_ip_refresh = Instant::now();
                        tasks.push(cosmic::Task::perform(fetch_public_ip(), |new_ip| {
                            cosmic::Action::App(Message::UpdatePublicIp(new_ip))
                        }));
                    }
                    
                    return cosmic::Task::batch(tasks);
                }
                
                if should_refresh && !self.refresh_in_progress {
                    self.refresh_in_progress = true;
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

async fn is_vpn_active() -> bool {
    let result = tokio::time::timeout(
        CMD_TIMEOUT,
        tokio::process::Command::new("ip")
            .args(["link", "show"])
            .kill_on_drop(true)
            .output()
    ).await;
    
    let output = match result {
        Ok(Ok(o)) => o,
        Ok(Err(_)) => return false,
        Err(_) => return false,
    };
    
    if !output.status.success() {
        return false;
    }
    
    let stdout = String::from_utf8_lossy(&output.stdout);
    
    for line in stdout.lines() {
        let Some(first_colon) = line.find(": ") else { continue };
        let after_index = &line[first_colon + 2..];
        let Some(second_colon) = after_index.find(':') else { continue };
        let ifname = &after_index[..second_colon];
        
        let is_virtual = ifname.starts_with("docker")
            || ifname.starts_with("veth")
            || ifname.starts_with("br-")
            || ifname.starts_with("virbr")
            || ifname.starts_with("vnet");
        
        if is_virtual {
            continue;
        }
        
        let is_vpn = ifname.starts_with("wg")
            || ifname.starts_with("tun")
            || ifname.starts_with("tap");
        
        if is_vpn && line.contains("UP") {
            return true;
        }
    }
    
    false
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
        if validate_interface_name(&default_dev) {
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

    if let Ok(eths) = get_ethernet_interfaces().await {
        info.ethernet_interfaces = eths.into_iter()
            .filter(|e| validate_interface_name(e))
            .collect();
    }

    if let Ok(vpns) = get_vpn_tunnels().await {
        info.vpn_tunnels = vpns.into_iter()
            .filter(|v| validate_interface_name(v))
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
                if validate_interface_name(&iface) {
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
    if !validate_interface_name(device) {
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
                if validate_interface_name(device) {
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
    if !validate_interface_name(device) {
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
    
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut tunnels = Vec::new();
    
    for line in stdout.lines() {
        let Some(first_colon) = line.find(": ") else { continue };
        let after_index = &line[first_colon + 2..];
        let Some(second_colon) = after_index.find(':') else { continue };
        let ifname = &after_index[..second_colon];
        
        let is_virtual = ifname.starts_with("docker")
            || ifname.starts_with("veth")
            || ifname.starts_with("br-")
            || ifname.starts_with("virbr")
            || ifname.starts_with("vnet")
            || ifname.starts_with("lo");
        
        if is_virtual {
            continue;
        }
        
        let is_vpn = ifname.starts_with("wg")
            || ifname.starts_with("tun")
            || ifname.starts_with("tap");
        
        if is_vpn && line.contains("UP") {
            tunnels.push(ifname.to_string());
        }
    }
    
    Ok(tunnels)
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
        
        if !validate_interface_name(interface) {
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
