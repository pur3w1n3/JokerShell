//! Pure-Rust UI model for the JokerShell native desktop shell.
//!
//! This module deliberately contains no Slint types: the demo data below can be
//! replaced by a `jsh-app-service` backed store with the same method surface.
//! Filtering, protocol tab counts, sorting, grouping and CRUD are unit-tested.
#![allow(dead_code)]

use std::fmt;

/// Supported connection protocols (display order = enum order).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Protocol {
    Ssh,
    Rdp,
    Vnc,
    Telnet,
    Ftp,
    Smb,
    Serial,
    Local,
}

impl Protocol {
    pub const ALL: [Protocol; 8] = [
        Protocol::Ssh,
        Protocol::Rdp,
        Protocol::Vnc,
        Protocol::Telnet,
        Protocol::Ftp,
        Protocol::Smb,
        Protocol::Serial,
        Protocol::Local,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Protocol::Ssh => "SSH",
            Protocol::Rdp => "RDP",
            Protocol::Vnc => "VNC",
            Protocol::Telnet => "TELNET",
            Protocol::Ftp => "FTP",
            Protocol::Smb => "SMB",
            Protocol::Serial => "SERIAL",
            Protocol::Local => "LOCAL",
        }
    }

    /// Label used by the protocol filter tabs.
    pub fn label(self) -> &'static str {
        match self {
            Protocol::Ssh => "SSH",
            Protocol::Rdp => "RDP",
            Protocol::Vnc => "VNC",
            Protocol::Telnet => "Telnet",
            Protocol::Ftp => "FTP",
            Protocol::Smb => "SMB",
            Protocol::Serial => "串口",
            Protocol::Local => "LOCAL",
        }
    }

    /// Label used by the section header ("<label> 区").
    pub fn section_label(self) -> &'static str {
        match self {
            Protocol::Serial => "串口/Serial",
            other => other.label(),
        }
    }

    pub fn proto_order(self) -> usize {
        match self {
            Protocol::Ssh => 0,
            Protocol::Rdp => 1,
            Protocol::Vnc => 2,
            Protocol::Telnet => 3,
            Protocol::Ftp => 4,
            Protocol::Smb => 5,
            Protocol::Serial => 6,
            Protocol::Local => 7,
        }
    }

    /// Default port for remote protocols (`None` for local / serial).
    pub fn default_port(self) -> Option<u16> {
        match self {
            Protocol::Ssh => Some(22),
            Protocol::Rdp => Some(3389),
            Protocol::Vnc => Some(5900),
            Protocol::Telnet => Some(23),
            Protocol::Ftp => Some(21),
            Protocol::Smb => Some(445),
            Protocol::Serial | Protocol::Local => None,
        }
    }

    /// Parse the protocol name passed from the Slint editor form.
    pub fn from_form(raw: &str) -> Option<Protocol> {
        match raw.trim().to_ascii_uppercase().as_str() {
            "SSH" => Some(Protocol::Ssh),
            "RDP" => Some(Protocol::Rdp),
            "VNC" => Some(Protocol::Vnc),
            "TELNET" => Some(Protocol::Telnet),
            "FTP" => Some(Protocol::Ftp),
            "SMB" | "SMB2" => Some(Protocol::Smb),
            "SERIAL" | "串口" | "串口/SERIAL" => Some(Protocol::Serial),
            "LOCAL" => Some(Protocol::Local),
            _ => None,
        }
    }

    /// Tab index -> protocol filter (`0` = all, 1..=7 match the filter tabs).
    pub fn from_tab(tab: usize) -> Option<Protocol> {
        match tab {
            1 => Some(Protocol::Ssh),
            2 => Some(Protocol::Rdp),
            3 => Some(Protocol::Vnc),
            4 => Some(Protocol::Telnet),
            5 => Some(Protocol::Ftp),
            6 => Some(Protocol::Smb),
            7 => Some(Protocol::Serial),
            _ => None,
        }
    }

    pub fn from_tab_label(proto: &str) -> usize {
        match Self::from_form(proto) {
            Some(Protocol::Ssh) => 1,
            Some(Protocol::Rdp) => 2,
            Some(Protocol::Vnc) => 3,
            Some(Protocol::Telnet) => 4,
            Some(Protocol::Ftp) => 5,
            Some(Protocol::Smb) => 6,
            Some(Protocol::Serial) => 7,
            _ => 0,
        }
    }
}

impl fmt::Display for Protocol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthMethod {
    Password,
    PublicKey,
    Agent,
    NtHash,
}

impl AuthMethod {
    pub fn form_str(self) -> &'static str {
        match self {
            AuthMethod::Password => "password",
            AuthMethod::PublicKey => "publickey",
            AuthMethod::Agent => "agent",
            AuthMethod::NtHash => "nthash",
        }
    }

    pub fn from_form(raw: &str) -> AuthMethod {
        match raw.trim().to_ascii_lowercase().as_str() {
            "publickey" | "key" | "密钥" => AuthMethod::PublicKey,
            "agent" => AuthMethod::Agent,
            "nthash" => AuthMethod::NtHash,
            _ => AuthMethod::Password,
        }
    }

    /// Summary shown on the connection card ("密钥×2", "密码", ...).
    pub fn summary(self, extra_keys: u32) -> String {
        match self {
            AuthMethod::PublicKey => format!("密钥×{}", extra_keys + 1),
            AuthMethod::Agent => "agent".to_string(),
            AuthMethod::NtHash => "NT hash".to_string(),
            AuthMethod::Password => "密码".to_string(),
        }
    }
}

#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OsKind {
    Linux,
    Windows,
    Mac,
    Local,
    Unknown,
}

impl OsKind {
    pub fn as_str(self) -> &'static str {
        match self {
            OsKind::Linux => "linux",
            OsKind::Windows => "windows",
            OsKind::Mac => "mac",
            OsKind::Local => "local",
            OsKind::Unknown => "unknown",
        }
    }

    /// Best-effort icon guess used when a connection is created.
    pub fn guess(protocol: Protocol) -> OsKind {
        match protocol {
            Protocol::Rdp => OsKind::Windows,
            Protocol::Local => OsKind::Local,
            Protocol::Ssh => OsKind::Linux,
            _ => OsKind::Unknown,
        }
    }
}

/// Connection record persisted by the store (demo: in-memory only).
#[derive(Clone, Debug, PartialEq)]
pub struct Connection {
    /// Slice-local integer id used by Slint rows/callbacks.
    pub id: i32,
    /// Id of the profile in jsh-app-service (ProfileDto.id).
    pub service_id: String,
    pub name: String,
    pub protocol: Protocol,
    pub host: String,
    pub port: Option<u16>,
    pub username: String,
    pub auth: AuthMethod,
    pub extra_keys: u32,
    pub group: Option<String>,
    pub domain: Option<String>,
    pub os: OsKind,
    pub fav: bool,
    pub recent: bool,
    pub last_used: u64,
}

impl Connection {
    /// `host:port` for remote protocols, bare host for LOCAL / serial.
    pub fn address(&self) -> String {
        match (self.protocol, self.port) {
            (Protocol::Local, _) | (Protocol::Serial, _) => self.host.clone(),
            (_, Some(port)) => format!("{}:{}", self.host, port),
            (_, None) => self.host.clone(),
        }
    }

    /// `DOMAIN\user` when a domain is set, otherwise the bare user name.
    pub fn login(&self) -> String {
        match (&self.domain, self.username.trim()) {
            (Some(domain), user) if !domain.is_empty() && !user.is_empty() => {
                format!("{domain}\\{user}")
            }
            (_, "") => "—".to_string(),
            (_, user) => user.to_string(),
        }
    }

    pub fn auth_label(&self) -> String {
        self.auth.summary(self.extra_keys)
    }

    pub fn group_name(&self) -> &str {
        self.group.as_deref().unwrap_or("")
    }
}

/// Input collected from the connection editor dialog.
#[derive(Clone, Debug, PartialEq)]
pub struct ConnectionInput {
    pub name: String,
    pub protocol: Protocol,
    pub host: String,
    pub port: Option<u16>,
    pub username: String,
    pub auth: AuthMethod,
    pub group: Option<String>,
    pub fav: bool,
}

/// Group selection in the left sidebar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GroupSel {
    All,
    Fav,
    Recent,
    Custom(String),
}

impl GroupSel {
    #[allow(dead_code)]
    pub fn key(&self) -> String {
        match self {
            GroupSel::All => "all".to_string(),
            GroupSel::Fav => "fav".to_string(),
            GroupSel::Recent => "recent".to_string(),
            GroupSel::Custom(name) => format!("g:{name}"),
        }
    }

    pub fn parse(key: &str) -> GroupSel {
        if let Some(name) = key.strip_prefix("g:") {
            if !name.is_empty() {
                return GroupSel::Custom(name.to_string());
            }
        }
        match key {
            "fav" => GroupSel::Fav,
            "recent" => GroupSel::Recent,
            _ => GroupSel::All,
        }
    }

    pub fn name(&self) -> String {
        match self {
            GroupSel::All => "全部连接".to_string(),
            GroupSel::Fav => "收藏".to_string(),
            GroupSel::Recent => "最近连接".to_string(),
            GroupSel::Custom(name) => name.clone(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SortMode {
    Protocol,
    Name,
    Recent,
}

impl SortMode {
    pub fn from_index(index: i32) -> SortMode {
        match index {
            1 => SortMode::Name,
            2 => SortMode::Recent,
            _ => SortMode::Protocol,
        }
    }

    #[allow(dead_code)]
    pub fn label(self) -> &'static str {
        match self {
            SortMode::Protocol => "按协议",
            SortMode::Name => "按名称",
            SortMode::Recent => "最近使用",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowKind {
    Section,
    Card,
}

/// One row rendered by the Slint list: either a protocol section header or a
/// connection card. Kept flat so Slint can render it with a simple `for` loop.
#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub kind: RowKind,
    pub id: i32,
    /// Header: "SSH 区". Card: connection name.
    pub name: String,
    pub protocol: Protocol,
    pub address: String,
    pub username: String,
    pub auth: String,
    pub group: String,
    pub domain: String,
    pub os: OsKind,
    pub fav: bool,
    pub section_count: i32,
}

/// Sidebar group row (builtin + custom groups).
#[derive(Clone, Debug, PartialEq)]
pub struct GroupRow {
    pub key: String,
    pub name: String,
    pub count: usize,
    pub builtin: bool,
    pub active: bool,
}

/// Normalize a raw group name: trim and reject empty.
pub fn normalize_group(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Validate a group name typed in the prompt dialog (1–40 characters).
pub fn validate_group_name(raw: &str) -> Result<String, String> {
    let Some(name) = normalize_group(raw) else {
        return Err("分组名不能为空".to_string());
    };
    if name.chars().count() > 40 {
        return Err("分组名不能超过 40 字符".to_string());
    }
    Ok(name)
}

/// Parse the port text from the editor. Empty input falls back to the
/// protocol's default port (or `None` for local / serial).
pub fn parse_port(raw: &str, protocol: Protocol) -> Result<Option<u16>, String> {
    let text = raw.trim();
    if text.is_empty() {
        return Ok(protocol.default_port());
    }
    let value: u32 = text.parse().map_err(|_| "端口必须是数字".to_string())?;
    if value == 0 || value > 65535 {
        return Err("端口范围 1-65535".to_string());
    }
    Ok(Some(value as u16))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GroupAdd {
    Created,
    Exists,
}

/// Home page model: connections, groups, filters and CRUD.
#[derive(Clone, Debug)]
pub struct ConnectionModel {
    pub connections: Vec<Connection>,
    /// Custom groups in display order (kept even when empty).
    pub groups: Vec<String>,
    pub group_sel: GroupSel,
    pub search: String,
    /// 0 = 全部, 1..=7 = SSH/RDP/VNC/Telnet/FTP/SMB/串口.
    pub proto_tab: usize,
    pub sort_mode: SortMode,
    /// Local toolbar density toggle (compact cards).
    pub list_compact: bool,
    next_id: i32,
}

impl ConnectionModel {
    /// Empty model (service-backed mode starts here and replaces the snapshot).
    pub fn empty() -> Self {
        ConnectionModel {
            connections: Vec::new(),
            groups: Vec::new(),
            group_sel: GroupSel::All,
            search: String::new(),
            proto_tab: 0,
            sort_mode: SortMode::Protocol,
            list_compact: false,
            next_id: 1,
        }
    }

    /// Demo data identical to the current home screenshot (3 connections).
    pub fn demo() -> Self {
        let connections = vec![
            Connection {
                id: 1,
                service_id: "1".into(),
                name: "prod-web-01".into(),
                protocol: Protocol::Ssh,
                host: "192.168.31.20".into(),
                port: Some(22),
                username: "deploy".into(),
                auth: AuthMethod::PublicKey,
                extra_keys: 1,
                group: Some("生产环境".into()),
                domain: None,
                os: OsKind::Linux,
                fav: true,
                recent: true,
                last_used: 3,
            },
            Connection {
                id: 2,
                service_id: "2".into(),
                name: "win-dc01".into(),
                protocol: Protocol::Rdp,
                host: "10.0.0.5".into(),
                port: Some(3389),
                username: "admin".into(),
                auth: AuthMethod::Password,
                extra_keys: 0,
                group: Some("生产环境".into()),
                domain: Some("CORP".into()),
                os: OsKind::Windows,
                fav: false,
                recent: false,
                last_used: 2,
            },
            Connection {
                id: 3,
                service_id: "3".into(),
                name: "Local Shell".into(),
                protocol: Protocol::Local,
                host: "127.0.0.1".into(),
                port: None,
                username: "local".into(),
                auth: AuthMethod::Password,
                extra_keys: 0,
                group: Some("生产环境".into()),
                domain: None,
                os: OsKind::Local,
                fav: false,
                recent: false,
                last_used: 1,
            },
        ];
        ConnectionModel {
            connections,
            groups: vec!["生产环境".into()],
            group_sel: GroupSel::All,
            search: String::new(),
            proto_tab: 0,
            sort_mode: SortMode::Protocol,
            list_compact: false,
            next_id: 4,
        }
    }

    pub fn set_search(&mut self, text: &str) {
        self.search = text.to_string();
    }

    pub fn set_group_sel(&mut self, key: &str) {
        self.group_sel = GroupSel::parse(key);
    }

    pub fn set_proto_tab(&mut self, tab: usize) {
        self.proto_tab = tab.min(7);
    }

    pub fn set_sort_mode(&mut self, index: i32) {
        self.sort_mode = SortMode::from_index(index);
    }

    pub fn select_group(&mut self, key: &str) {
        self.set_group_sel(key);
    }

    /// Counts for the builtin groups: (all, fav, recent).
    pub fn builtin_counts(&self) -> (usize, usize, usize) {
        let all = self.connections.len();
        let fav = self.connections.iter().filter(|c| c.fav).count();
        let recent = self.connections.iter().filter(|c| c.recent).count();
        (all, fav, recent)
    }

    pub fn group_count(&self, name: &str) -> usize {
        self.connections
            .iter()
            .filter(|c| c.group_name() == name)
            .count()
    }

    /// Custom group names: explicit groups first, then any group referenced by
    /// a connection but missing from `groups` (mirrors backend list_groups).
    pub fn custom_group_names(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for name in self
            .groups
            .iter()
            .map(|g| g.trim().to_string())
            .filter(|g| !g.is_empty())
        {
            if !out.contains(&name) {
                out.push(name);
            }
        }
        for c in &self.connections {
            if let Some(group) = c.group.as_deref() {
                let trimmed = group.trim();
                if !trimmed.is_empty() && !out.iter().any(|g| g == trimmed) {
                    out.push(trimmed.to_string());
                }
            }
        }
        out
    }

    /// Sidebar rows: 3 builtin groups plus custom groups.
    pub fn group_rows(&self) -> Vec<GroupRow> {
        let (all, fav, recent) = self.builtin_counts();
        let mut rows = vec![
            GroupRow {
                key: "all".into(),
                name: "全部连接".into(),
                count: all,
                builtin: true,
                active: self.group_sel == GroupSel::All,
            },
            GroupRow {
                key: "fav".into(),
                name: "收藏".into(),
                count: fav,
                builtin: true,
                active: self.group_sel == GroupSel::Fav,
            },
            GroupRow {
                key: "recent".into(),
                name: "最近连接".into(),
                count: recent,
                builtin: true,
                active: self.group_sel == GroupSel::Recent,
            },
        ];
        // If a selected custom group was removed, fall back to "all".
        for name in self.custom_group_names() {
            let count = self.group_count(&name);
            rows.push(GroupRow {
                key: format!("g:{name}"),
                name: name.clone(),
                count,
                builtin: false,
                active: self.group_sel == GroupSel::Custom(name),
            });
        }
        rows
    }

    pub fn current_group_name(&self) -> String {
        self.group_sel.name()
    }

    /// Group + search filter. Protocol counts are computed from this list so
    /// switching protocol tabs does not make other tab counts jump to zero.
    pub fn base_filtered(&self) -> Vec<&Connection> {
        let query = self.search.trim().to_lowercase();
        let custom_name = match &self.group_sel {
            GroupSel::Custom(name) => Some(name.as_str()),
            _ => None,
        };
        self.connections
            .iter()
            .filter(|c| {
                match &self.group_sel {
                    GroupSel::Fav if !c.fav => return false,
                    GroupSel::Recent if !c.recent => return false,
                    GroupSel::Custom(_) if c.group_name() != custom_name.unwrap_or("") => {
                        return false;
                    }
                    _ => {}
                }
                if !query.is_empty() {
                    let haystack = format!(
                        "{} {} {} {} {}",
                        c.name,
                        c.address(),
                        c.username,
                        c.group_name(),
                        c.login()
                    )
                    .to_lowercase();
                    if !haystack.contains(&query) {
                        return false;
                    }
                }
                true
            })
            .collect()
    }

    /// Protocol tab counts: index 0 = all, 1..=7 follow the filter tabs.
    pub fn proto_counts(&self) -> [usize; 8] {
        let base = self.base_filtered();
        let mut counts = [0usize; 8];
        counts[0] = base.len();
        for c in base {
            if let Some(slot) = counts.get_mut(Protocol::from_tab_label(c.protocol.as_str())) {
                if Protocol::from_tab_label(c.protocol.as_str()) != 0 {
                    *slot += 1;
                }
            }
        }
        counts
    }

    /// Connections shown for the selected protocol tab, sorted per `sort_mode`.
    pub fn filtered(&self) -> Vec<&Connection> {
        let want = Protocol::from_tab(self.proto_tab);
        let mut list: Vec<&Connection> = self
            .base_filtered()
            .into_iter()
            .filter(|c| match want {
                Some(proto) => c.protocol == proto,
                None => true,
            })
            .collect();
        list.sort_by(|a, b| {
            let by_name = || {
                a.name
                    .to_lowercase()
                    .cmp(&b.name.to_lowercase())
                    .then_with(|| a.id.cmp(&b.id))
            };
            match self.sort_mode {
                SortMode::Recent => b.last_used.cmp(&a.last_used).then_with(by_name),
                SortMode::Protocol => a
                    .protocol
                    .proto_order()
                    .cmp(&b.protocol.proto_order())
                    .then_with(by_name),
                SortMode::Name => {
                    by_name().then_with(|| a.protocol.proto_order().cmp(&b.protocol.proto_order()))
                }
            }
        });
        list
    }

    /// Only "全部连接" + protocol sort renders protocol section headers.
    pub fn grouped(&self) -> bool {
        self.group_sel == GroupSel::All && self.sort_mode == SortMode::Protocol
    }

    fn card_row(&self, c: &Connection) -> Row {
        Row {
            kind: RowKind::Card,
            id: c.id,
            name: c.name.clone(),
            protocol: c.protocol,
            address: c.address(),
            username: c.login(),
            auth: c.auth_label(),
            group: c.group.clone().unwrap_or_default(),
            domain: c.domain.clone().unwrap_or_default(),
            os: c.os,
            fav: c.fav,
            section_count: 0,
        }
    }

    /// Flat row list for Slint: headers (when grouped) interleaved with cards.
    pub fn rows(&self) -> Vec<Row> {
        let filtered = self.filtered();
        if filtered.is_empty() {
            return Vec::new();
        }
        if !self.grouped() {
            return filtered.into_iter().map(|c| self.card_row(c)).collect();
        }
        let mut rows = Vec::new();
        for proto in Protocol::ALL {
            let items: Vec<&Connection> = filtered
                .iter()
                .copied()
                .filter(|c| c.protocol == proto)
                .collect();
            if items.is_empty() {
                continue;
            }
            rows.push(Row {
                kind: RowKind::Section,
                id: 0,
                name: format!("{} 区", proto.section_label()),
                protocol: proto,
                address: String::new(),
                username: String::new(),
                auth: String::new(),
                group: String::new(),
                domain: String::new(),
                os: OsKind::Unknown,
                fav: false,
                section_count: items.len() as i32,
            });
            for c in items {
                rows.push(self.card_row(c));
            }
        }
        rows
    }

    /// Toggle favorite flag. Returns the new state when the profile exists.
    pub fn toggle_fav(&mut self, id: i32) -> Option<bool> {
        let c = self.connections.iter_mut().find(|c| c.id == id)?;
        c.fav = !c.fav;
        Some(c.fav)
    }

    /// Mark a profile as recently used; returns its assigned `last_used`.
    pub fn mark_used(&mut self, id: i32) -> Option<u64> {
        let next = self
            .connections
            .iter()
            .map(|c| c.last_used)
            .max()
            .unwrap_or(0)
            + 1;
        let c = self.connections.iter_mut().find(|c| c.id == id)?;
        c.recent = true;
        c.last_used = next;
        Some(next)
    }

    fn register_group(&mut self, group: Option<&str>) {
        if let Some(name) = group {
            if !name.is_empty() && !self.groups.iter().any(|g| g == name) {
                self.groups.push(name.to_string());
            }
        }
    }

    pub fn find(&self, id: i32) -> Option<&Connection> {
        self.connections.iter().find(|c| c.id == id)
    }

    pub fn find_by_service_id(&self, service_id: &str) -> Option<&Connection> {
        self.connections.iter().find(|c| c.service_id == service_id)
    }

    /// Replace the connection/group snapshot with data loaded from the shared
    /// service. Keeps the current filters/search/protocol tab/sort mode and
    /// falls back to "全部连接" when the selected custom group vanished.
    pub fn replace_from_service(&mut self, connections: Vec<Connection>, groups: Vec<String>) {
        self.connections = connections;
        self.groups = groups;
        if let Some(max_id) = self.connections.iter().map(|c| c.id).max() {
            self.next_id = self.next_id.max(max_id.saturating_add(1));
        }
        if let GroupSel::Custom(name) = &self.group_sel {
            if !self.custom_group_names().iter().any(|g| g == name) {
                self.group_sel = GroupSel::All;
            }
        }
        if self.proto_tab > 7 {
            self.proto_tab = 0;
        }
    }

    /// Create a connection from the editor form; returns the new id (demo/test path).
    pub fn create(&mut self, input: ConnectionInput) -> i32 {
        let id = self.next_id;
        self.next_id += 1;
        let host = input.host.trim().to_string();
        let name = if input.name.trim().is_empty() {
            if host.is_empty() {
                "新连接".to_string()
            } else {
                host.clone()
            }
        } else {
            input.name.trim().to_string()
        };
        let group = input.group.as_deref().and_then(normalize_group);
        self.register_group(group.as_deref());
        let auth = input.auth;
        self.connections.push(Connection {
            id,
            service_id: id.to_string(),
            name,
            protocol: input.protocol,
            host,
            port: input.port,
            username: input.username.trim().to_string(),
            auth,
            extra_keys: if auth == AuthMethod::PublicKey { 1 } else { 0 },
            group,
            domain: None,
            os: OsKind::guess(input.protocol),
            fav: input.fav,
            recent: false,
            last_used: 0,
        });
        id
    }

    /// Update an existing connection; returns false when `id` is unknown.
    pub fn update(&mut self, id: i32, input: ConnectionInput) -> bool {
        let group = input.group.as_deref().and_then(normalize_group);
        self.register_group(group.as_deref());
        let Some(c) = self.connections.iter_mut().find(|c| c.id == id) else {
            return false;
        };
        let host = input.host.trim().to_string();
        let name = if input.name.trim().is_empty() {
            if host.is_empty() {
                c.name.clone()
            } else {
                host.clone()
            }
        } else {
            input.name.trim().to_string()
        };
        let proto_changed = c.protocol != input.protocol;
        c.name = name;
        c.protocol = input.protocol;
        c.host = host;
        c.port = input.port;
        c.username = input.username.trim().to_string();
        if c.auth != input.auth {
            c.auth = input.auth;
            c.extra_keys = if input.auth == AuthMethod::PublicKey {
                1
            } else {
                0
            };
        }
        c.group = group;
        c.fav = input.fav;
        if proto_changed {
            c.os = OsKind::guess(input.protocol);
            if input.protocol == Protocol::Rdp && c.domain.is_none() {
                c.domain = None;
            }
            if input.protocol != Protocol::Rdp {
                c.domain = None;
            }
        }
        true
    }

    /// Delete a connection; returns true when something was removed.
    pub fn delete(&mut self, id: i32) -> bool {
        let before = self.connections.len();
        self.connections.retain(|c| c.id != id);
        self.connections.len() != before
    }

    /// Add a custom group (empty groups are kept). Errors carry UI text.
    pub fn add_group(&mut self, raw: &str) -> Result<GroupAdd, String> {
        let name = validate_group_name(raw)?;
        if self.custom_group_names().iter().any(|g| g == &name) {
            return Ok(GroupAdd::Exists);
        }
        self.groups.push(name);
        Ok(GroupAdd::Created)
    }

    /// Rename a custom group; member connections follow the new name.
    pub fn rename_group(&mut self, old: &str, raw: &str) -> Result<(), String> {
        let new = validate_group_name(raw)?;
        if new == old {
            return Err("名称未变化".to_string());
        }
        if self.custom_group_names().iter().any(|g| g == &new) {
            return Err(format!("分组「{new}」已存在"));
        }
        let mut replaced = false;
        for g in &mut self.groups {
            if g == old {
                *g = new.clone();
                replaced = true;
            }
        }
        if !replaced {
            self.groups.push(new.clone());
        }
        for c in &mut self.connections {
            if c.group_name() == old {
                c.group = Some(new.clone());
            }
        }
        if let GroupSel::Custom(sel) = &self.group_sel {
            if sel == old {
                self.group_sel = GroupSel::Custom(new);
            }
        }
        Ok(())
    }

    /// Delete a group. Member connections stay but lose their group tag.
    pub fn delete_group(&mut self, name: &str) {
        self.groups.retain(|g| g != name);
        for c in &mut self.connections {
            if c.group_name() == name {
                c.group = None;
            }
        }
        if let GroupSel::Custom(sel) = &self.group_sel {
            if sel == name {
                self.group_sel = GroupSel::All;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(protocol: Protocol, host: &str) -> ConnectionInput {
        ConnectionInput {
            name: String::new(),
            protocol,
            host: host.to_string(),
            port: protocol.default_port(),
            username: "root".into(),
            auth: AuthMethod::Password,
            group: None,
            fav: false,
        }
    }

    #[test]
    fn demo_matches_home_screenshot() {
        let m = ConnectionModel::demo();
        assert_eq!(m.connections.len(), 3);
        assert_eq!(m.builtin_counts(), (3, 1, 1));
        let names: Vec<_> = m.connections.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["prod-web-01", "win-dc01", "Local Shell"]);

        let web = &m.connections[0];
        assert_eq!(web.address(), "192.168.31.20:22");
        assert_eq!(web.login(), "deploy");
        assert_eq!(web.auth_label(), "密钥×2");
        assert_eq!(web.protocol, Protocol::Ssh);

        let rdp = &m.connections[1];
        assert_eq!(rdp.address(), "10.0.0.5:3389");
        assert_eq!(rdp.login(), "CORP\\admin");
        assert_eq!(rdp.auth_label(), "密码");

        let local = &m.connections[2];
        assert_eq!(local.address(), "127.0.0.1");
        assert_eq!(local.login(), "local");
        assert_eq!(local.protocol, Protocol::Local);

        // Grouped rows: SSH 区(1) + RDP 区(1) + LOCAL 区(1) = 6 rows.
        let rows = m.rows();
        assert_eq!(rows.len(), 6);
        let sections: Vec<_> = rows
            .iter()
            .filter(|r| r.kind == RowKind::Section)
            .map(|r| (r.name.as_str(), r.section_count))
            .collect();
        assert_eq!(sections, [("SSH 区", 1), ("RDP 区", 1), ("LOCAL 区", 1)]);
        assert_eq!(m.current_group_name(), "全部连接");
        assert_eq!(m.custom_group_names(), vec!["生产环境".to_string()]);
        assert_eq!(m.group_rows().len(), 4);
        assert!(m.group_rows()[0].active);
        assert_eq!(m.group_rows()[3].count, 3);
    }

    #[test]
    fn search_filters_name_address_user_group() {
        let mut m = ConnectionModel::demo();
        m.set_search("corp");
        assert_eq!(m.filtered().len(), 1);
        assert_eq!(m.filtered()[0].name, "win-dc01");
        // grouped view collapsed to a single RDP section + card
        assert_eq!(m.rows().len(), 2);

        m.set_search("192.168");
        assert_eq!(m.filtered()[0].name, "prod-web-01");

        m.set_search("LOCAL");
        assert_eq!(m.filtered()[0].name, "Local Shell");

        m.set_search("生产环境");
        assert_eq!(m.filtered().len(), 3);

        m.set_search("deploy");
        assert_eq!(m.filtered().len(), 1);

        m.set_search("no-such-thing");
        assert!(m.filtered().is_empty());
        assert!(m.rows().is_empty());
    }

    #[test]
    fn protocol_tabs_filter_and_counts_stay_stable() {
        let mut m = ConnectionModel::demo();
        assert_eq!(m.proto_counts(), [3, 1, 1, 0, 0, 0, 0, 0]);
        m.set_proto_tab(1);
        assert_eq!(m.filtered().len(), 1);
        assert_eq!(m.filtered()[0].name, "prod-web-01");
        // counts do not depend on the selected protocol tab
        assert_eq!(m.proto_counts(), [3, 1, 1, 0, 0, 0, 0, 0]);
        m.set_proto_tab(2);
        // grouped view: RDP section header + the win-dc01 card
        assert_eq!(m.rows().len(), 2);
        assert_eq!(m.rows()[0].name, "RDP 区");
        assert_eq!(m.rows()[1].name, "win-dc01");
        m.set_proto_tab(3);
        assert!(m.filtered().is_empty());
        assert!(m.rows().is_empty());
        // search narrows counts
        m.set_proto_tab(0);
        m.set_search("win");
        assert_eq!(m.proto_counts(), [1, 0, 1, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn groups_filter_and_toggle_favorite() {
        let mut m = ConnectionModel::demo();
        m.select_group("fav");
        assert_eq!(m.filtered().len(), 1);
        assert_eq!(m.rows().len(), 1); // flat, no section header
        assert_eq!(m.current_group_name(), "收藏");

        // toggling favorite updates counts and filtered rows
        assert_eq!(m.toggle_fav(2), Some(true));
        assert_eq!(m.filtered().len(), 2);
        assert_eq!(m.builtin_counts(), (3, 2, 1));
        assert_eq!(m.toggle_fav(999), None);

        m.select_group("recent");
        assert_eq!(m.filtered().len(), 1);

        m.select_group("g:生产环境");
        assert_eq!(m.filtered().len(), 3);
        assert_eq!(m.rows().len(), 3);
        assert_eq!(m.current_group_name(), "生产环境");
        assert!(m.group_rows()[3].active);
        assert!(!m.grouped());
    }

    #[test]
    fn sorting_protocol_name_recent() {
        let mut m = ConnectionModel::demo();
        m.set_proto_tab(0);
        m.set_sort_mode(1); // name
        let names: Vec<_> = m.filtered().iter().map(|c| c.name.clone()).collect();
        assert_eq!(names, ["Local Shell", "prod-web-01", "win-dc01"]);
        // name sort is a flat list even in 全部连接
        assert!(m.rows().iter().all(|r| r.kind == RowKind::Card));

        m.set_sort_mode(2); // recent
        let names: Vec<_> = m.filtered().iter().map(|c| c.name.clone()).collect();
        assert_eq!(names, ["prod-web-01", "win-dc01", "Local Shell"]);
        m.mark_used(3);
        let names: Vec<_> = m.filtered().iter().map(|c| c.name.clone()).collect();
        assert_eq!(names, ["Local Shell", "prod-web-01", "win-dc01"]);

        m.set_sort_mode(0); // protocol
        let rows = m.rows();
        assert_eq!(rows[0].name, "SSH 区");
        assert_eq!(rows[2].name, "RDP 区");
        assert_eq!(rows[4].name, "LOCAL 区");
    }

    #[test]
    fn crud_create_update_delete() {
        let mut m = ConnectionModel::demo();
        // create with empty name -> falls back to host; new group registered
        let mut draft = input(Protocol::Vnc, "10.1.2.3");
        draft.group = Some(" 测试环境 ".into());
        let id = m.create(draft);
        assert_eq!(id, 4);
        let created = m.find(id).unwrap();
        assert_eq!(created.name, "10.1.2.3");
        assert_eq!(created.address(), "10.1.2.3:5900");
        assert_eq!(created.group_name(), "测试环境");
        assert_eq!(m.builtin_counts().0, 4);
        assert_eq!(m.group_rows().len(), 5);
        assert_eq!(m.proto_counts()[3], 1); // VNC tab

        // update: rename, protocol switch, auth summary
        let mut edit = input(Protocol::Ssh, "10.9.9.9");
        edit.name = "jump-box".into();
        edit.port = Some(2222);
        edit.username = "ops".into();
        edit.auth = AuthMethod::PublicKey;
        edit.group = Some("生产环境".into());
        edit.fav = true;
        assert!(m.update(id, edit));
        let updated = m.find(id).unwrap();
        assert_eq!(updated.name, "jump-box");
        assert_eq!(updated.protocol, Protocol::Ssh);
        assert_eq!(updated.address(), "10.9.9.9:2222");
        assert_eq!(updated.auth_label(), "密钥×2");
        assert!(updated.fav);
        assert_eq!(updated.group_name(), "生产环境");
        assert_eq!(m.proto_counts()[1], 2);
        assert!(!m.update(999, input(Protocol::Ssh, "x")));

        // delete
        assert!(m.delete(id));
        assert!(m.find(id).is_none());
        assert!(!m.delete(id));
        assert_eq!(m.builtin_counts().0, 3);

        // port parsing
        assert_eq!(parse_port("", Protocol::Ssh), Ok(Some(22)));
        assert_eq!(parse_port("2200", Protocol::Rdp), Ok(Some(2200)));
        assert_eq!(parse_port("", Protocol::Local), Ok(None));
        assert_eq!(
            parse_port("abc", Protocol::Ssh),
            Err("端口必须是数字".into())
        );
        assert_eq!(
            parse_port("70000", Protocol::Ssh),
            Err("端口范围 1-65535".into())
        );
    }

    #[test]
    fn group_management() {
        let mut m = ConnectionModel::demo();
        assert_eq!(m.add_group("  "), Err("分组名不能为空".into()));
        assert_eq!(m.add_group("生产环境"), Ok(GroupAdd::Exists));
        assert_eq!(m.add_group("测试环境"), Ok(GroupAdd::Created));
        assert_eq!(
            m.custom_group_names(),
            vec!["生产环境".to_string(), "测试环境".to_string()]
        );
        m.select_group("g:测试环境");
        assert!(m.filtered().is_empty());

        // rename moves connections; selection stays on the untouched group
        assert_eq!(
            m.rename_group("生产环境", "生产环境"),
            Err("名称未变化".into())
        );
        assert!(m.rename_group("生产环境", "测试环境").is_err());
        assert_eq!(m.rename_group("生产环境", "核心生产"), Ok(()));
        assert_eq!(m.connections[0].group_name(), "核心生产");
        assert_eq!(m.current_group_name(), "测试环境");
        assert!(m.filtered().is_empty());

        m.select_group("g:核心生产");
        assert_eq!(m.current_group_name(), "核心生产");
        assert_eq!(m.filtered().len(), 3);

        // delete clears the tag from connections and resets selection
        m.delete_group("核心生产");
        assert_eq!(m.current_group_name(), "全部连接");
        assert!(m.connections.iter().all(|c| c.group.is_none()));
        assert_eq!(m.builtin_counts().0, 3);
        assert_eq!(m.custom_group_names(), vec!["测试环境".to_string()]);
    }
}
