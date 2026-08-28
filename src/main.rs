use cosmic::app::Core;
use cosmic::cosmic_config::{self, cosmic_config_derive::CosmicConfigEntry, CosmicConfigEntry};
use cosmic::iced::platform_specific::shell::commands::popup::{destroy_popup, get_popup};
use cosmic::iced::{window::Id, Alignment, Limits, Subscription};
use cosmic::iced::futures::SinkExt;
use cosmic::prelude::*;
use cosmic::widget;
use serde::{Deserialize, Serialize};
use std::net::IpAddr;
use std::time::{Duration, Instant};
use tokio::time;

const APP_ID: &str = "com.example.CosmicNetMonitor";
const NETWORK_REFRESH_INTERVAL: Duration = Duration::from_secs(5);
const PUBLIC_IP_REFRESH_INTERVAL: Duration = Duration::from_secs(30);
const REFRESH_COOLDOWN: Duration = Duration::from_secs(5);

type Error = Box<dyn std::error::Error + Send + Sync>;

// ============== Configuration ==============

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DisplayMode {
    NetworkIp,
    IpNetwork,
    NetworkOnly,
    IpOnly,
}

impl Default for DisplayMode {
    fn default() -> Self {
        DisplayMode::NetworkIp
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum IpDisplayMode {
    PublicLocal,
    LocalPublic,
    PublicOnly,
    LocalOnly,
}

impl Default for IpDisplayMode {
    fn default() -> Self {
        IpDisplayMode::PublicLocal
    }
}

impl IpDisplayMode {
    pub fn shows_public(&self) -> bool {
        matches!(self, IpDisplayMode::PublicLocal | IpDisplayMode::LocalPublic | IpDisplayMode::PublicOnly)
    }
    
    pub fn shows_local(&self) -> bool {
        matches!(self, IpDisplayMode::PublicLocal | IpDisplayMode::LocalPublic | IpDisplayMode::LocalOnly)
    }
    
    pub fn public_first(&self) -> bool {
        matches!(self, IpDisplayMode::PublicLocal)
    }
}

#[derive(Debug, Clone, CosmicConfigEntry, PartialEq)]
#[version = 1]
pub struct NetMonitorConfig {
    // Main display mode
    pub display_mode: DisplayMode,
    // IP display mode (when showing IP section)
    pub ip_display_mode: IpDisplayMode,
    // Accent colors
    pub network_accent: bool,
    pub vpn_accent: bool,
    pub public_ip_accent: bool,
    pub local_ip_accent: bool,
}

impl Default for NetMonitorConfig {
    fn default() -> Self {
        Self {
            display_mode: DisplayMode::default(),
            ip_display_mode: IpDisplayMode::default(),
            network_accent: true,
            vpn_accent: true,
            public_ip_accent: true,
            local_ip_accent: true,
        }
    }
}

// ============== Data Structures ==============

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
        let show_braces = total_connections > 1;
        
        let wifi_part = self.wifi_networks.iter().map(|wifi| {
            if show_braces && Some(wifi.as_str()) == self.default_interface.as_deref() {
                format!("{{{}}}", wifi)
            } else {
                wifi.clone()
            }
        }).collect::<Vec<_>>().join(" ");
        
        let eth_part = self.ethernet_interfaces.iter().map(|eth| {
            if show_braces && Some(eth.as_str()) == self.default_interface.as_deref() {
                format!("{{{}}}", eth)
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

// ============== Application State ==============

pub struct Window {
    core: Core,
    popup: Option<Id>,
    config: NetMonitorConfig,
    
    // Network state
    network_info: NetworkInfo,
    last_network_refresh: Instant,
    
    // IP state
    public_display: String,
    local_display: String,
    last_ip_refresh: Instant,
    refresh_in_progress: bool,
}

#[derive(Debug, Clone)]
pub enum Message {
    // Popup
    TogglePopup,
    PopupClosed(Id),
    
    // Config
    CycleDisplayMode,
    CycleIpDisplayMode,
    ToggleNetworkColor,
    ToggleVpnColor,
    TogglePublicIpColor,
    ToggleLocalIpColor,
    UpdateConfig(NetMonitorConfig),
    
    // Data updates
    RefreshNetwork,
    RefreshIp,
    UpdateNetworkInfo(NetworkInfo),
    UpdatePublicIp(String),
    UpdateLocalIp(String),
}

// ============== COSMIC Application Implementation ==============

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
        let config = cosmic_config::Config::new(Self::APP_ID, NetMonitorConfig::VERSION)
            .map(|context| match NetMonitorConfig::get_entry(&context) {
                Ok(config) => config,
                Err((_errors, config)) => config,
            })
            .unwrap_or_default();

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
        };

        // Initial data fetch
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
        ]);

        (window, initial_tasks)
    }

    fn on_close_requested(&self, id: Id) -> Option<Message> {
        Some(Message::PopupClosed(id))
    }

    // ============== Main View (Panel) ==============
    
    fn view(&self) -> Element<'_, Message> {
        let network_widget = self.build_network_widget();
        let ip_widget = self.build_ip_widget();
        
        let separator = widget::text("  |  ").class(cosmic::theme::Text::Default);
        
        let content: Element<_> = match self.config.display_mode {
            DisplayMode::NetworkIp => {
                widget::row![network_widget, separator, ip_widget].into()
            },
            DisplayMode::IpNetwork => {
                widget::row![ip_widget, separator, network_widget].into()
            },
            DisplayMode::NetworkOnly => network_widget,
            DisplayMode::IpOnly => ip_widget,
        };
        
        widget::autosize::autosize(
            widget::mouse_area(content).on_press(Message::TogglePopup),
            widget::Id::unique()
        ).into()
    }

    // ============== Popup View ==============
    
    fn view_window(&self, _id: Id) -> Element<'_, Message> {
        let main_display_text = match self.config.display_mode {
            DisplayMode::NetworkIp => "Network | IP",
            DisplayMode::IpNetwork => "IP | Network",
            DisplayMode::NetworkOnly => "Network Only",
            DisplayMode::IpOnly => "IP Only",
        };

        let display_row = widget::settings::item(
            "Main Display:",
            widget::button::standard(main_display_text)
                .on_press(Message::CycleDisplayMode),
        );

        let ip_display_text = match self.config.ip_display_mode {
            IpDisplayMode::PublicLocal => "Public | Local",
            IpDisplayMode::LocalPublic => "Local | Public",
            IpDisplayMode::PublicOnly => "Public Only",
            IpDisplayMode::LocalOnly => "Local Only",
        };

        let ip_display_row = widget::settings::item(
            "IP Display:",
            widget::button::standard(ip_display_text)
                .on_press(Message::CycleIpDisplayMode),
        );

        // Color settings
        let network_color_text = if self.config.network_accent {
            "Networks: Accent"
        } else {
            "Networks: Default"
        };
        let network_color_button = widget::button::custom(
            widget::text(network_color_text).class(
                if self.config.network_accent { cosmic::theme::Text::Accent } else { cosmic::theme::Text::Default }
            )
        ).on_press(Message::ToggleNetworkColor);

        let vpn_color_text = if self.config.vpn_accent {
            "VPN: Accent"
        } else {
            "VPN: Default"
        };
        let vpn_color_button = widget::button::custom(
            widget::text(vpn_color_text).class(
                if self.config.vpn_accent { cosmic::theme::Text::Accent } else { cosmic::theme::Text::Default }
            )
        ).on_press(Message::ToggleVpnColor);

        let public_color_text = if self.config.public_ip_accent {
            "Public IP: Accent"
        } else {
            "Public IP: Default"
        };
        let public_color_button = widget::button::custom(
            widget::text(public_color_text).class(
                if self.config.public_ip_accent { cosmic::theme::Text::Accent } else { cosmic::theme::Text::Default }
            )
        ).on_press(Message::TogglePublicIpColor);

        let local_color_text = if self.config.local_ip_accent {
            "Local IP: Accent"
        } else {
            "Local IP: Default"
        };
        let local_color_button = widget::button::custom(
            widget::text(local_color_text).class(
                if self.config.local_ip_accent { cosmic::theme::Text::Accent } else { cosmic::theme::Text::Default }
            )
        ).on_press(Message::ToggleLocalIpColor);

        // Status section
        let wifi_str = if self.network_info.wifi_networks.is_empty() {
            "None".to_string()
        } else {
            self.network_info.wifi_networks.join(", ")
        };
        
        let eth_str = if self.network_info.ethernet_interfaces.is_empty() {
            "None".to_string()
        } else {
            self.network_info.ethernet_interfaces.join(", ")
        };
        
        let vpn_str = if self.network_info.vpn_tunnels.is_empty() {
            "None".to_string()
        } else {
            self.network_info.vpn_tunnels.join(", ")
        };

        let status_text = format!(
            "WiFi: {}\nEthernet: {}\nVPN: {}\nDefault: {:?}\n\nPublic IP: {}\nLocal IP: {}",
            wifi_str,
            eth_str,
            vpn_str,
            self.network_info.default_interface.as_deref().unwrap_or("None"),
            self.public_display,
            self.local_display
        );

        let content = widget::column![
            widget::text("Network Monitor Settings").size(16).font(cosmic::font::bold()),
            widget::divider::horizontal::default(),
            display_row,
            ip_display_row,
            widget::divider::horizontal::default(),
            widget::text("Colors:").size(12),
            widget::row![network_color_button, vpn_color_button].spacing(18),
            widget::row![public_color_button, local_color_button].spacing(18),
            widget::divider::horizontal::default(),
            widget::text("Current Status:").size(12).font(cosmic::font::bold()),
            widget::text(status_text).size(11),
        ]
        .spacing(12)
        .padding(20);

        self.core.applet.popup_container(content).into()
    }

    // ============== Subscriptions ==============
    
    fn subscription(&self) -> Subscription<Message> {
        Subscription::batch(vec![
            // Network refresh every 5 seconds
            Subscription::run(|| {
                cosmic::iced::stream::channel(4, move |mut channel: cosmic::iced::futures::channel::mpsc::Sender<Message>| async move {
                    let mut interval = time::interval(NETWORK_REFRESH_INTERVAL);
                    loop {
                        interval.tick().await;
                        let _ = channel.send(Message::RefreshNetwork).await;
                    }
                })
            }),
            // Public IP refresh every 30 seconds
            Subscription::run(|| {
                cosmic::iced::stream::channel(4, move |mut channel: cosmic::iced::futures::channel::mpsc::Sender<Message>| async move {
                    let mut interval = time::interval(PUBLIC_IP_REFRESH_INTERVAL);
                    loop {
                        interval.tick().await;
                        let _ = channel.send(Message::RefreshIp).await;
                    }
                })
            }),
            // Config watcher
            self.core()
                .watch_config::<NetMonitorConfig>(Self::APP_ID)
                .map(|update| Message::UpdateConfig(update.config)),
        ])
    }

    // ============== Update Logic ==============
    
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
                        .max_width(450.0)
                        .min_width(350.0)
                        .min_height(250.0)
                        .max_height(500.0);
                    get_popup(popup_settings)
                };
            }
            Message::PopupClosed(id) => {
                if self.popup.as_ref() == Some(&id) {
                    self.popup = None;
                }
            }
            Message::CycleDisplayMode => {
                self.config.display_mode = match self.config.display_mode {
                    DisplayMode::NetworkIp => DisplayMode::IpNetwork,
                    DisplayMode::IpNetwork => DisplayMode::NetworkOnly,
                    DisplayMode::NetworkOnly => DisplayMode::IpOnly,
                    DisplayMode::IpOnly => DisplayMode::NetworkIp,
                };
                self.save_config();
            }
            Message::CycleIpDisplayMode => {
                self.config.ip_display_mode = match self.config.ip_display_mode {
                    IpDisplayMode::PublicLocal => IpDisplayMode::LocalPublic,
                    IpDisplayMode::LocalPublic => IpDisplayMode::PublicOnly,
                    IpDisplayMode::PublicOnly => IpDisplayMode::LocalOnly,
                    IpDisplayMode::LocalOnly => IpDisplayMode::PublicLocal,
                };
                self.save_config();
            }
            Message::ToggleNetworkColor => {
                self.config.network_accent = !self.config.network_accent;
                self.save_config();
            }
            Message::ToggleVpnColor => {
                self.config.vpn_accent = !self.config.vpn_accent;
                self.save_config();
            }
            Message::TogglePublicIpColor => {
                self.config.public_ip_accent = !self.config.public_ip_accent;
                self.save_config();
            }
            Message::ToggleLocalIpColor => {
                self.config.local_ip_accent = !self.config.local_ip_accent;
                self.save_config();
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
                    return cosmic::Task::batch(vec![
                        cosmic::Task::perform(fetch_public_ip(), |ip| {
                            cosmic::Action::App(Message::UpdatePublicIp(ip))
                        }),
                        cosmic::Task::perform(fetch_local_ip(), |ip| {
                            cosmic::Action::App(Message::UpdateLocalIp(ip))
                        }),
                    ]);
                }
            }
            Message::UpdateNetworkInfo(info) => {
                self.network_info = info;
            }
            Message::UpdatePublicIp(ip) => {
                self.public_display = ip;
                self.refresh_in_progress = false;
            }
            Message::UpdateLocalIp(ip) => {
                self.local_display = ip;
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

// ============== Helper Methods ==============

impl Window {
    fn save_config(&self) {
        if let Ok(context) = cosmic_config::Config::new(APP_ID, NetMonitorConfig::VERSION) {
            let _ = self.config.write_entry(&context);
        }
    }
    
    fn build_network_widget(&self) -> Element<'_, Message> {
        let network_text_str = self.network_info.format_networks();
        let vpn_text_str = self.network_info.format_vpn();
        
        let network_class = if self.config.network_accent {
            cosmic::theme::Text::Accent
        } else {
            cosmic::theme::Text::Default
        };
        
        let vpn_class = if self.config.vpn_accent {
            cosmic::theme::Text::Accent
        } else {
            cosmic::theme::Text::Default
        };
        
        widget::row![
            widget::text(network_text_str).class(network_class),
            widget::text("  "),
            widget::text(vpn_text_str).class(vpn_class),
        ].into()
    }
    
    fn build_ip_widget(&self) -> Element<'_, Message> {
        let public = self.public_display.clone();
        let local = self.local_display.clone();
        
        let public_class = if self.config.public_ip_accent {
            cosmic::theme::Text::Accent
        } else {
            cosmic::theme::Text::Default
        };
        
        let local_class = if self.config.local_ip_accent {
            cosmic::theme::Text::Accent
        } else {
            cosmic::theme::Text::Default
        };
        
        let public_text = widget::text(public).class(public_class);
        let separator = widget::text(" | ").class(cosmic::theme::Text::Default);
        let local_text = widget::text(local).class(local_class);
        
        match self.config.ip_display_mode {
            IpDisplayMode::PublicLocal => widget::row![public_text, separator, local_text].into(),
            IpDisplayMode::LocalPublic => widget::row![local_text, separator, public_text].into(),
            IpDisplayMode::PublicOnly => public_text.into(),
            IpDisplayMode::LocalOnly => local_text.into(),
        }
    }
}

// ============== Async Data Fetching ==============

async fn fetch_network_info() -> NetworkInfo {
    let mut info = NetworkInfo {
        wifi_networks: Vec::new(),
        ethernet_interfaces: Vec::new(),
        vpn_tunnels: Vec::new(),
        default_interface: None,
    };

    if let Ok(default_dev) = get_default_interface().await {
        if let Ok(default_conn) = get_connection_name_for_device(&default_dev).await {
            info.default_interface = Some(default_conn);
        } else {
            info.default_interface = Some(default_dev);
        }
    }

    if let Ok(wifi) = get_wifi_connection().await {
        if !wifi.is_empty() {
            info.wifi_networks.push(wifi);
        }
    }

    if let Ok(eths) = get_ethernet_interfaces().await {
        info.ethernet_interfaces = eths;
    }

    if let Ok(vpns) = get_vpn_tunnels().await {
        info.vpn_tunnels = vpns;
    }

    info
}

async fn fetch_public_ip() -> String {
    match fetch_desec_ip().await {
        Ok(ip) => return ip,
        Err(e) => eprintln!("deSEC failed: {}, trying Mullvad", e),
    }
    
    match fetch_mullvad_ip().await {
        Ok(ip) => ip,
        Err(e) => {
            eprintln!("Mullvad also failed: {}", e);
            "Offline".to_string()
        }
    }
}

async fn fetch_local_ip() -> String {
    match get_default_interface_ip().await {
        Ok(ip) => ip,
        Err(_) => "No Network".to_string(),
    }
}

// ============== Network Helpers ==============

async fn get_default_interface() -> Result<String, Error> {
    let output = tokio::process::Command::new("ip")
        .args(["route", "show", "default"])
        .output()
        .await?;
    
    if !output.status.success() {
        return Err("ip route command failed".into());
    }
    
    let stdout = String::from_utf8_lossy(&output.stdout);
    
    for line in stdout.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        for (i, part) in parts.iter().enumerate() {
            if *part == "dev" && i + 1 < parts.len() {
                return Ok(parts[i + 1].to_string());
            }
        }
    }
    
    Err("No default interface found".into())
}

async fn get_connection_name_for_device(device: &str) -> Result<String, Error> {
    let output = tokio::process::Command::new("nmcli")
        .args(["-t", "-f", "NAME,DEVICE", "connection", "show", "--active"])
        .output()
        .await?;
    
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
    let output = tokio::process::Command::new("nmcli")
        .args(["-t", "-f", "NAME,TYPE,DEVICE", "connection", "show", "--active"])
        .output()
        .await?;
    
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
                if let Ok(ssid) = get_wifi_ssid(device).await {
                    return Ok(ssid);
                }
                return Ok(conn_name.to_string());
            }
        }
    }
    
    Err("No WiFi connection found".into())
}

async fn get_wifi_ssid(device: &str) -> Result<String, Error> {
    let output = tokio::process::Command::new("nmcli")
        .args(["-t", "-f", "ACTIVE,SSID", "dev", "wifi", "list", "ifname", device])
        .output()
        .await?;
    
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
    let output = tokio::process::Command::new("nmcli")
        .args(["-t", "-f", "NAME,TYPE", "connection", "show", "--active"])
        .output()
        .await?;
    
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
    let output = tokio::process::Command::new("ip")
        .args(["link", "show"])
        .output()
        .await?;
    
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

// ============== IP Helpers ==============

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
    let output = tokio::process::Command::new("ip")
        .args(["route", "show", "default"])
        .output()
        .await?;
    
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
        
        let output = tokio::process::Command::new("ip")
            .args(["-4", "addr", "show", interface])
            .output()
            .await?;
        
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
