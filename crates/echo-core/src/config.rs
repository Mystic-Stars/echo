//! 用户设置：`<data_dir>\config.toml`。
//!
//! - 缺少的字段一律用默认值，未知字段忽略（老版本 / 新版本的配置文件都能读）；
//! - 枚举值写错（例如 `accent = "purple"`）时回落到默认值，不会让整个文件失效；
//! - 写入用「临时文件 + 改名」，避免写一半断电。
//!
//! 修改后 UI 通过 [`crate::ipc::Request::ReloadConfig`] 通知 daemon 重新读取。

use std::fmt;
use std::io;
use std::path::Path;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::daytime::{ConfiguredTz, DayStart, FixedOffset, SystemTz};

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub appearance: Appearance,
    pub record: Record,
    pub reminders: Reminders,
    pub rituals: Rituals,
    pub dnd: Dnd,
    pub update: Update,
    pub sync: Sync,
}

// ---------------------------------------------------------------- 更新

/// 检查更新（默认的联网功能，可以关闭）：只请求 GitHub Releases，不上传任何数据。
/// 用户主动开启的多端同步另有独立配置段（[`Sync`]）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Update {
    /// 每天在后台检查一次新版本
    pub auto_check: bool,
    /// 发现新版本后，在没有打开主窗口时静默下载并安装
    pub auto_install: bool,
}

impl Default for Update {
    fn default() -> Self {
        Update {
            auto_check: true,
            auto_install: true,
        }
    }
}

/// 写成字符串、读的时候认不出就用默认值的枚举。
macro_rules! lenient_str_enum {
    ($t:ty) => {
        impl Serialize for $t {
            fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                s.serialize_str(self.as_str())
            }
        }
        impl<'de> Deserialize<'de> for $t {
            fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                let s = String::deserialize(d)?;
                Ok(<$t>::parse(&s).unwrap_or_default())
            }
        }
    };
}
// ---------------------------------------------------------------- 多端同步

/// 多端同步存储渠道。WebDAV 标准模式支持强 ETag 条件写；其余渠道使用每台设备的轮换快照槽。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SyncProvider {
    #[default]
    WebDav,
    WebDavCompat,
    Ali,
    Quark,
    Tianyi,
    Mobile139,
    Weiyun,
    Ftp,
    Ftps,
    Smb,
}

impl SyncProvider {
    pub const ALL: [SyncProvider; 10] = [
        SyncProvider::WebDav,
        SyncProvider::WebDavCompat,
        SyncProvider::Ali,
        SyncProvider::Quark,
        SyncProvider::Tianyi,
        SyncProvider::Mobile139,
        SyncProvider::Weiyun,
        SyncProvider::Ftp,
        SyncProvider::Ftps,
        SyncProvider::Smb,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            SyncProvider::WebDav => "webdav",
            SyncProvider::WebDavCompat => "webdav_compat",
            SyncProvider::Ali => "ali",
            SyncProvider::Quark => "quark",
            SyncProvider::Tianyi => "tianyi",
            SyncProvider::Mobile139 => "mobile139",
            SyncProvider::Weiyun => "weiyun",
            SyncProvider::Ftp => "ftp",
            SyncProvider::Ftps => "ftps",
            SyncProvider::Smb => "smb",
        }
    }

    /// 界面上显示的渠道名称。
    pub fn label(self) -> &'static str {
        match self {
            SyncProvider::WebDav => "WebDAV",
            SyncProvider::WebDavCompat => "WebDAV 兼容模式",
            SyncProvider::Ali => "阿里云盘",
            SyncProvider::Quark => "夸克网盘",
            SyncProvider::Tianyi => "天翼云盘",
            SyncProvider::Mobile139 => "中国移动云盘",
            SyncProvider::Weiyun => "腾讯微云",
            SyncProvider::Ftp => "FTP",
            SyncProvider::Ftps => "FTPS",
            SyncProvider::Smb => "SMB",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| {
            p.as_str().eq_ignore_ascii_case(s.trim()) || p.label().eq_ignore_ascii_case(s.trim())
        })
    }

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|p| *p == self).unwrap_or(0)
    }

    pub fn from_index(i: usize) -> Self {
        Self::ALL.get(i).copied().unwrap_or_default()
    }

    /// 标准 WebDAV（强 ETag + 合并日志）走两阶段上游交换；其余渠道走每设备轮换快照槽。
    pub fn uses_upstream_exchange(self) -> bool {
        matches!(self, SyncProvider::WebDav)
    }

    pub fn is_webdav(self) -> bool {
        matches!(self, SyncProvider::WebDav | SyncProvider::WebDavCompat)
    }

    /// 云端网盘的凭据是一段 Token / Cookie / API Key 串，而不是用户名 + 密码。
    pub fn uses_token_credential(self) -> bool {
        matches!(
            self,
            SyncProvider::Ali
                | SyncProvider::Quark
                | SyncProvider::Tianyi
                | SyncProvider::Mobile139
                | SyncProvider::Weiyun
        )
    }

    pub fn is_ftp(self) -> bool {
        matches!(self, SyncProvider::Ftp | SyncProvider::Ftps)
    }

    pub fn is_smb(self) -> bool {
        matches!(self, SyncProvider::Smb)
    }

    /// 地址栏提示 / 默认目录名等交互辅助。
    pub fn needs_endpoint(self) -> bool {
        self.is_webdav() || self.is_ftp() || self.is_smb()
    }

    /// 云盘同步目录名（或目录 ID）是否必填。
    pub fn needs_directory(self) -> bool {
        !self.needs_endpoint()
    }
}
lenient_str_enum!(SyncProvider);

/// 多端同步设置。密码 / Token 不写在这里，保存在 Windows DPAPI 加密的凭据文件中。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Sync {
    /// 在后台自动同步。关闭后仍可在设置里手动同步。
    pub enabled: bool,
    /// 存储渠道（旧配置里的 `mode` 字段也能读取）
    #[serde(alias = "mode")]
    pub provider: SyncProvider,
    /// WebDAV 目录 URL / FTP(S) 地址 / SMB 共享路径
    pub endpoint: String,
    /// 云盘同步目录名（或目录 ID）
    pub directory: String,
    /// SMB 域（可留空）
    pub domain: String,
    /// FTPS 是否使用隐式模式（默认显式）
    pub implicit_ftps: bool,
    /// 允许自签证书（仅对配置的地址生效）
    pub allow_insecure_tls: bool,
    /// 本机记录或云端变化后自动同步
    pub auto_sync: bool,
    /// 恢复密钥只存入 DPAPI 凭据，不写进配置或参与同步。
    pub end_to_end: bool,
    /// 当前同步配置的身份；更换渠道、地址或目录时换新，保留旧配置的同步日志
    pub profile: String,
}

impl Default for Sync {
    fn default() -> Self {
        Sync {
            enabled: false,
            provider: SyncProvider::WebDav,
            endpoint: String::new(),
            directory: String::new(),
            domain: String::new(),
            implicit_ftps: false,
            allow_insecure_tls: false,
            auto_sync: true,
            end_to_end: false,
            profile: String::new(),
        }
    }
}

impl Sync {
    pub fn is_configured(&self) -> bool {
        if self.profile.is_empty() {
            return false;
        }
        if self.provider.needs_endpoint() {
            !self.endpoint.trim().is_empty()
        } else {
            !self.directory.trim().is_empty()
        }
    }

    /// 界面「存储服务」行显示的当前同步目标。
    pub fn target_summary(&self) -> String {
        if self.provider.needs_endpoint() {
            self.endpoint.trim().to_owned()
        } else if self.directory.trim().is_empty() {
            String::new()
        } else {
            let dir = self.directory.trim();
            if dir.starts_with('/') {
                dir.to_owned()
            } else {
                format!("/{dir}/")
            }
        }
    }

    /// 仅用于判断存储服务是否相同。切换加密模式也必须保留本机已有的合并历史。
    pub fn target_key(&self) -> String {
        format!(
            "{}|{}|{}|{}|{}|{}",
            self.provider.as_str(),
            self.endpoint.trim(),
            self.directory.trim(),
            self.domain.trim(),
            self.implicit_ftps,
            self.allow_insecure_tls
        )
    }
}

// ---------------------------------------------------------------- 外观

/// 强调色预设（DESIGN.md 1.2）。波波的颜色固定，不受它影响。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum AccentPreset {
    /// 杏橘（默认）
    #[default]
    Apricot,
    /// 薄荷
    Mint,
    /// 晴空
    Sky,
    /// 莓果
    Berry,
    /// 琥珀
    Amber,
    /// 石墨
    Graphite,
}

impl AccentPreset {
    pub const ALL: [AccentPreset; 6] = [
        AccentPreset::Apricot,
        AccentPreset::Mint,
        AccentPreset::Sky,
        AccentPreset::Berry,
        AccentPreset::Amber,
        AccentPreset::Graphite,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            AccentPreset::Apricot => "apricot",
            AccentPreset::Mint => "mint",
            AccentPreset::Sky => "sky",
            AccentPreset::Berry => "berry",
            AccentPreset::Amber => "amber",
            AccentPreset::Graphite => "graphite",
        }
    }

    /// 未知名字返回 `None`。
    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|p| p.as_str().eq_ignore_ascii_case(s.trim()))
    }

    /// 在 Theme 里的序号（0–5）。
    pub fn index(self) -> usize {
        Self::ALL.iter().position(|p| *p == self).unwrap_or(0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ThemeMode {
    Light,
    Dark,
    #[default]
    System,
}

impl ThemeMode {
    pub const ALL: [ThemeMode; 3] = [ThemeMode::Light, ThemeMode::Dark, ThemeMode::System];

    pub fn as_str(self) -> &'static str {
        match self {
            ThemeMode::Light => "light",
            ThemeMode::Dark => "dark",
            ThemeMode::System => "system",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|p| p.as_str().eq_ignore_ascii_case(s.trim()))
    }
}

/// 界面文字大小档位。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum FontSize {
    Small,
    #[default]
    Normal,
    Large,
    ExtraLarge,
}

impl FontSize {
    pub const ALL: [FontSize; 4] = [
        FontSize::Small,
        FontSize::Normal,
        FontSize::Large,
        FontSize::ExtraLarge,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            FontSize::Small => "small",
            FontSize::Normal => "normal",
            FontSize::Large => "large",
            FontSize::ExtraLarge => "extra_large",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            FontSize::Small => "小",
            FontSize::Normal => "标准",
            FontSize::Large => "较大",
            FontSize::ExtraLarge => "超大",
        }
    }

    /// 相对标准字号的缩放倍率。
    pub fn scale(self) -> f32 {
        match self {
            FontSize::Small => 0.9,
            FontSize::Normal => 1.0,
            FontSize::Large => 1.1,
            FontSize::ExtraLarge => 1.2,
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|p| p.as_str().eq_ignore_ascii_case(s.trim()))
    }

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|p| *p == self).unwrap_or(1)
    }

    pub fn from_index(i: usize) -> Self {
        Self::ALL.get(i).copied().unwrap_or_default()
    }
}

/// 键盘统计页热力图展示的物理配列（仅影响前台显示与映射，后台始终完整记录所有按键）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum KeyboardLayout {
    /// 全尺寸 104 键（默认）
    #[default]
    Full104,
    /// 98 配列（紧凑全尺寸）
    Compact98,
    /// 87 键 TKL（无小键盘）
    Tkl87,
    /// 75% 紧凑 84 键（无门牙紧贴）
    Compact75_84,
    /// 75% 分区下沉式 82 键
    Compact75_82,
    /// 75% 经典 81 键（分区留白）
    Compact75_81,
    /// 65% 紧凑配列
    Compact65,
    /// 60% 极简配列
    Compact60,
}

impl KeyboardLayout {
    pub const ALL: [KeyboardLayout; 8] = [
        KeyboardLayout::Full104,
        KeyboardLayout::Compact98,
        KeyboardLayout::Tkl87,
        KeyboardLayout::Compact75_84,
        KeyboardLayout::Compact75_82,
        KeyboardLayout::Compact75_81,
        KeyboardLayout::Compact65,
        KeyboardLayout::Compact60,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            KeyboardLayout::Full104 => "full_104",
            KeyboardLayout::Compact98 => "compact_98",
            KeyboardLayout::Tkl87 => "tkl_87",
            KeyboardLayout::Compact75_84 => "compact_75_84",
            KeyboardLayout::Compact75_82 => "compact_75_82",
            KeyboardLayout::Compact75_81 => "compact_75_81",
            KeyboardLayout::Compact65 => "compact_65",
            KeyboardLayout::Compact60 => "compact_60",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            KeyboardLayout::Full104 => "全尺寸（104 键）",
            KeyboardLayout::Compact98 => "98 配列",
            KeyboardLayout::Tkl87 => "TKL（87 键）",
            KeyboardLayout::Compact75_84 => "75%（84 键）",
            KeyboardLayout::Compact75_82 => "75%（82 键）",
            KeyboardLayout::Compact75_81 => "75%（81 键）",
            KeyboardLayout::Compact65 => "65% 紧凑",
            KeyboardLayout::Compact60 => "60% 极简",
        }
    }

    /// 未知名字返回 `None`。
    pub fn parse(s: &str) -> Option<Self> {
        let trimmed = s.trim();
        if trimmed.eq_ignore_ascii_case("compact_75") {
            return Some(KeyboardLayout::Compact75_81);
        }
        Self::ALL
            .into_iter()
            .find(|p| p.as_str().eq_ignore_ascii_case(trimmed))
    }

    /// 在 `ALL` 中的序号（0–7）。
    pub fn index(self) -> usize {
        Self::ALL.iter().position(|p| *p == self).unwrap_or(0)
    }

    /// 按下拉框序号还原，越界时回落默认。
    pub fn from_index(i: usize) -> Self {
        Self::ALL.get(i).copied().unwrap_or_default()
    }
}

lenient_str_enum!(AccentPreset);
lenient_str_enum!(ThemeMode);
lenient_str_enum!(KeyboardLayout);
lenient_str_enum!(FontSize);

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Appearance {
    pub accent: AccentPreset,
    pub theme: ThemeMode,
    pub keyboard_layout: KeyboardLayout,
    /// 自定义强调色（`#RRGGBB`）；`Some` 时覆盖预设强调色。
    pub custom_accent: Option<String>,
    /// 自定义界面字体家族名；`None` 时使用内置默认字体。
    pub font_family: Option<String>,
    pub font_size: FontSize,
}

/// 解析 6 位十六进制颜色（支持 `#RRGGBB` 或 `RRGGBB`，大小写不敏感）。
pub fn parse_hex_color(s: &str) -> Option<(u8, u8, u8)> {
    let hex = s.trim().strip_prefix('#').unwrap_or(s.trim());
    if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
    let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
    let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
    Some((r, g, b))
}

/// 格式化 RGB 为规范的大写 `#RRGGBB`。
pub fn format_hex_color((r, g, b): (u8, u8, u8)) -> String {
    format!("#{r:02X}{g:02X}{b:02X}")
}

// ---------------------------------------------------------------- 记录

/// 手柄统计的启用模式（仅影响侧边栏入口与 XInput 后台采集，不删除已有历史数据）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum GamepadMode {
    /// 自动（默认）：已有历史手柄记录或已连接 XInput 手柄时显示入口；后台按需探测连接
    #[default]
    Auto,
    /// 始终开启：始终显示入口并启用后台采集
    On,
    /// 关闭：隐藏侧边栏入口并停止后台 XInput 探测与采集
    Off,
}

impl GamepadMode {
    pub const ALL: [GamepadMode; 3] = [GamepadMode::Auto, GamepadMode::On, GamepadMode::Off];

    pub fn as_str(self) -> &'static str {
        match self {
            GamepadMode::Auto => "auto",
            GamepadMode::On => "on",
            GamepadMode::Off => "off",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            GamepadMode::Auto => "自动",
            GamepadMode::On => "始终开启",
            GamepadMode::Off => "关闭",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|m| m.as_str().eq_ignore_ascii_case(s.trim()))
    }

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|m| *m == self).unwrap_or(0)
    }

    pub fn from_index(i: usize) -> Self {
        Self::ALL.get(i).copied().unwrap_or_default()
    }

    /// 后台是否启用 XInput 探测与采集。
    pub fn collects(self) -> bool {
        !matches!(self, GamepadMode::Off)
    }
}
lenient_str_enum!(GamepadMode);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Record {
    /// 一天的起点（本地时间），默认 4:00
    pub day_start_hour: u8,
    pub day_start_minute: u8,
    /// 固定 UTC 偏移（分钟，东为正），省略时跟随系统。
    pub utc_offset_minutes: Option<i32>,
    /// 多少分钟无输入算离开
    pub idle_minutes: u32,
    /// 手柄统计模式：自动（默认）/ 始终开启 / 关闭
    pub gamepad: GamepadMode,
    /// 不记录的应用（exe 名，大小写不敏感，例如 `KeePass.exe`）
    pub excluded_apps: Vec<String>,
    /// 完整快捷键白名单。缺省沿用默认组合，显式空列表表示不统计快捷键。
    #[serde(deserialize_with = "crate::shortcuts::deserialize_list")]
    pub shortcuts: Vec<String>,
    /// 开启后统计 Ctrl / Alt / Win 组合和部分 Shift 功能键，默认仍用白名单。
    pub shortcut_capture_all: bool,
    /// 两份名单独立保存。白名单为空时不记录任何应用。
    pub allowlist_enabled: bool,
    pub allowed_apps: Vec<String>,
    /// 不记录的文件夹：其中的程序及其子目录都不统计（只影响之后的记录，历史保留）
    pub excluded_paths: Vec<String>,
}

impl Default for Record {
    fn default() -> Self {
        Record {
            day_start_hour: 4,
            day_start_minute: 0,
            idle_minutes: 5,
            utc_offset_minutes: None,
            gamepad: GamepadMode::Auto,
            excluded_apps: Vec::new(),
            shortcuts: crate::shortcuts::defaults(),
            shortcut_capture_all: false,
            allowlist_enabled: false,
            allowed_apps: Vec::new(),
            excluded_paths: Vec::new(),
        }
    }
}

impl Record {
    pub fn day_start(&self) -> DayStart {
        DayStart::new(self.day_start_hour, self.day_start_minute)
    }

    /// 离开判定阈值（秒），至少 1 分钟。
    pub fn idle_secs(&self) -> u32 {
        self.idle_minutes.max(1) * 60
    }

    pub fn time_zone(&self) -> ConfiguredTz {
        let fixed = self
            .utc_offset_minutes
            .filter(|m| (-720..=840).contains(m))
            .map(|m| FixedOffset(m * 60));
        ConfiguredTz {
            system: SystemTz,
            fixed,
        }
    }

    pub fn app_list(&self) -> &[String] {
        if self.allowlist_enabled {
            &self.allowed_apps
        } else {
            &self.excluded_apps
        }
    }

    pub fn app_list_mut(&mut self) -> &mut Vec<String> {
        if self.allowlist_enabled {
            &mut self.allowed_apps
        } else {
            &mut self.excluded_apps
        }
    }

    pub fn same_app_filter(&self, other: &Self) -> bool {
        self.allowlist_enabled == other.allowlist_enabled && self.app_list() == other.app_list()
    }

    pub fn is_excluded(&self, exe_name: &str) -> bool {
        self.is_listed(exe_name) != self.allowlist_enabled
    }

    pub fn is_listed(&self, exe_name: &str) -> bool {
        self.app_list()
            .iter()
            .any(|e| e.trim().eq_ignore_ascii_case(exe_name.trim()))
    }

    /// 文件夹规则只过滤之后的采集，不修改历史记录或应用名单。
    pub fn is_excluded_path(&self, exe_path: &str) -> bool {
        if self.excluded_paths.is_empty() {
            return false;
        }
        let path = folder_key(exe_path);
        self.excluded_paths.iter().any(|dir| {
            let dir = folder_key(dir);
            !dir.is_empty()
                && path
                    .strip_prefix(&dir)
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('\\'))
        })
    }
}

/// 选择器保留原始大小写供显示，去重和采集使用相同的目录边界规则。
pub fn same_folder(a: &str, b: &str) -> bool {
    folder_key(a) == folder_key(b)
}

fn folder_key(s: &str) -> String {
    let path = s
        .trim()
        .trim_end_matches(['\\', '/'])
        .replace('/', "\\")
        .to_lowercase();
    if let Some(share) = path.strip_prefix(r"\\?\unc\") {
        format!(r"\\{share}")
    } else if let Some(drive) = path.strip_prefix(r"\\?\") {
        drive.to_owned()
    } else {
        path
    }
}

// ---------------------------------------------------------------- 提醒

/// 本地时刻 `HH:MM`，在 TOML 里写成字符串。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ClockTime {
    pub hour: u8,
    pub minute: u8,
}

impl ClockTime {
    pub const fn new(hour: u8, minute: u8) -> Self {
        ClockTime { hour, minute }
    }

    pub fn parse(s: &str) -> Option<Self> {
        let (h, m) = s.trim().split_once(':')?;
        let (hour, minute): (u8, u8) = (h.parse().ok()?, m.parse().ok()?);
        (hour < 24 && minute < 60).then_some(ClockTime { hour, minute })
    }

    pub fn minutes_of_day(self) -> u32 {
        u32::from(self.hour) * 60 + u32::from(self.minute)
    }
}

impl fmt::Display for ClockTime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:02}:{:02}", self.hour, self.minute)
    }
}

impl Serialize for ClockTime {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for ClockTime {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        ClockTime::parse(&s).ok_or_else(|| serde::de::Error::custom(format!("无效的时间 {s:?}")))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Reminders {
    pub sedentary: Sedentary,
    pub eye: EyeCare,
    pub late_night: LateNight,
    /// 应用额度
    pub app_limits: Vec<AppLimit>,
}

/// 久坐：连续活跃 `minutes` 分钟，中间没有 ≥ `break_minutes` 的离开。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Sedentary {
    pub enabled: bool,
    pub minutes: u32,
    pub break_minutes: u32,
}

impl Default for Sedentary {
    fn default() -> Self {
        Sedentary {
            enabled: true,
            minutes: 50,
            break_minutes: 5,
        }
    }
}

/// 护眼 20-20-20（默认关闭）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct EyeCare {
    pub enabled: bool,
    pub interval_minutes: u32,
    /// 每次看远处多少秒（文案里用）
    pub look_away_secs: u32,
}

impl Default for EyeCare {
    fn default() -> Self {
        EyeCare {
            enabled: false,
            interval_minutes: 20,
            look_away_secs: 20,
        }
    }
}

/// 深夜：过了 `after`（本地时间）仍在使用。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LateNight {
    pub enabled: bool,
    pub after: ClockTime,
}

impl Default for LateNight {
    fn default() -> Self {
        LateNight {
            enabled: true,
            after: ClockTime::new(0, 30),
        }
    }
}

/// 应用每日额度，到 80% 和 100% 各提醒一次。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppLimit {
    /// exe 名（大小写不敏感）
    pub exe_name: String,
    pub minutes_per_day: u32,
    pub enabled: bool,
}

impl Default for AppLimit {
    fn default() -> Self {
        AppLimit {
            exe_name: String::new(),
            minutes_per_day: 60,
            enabled: true,
        }
    }
}

// ---------------------------------------------------------------- 仪式

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Rituals {
    /// 早安卡片
    pub morning: bool,
    /// 收工卡片
    pub wrap_up: bool,
    /// 收工时间：过了这个时间后第一次锁屏触发
    pub wrap_up_after: ClockTime,
    /// 周一早安附带周报入口
    pub weekly_report: bool,
    /// 解锁成就时发一条通知
    pub achievements: bool,
    /// 里程碑卡片（关闭后里程碑成就只发普通 Toast）
    pub milestones: bool,
    /// 节日彩蛋
    pub holidays: bool,
    /// 生日（公历 `MM-DD`，农历加 `lunar:` 或 `lunar-leap:` 前缀），用于节日彩蛋；不填就不触发
    pub birthday: Option<String>,
    /// 前一天没有触发收工卡片时，在早安卡片里补上昨日回顾
    pub recap_missed_wrap_up: bool,
}

impl Default for Rituals {
    fn default() -> Self {
        Rituals {
            morning: true,
            wrap_up: true,
            wrap_up_after: ClockTime::new(18, 0),
            weekly_report: true,
            achievements: true,
            milestones: true,
            holidays: true,
            birthday: None,
            recap_missed_wrap_up: true,
        }
    }
}

// ---------------------------------------------------------------- 免打扰

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Dnd {
    /// 全屏 / 演示 / 游戏时推迟提醒
    pub when_fullscreen: bool,
    /// 遵从系统「专注」模式
    pub follow_focus_assist: bool,
    /// 固定的安静时段
    pub quiet_hours: bool,
    pub quiet_start: ClockTime,
    pub quiet_end: ClockTime,
    /// 推迟的提醒最多等多少分钟，过期就不再弹（避免看完一部电影后弹出两小时前的久坐提醒）
    pub max_defer_minutes: u32,
}

impl Dnd {
    /// 本地时刻（当天第几分钟）是否在安静时段内（支持跨午夜，例如 22:00–8:00）。
    pub fn in_quiet_hours(&self, minute_of_day: u32) -> bool {
        if !self.quiet_hours {
            return false;
        }
        let (a, b) = (
            self.quiet_start.minutes_of_day(),
            self.quiet_end.minutes_of_day(),
        );
        if a <= b {
            (a..b).contains(&minute_of_day)
        } else {
            minute_of_day >= a || minute_of_day < b
        }
    }
}

impl Default for Dnd {
    fn default() -> Self {
        Dnd {
            when_fullscreen: true,
            follow_focus_assist: true,
            quiet_hours: false,
            quiet_start: ClockTime::new(22, 0),
            quiet_end: ClockTime::new(8, 0),
            max_defer_minutes: 30,
        }
    }
}

// ---------------------------------------------------------------- 读写

impl Config {
    pub fn day_start(&self) -> DayStart {
        self.record.day_start()
    }

    pub fn from_toml(s: &str) -> Result<Self, toml::de::Error> {
        toml::from_str(s)
    }

    pub fn to_toml(&self) -> String {
        toml::to_string_pretty(self).unwrap_or_default()
    }

    /// 读取配置。文件不存在返回默认值；格式错误返回 `InvalidData`（调用方一般记日志后用默认值）。
    pub fn load(path: &Path) -> io::Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(s) => Self::from_toml(&s).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Config::default()),
            Err(e) => Err(e),
        }
    }

    /// 读取配置，任何错误都回落到默认值并写日志。
    pub fn load_or_default(path: &Path) -> Self {
        Self::load(path).unwrap_or_else(|e| {
            crate::log_warn!("读取配置失败，使用默认值：{e}");
            Config::default()
        })
    }

    /// 原子写入（临时文件 + 改名）。
    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("toml.tmp");
        std::fs::write(&tmp, self.to_toml())?;
        std::fs::rename(&tmp, path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults() {
        let c = Config::default();
        assert_eq!(c.appearance.accent, AccentPreset::Apricot);
        assert_eq!(c.appearance.theme, ThemeMode::System);
        assert_eq!(c.appearance.keyboard_layout, KeyboardLayout::Full104);
        assert_eq!(c.appearance.custom_accent, None);
        assert_eq!(c.appearance.font_family, None);
        assert_eq!(c.appearance.font_size, FontSize::Normal);
        assert_eq!(c.day_start(), DayStart::new(4, 0));
        assert_eq!(c.record.idle_minutes, 5);
        assert_eq!(c.record.idle_secs(), 300);
        assert!(c.record.excluded_apps.is_empty());
        assert!(c.record.excluded_paths.is_empty());
        assert!(!c.record.allowlist_enabled);
        assert_eq!(c.record.time_zone().fixed, None);
        assert!(c.reminders.sedentary.enabled);
        assert_eq!(c.reminders.sedentary.minutes, 50);
        assert!(!c.reminders.eye.enabled);
        assert_eq!(c.reminders.eye.interval_minutes, 20);
        assert_eq!(c.reminders.late_night.after, ClockTime::new(0, 30));
        assert!(c.reminders.app_limits.is_empty());
        assert!(c.rituals.morning && c.rituals.wrap_up);
        assert!(c.rituals.achievements);
        assert!(c.dnd.when_fullscreen);
        assert_eq!(c.dnd.max_defer_minutes, 30);
        assert!(c.rituals.recap_missed_wrap_up);
        assert_eq!(c.reminders.eye.look_away_secs, 20);
        assert!(!c.sync.enabled);
        assert!(!c.sync.end_to_end);
        assert_eq!(c.sync.provider, SyncProvider::WebDav);
        assert!(c.sync.auto_sync);
        assert!(!c.sync.is_configured());
    }

    #[test]
    fn sync_section_roundtrip_and_lenient_mode() {
        let mut c = Config::default();
        c.sync.enabled = true;
        c.sync.endpoint = "https://dav.example.com/echo".into();
        c.sync.provider = SyncProvider::WebDavCompat;
        c.sync.allow_insecure_tls = true;
        c.sync.profile = "abc".into();
        let text = c.to_toml();
        assert!(text.contains("[sync]"));
        assert!(text.contains("provider = \"webdav_compat\""));
        assert_eq!(Config::from_toml(&text).unwrap(), c);
        let bad = Config::from_toml(
            "[sync]
provider = \"nope\"
",
        )
        .unwrap();
        assert_eq!(bad.sync.provider, SyncProvider::WebDav);
        // 旧配置里的 mode 字段仍能读取
        let legacy = Config::from_toml(
            "[sync]
mode = \"webdav_compat\"
",
        )
        .unwrap();
        assert_eq!(legacy.sync.provider, SyncProvider::WebDavCompat);
        assert_eq!(SyncProvider::ALL.len(), 10);
        assert_eq!(SyncProvider::Ali.label(), "阿里云盘");
    }

    #[test]
    fn quiet_hours_wrap_midnight() {
        let mut d = Dnd::default();
        assert!(!d.in_quiet_hours(23 * 60));
        d.quiet_hours = true;
        assert!(d.in_quiet_hours(23 * 60));
        assert!(d.in_quiet_hours(7 * 60 + 59));
        assert!(!d.in_quiet_hours(8 * 60));
        assert!(!d.in_quiet_hours(12 * 60));
        d.quiet_start = ClockTime::new(12, 0);
        d.quiet_end = ClockTime::new(13, 0);
        assert!(d.in_quiet_hours(12 * 60 + 30));
        assert!(!d.in_quiet_hours(23 * 60));
    }

    #[test]
    fn empty_file_is_default() {
        assert_eq!(Config::from_toml("").unwrap(), Config::default());
    }

    #[test]
    fn missing_fields_use_defaults_and_unknown_are_ignored() {
        let c = Config::from_toml(
            r#"
            future_key = 1
            [appearance]
            accent = "mint"
            shiny = true
            [record]
            day_start_hour = 5
            excluded_apps = ["KeePass.exe"]
            [reminders.late_night]
            after = "01:15"
            [[reminders.app_limits]]
            exe_name = "Game.exe"
            [unknown_section]
            x = "y"
            "#,
        )
        .unwrap();
        assert_eq!(c.appearance.accent, AccentPreset::Mint);
        assert_eq!(c.appearance.theme, ThemeMode::System);
        assert_eq!(c.day_start(), DayStart::new(5, 0));
        assert_eq!(c.record.idle_minutes, 5);
        assert!(c.record.is_excluded("keepass.EXE"));
        assert!(!c.record.is_excluded("code.exe"));
        // 旧配置没有 excluded_paths：用空列表，不报错
        assert!(c.record.excluded_paths.is_empty());
        assert!(!c.record.is_excluded_path(r"C://Windows//notepad.exe"));
        assert!(c.reminders.late_night.enabled);
        assert_eq!(c.reminders.late_night.after, ClockTime::new(1, 15));
        assert_eq!(c.reminders.app_limits[0].minutes_per_day, 60);
        assert_eq!(c.reminders.sedentary, Sedentary::default());
    }

    #[test]
    fn unknown_enum_values_fall_back() {
        let c = Config::from_toml(
            "[appearance]\naccent = \"purple\"\ntheme = \"DARK\"\nkeyboard_layout = \"ergodox\"\nfont_size = \"giant\"",
        )
        .unwrap();
        assert_eq!(c.appearance.accent, AccentPreset::Apricot);
        assert_eq!(c.appearance.theme, ThemeMode::Dark);
        assert_eq!(c.appearance.font_size, FontSize::Normal);
        assert_eq!(c.appearance.keyboard_layout, KeyboardLayout::Full104);
    }

    #[test]
    fn invalid_values_are_errors() {
        assert!(Config::from_toml("[reminders.late_night]\nafter = \"25:00\"").is_err());
        assert!(Config::from_toml("[record]\nidle_minutes = \"five\"").is_err());
    }

    #[test]
    fn toml_roundtrip_and_file_io() {
        let mut c = Config::default();
        c.appearance.accent = AccentPreset::Graphite;
        c.appearance.theme = ThemeMode::Dark;
        c.appearance.keyboard_layout = KeyboardLayout::Compact75_81;
        c.appearance.custom_accent = Some("#6366F1".into());
        c.appearance.font_family = Some("LXGW Bright".into());
        c.appearance.font_size = FontSize::Large;
        c.record.day_start_minute = 30;
        c.record.utc_offset_minutes = Some(345);
        c.record.allowlist_enabled = true;
        c.record.allowed_apps.push("Code.exe".into());
        c.record.excluded_apps = vec!["a.exe".into()];
        c.record.excluded_paths = vec![r"D:\Games".into()];
        c.reminders.app_limits.push(AppLimit {
            exe_name: "b.exe".into(),
            minutes_per_day: 90,
            enabled: false,
        });
        c.rituals.birthday = Some("10-24".into());
        let text = c.to_toml();
        assert!(text.contains("accent = \"graphite\""));
        assert!(text.contains("after = \"00:30\""));
        assert_eq!(Config::from_toml(&text).unwrap(), c);

        let dir = std::env::temp_dir().join(format!("echo-config-test-{}", std::process::id()));
        let path = dir.join("config.toml");
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(Config::load(&path).unwrap(), Config::default());
        c.save(&path).unwrap();
        assert_eq!(Config::load(&path).unwrap(), c);
        std::fs::write(&path, "not = [valid").unwrap();
        assert_eq!(
            Config::load(&path).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(Config::load_or_default(&path), Config::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn excluded_paths_match_folder_and_subdirectories() {
        let r = Record {
            excluded_paths: vec![
                r"D:\Games".into(),
                r"c:/tools/".into(),
                r"\\SERVER\share\keep".into(),
                "   ".into(),
            ],
            ..Record::default()
        };
        assert!(r.is_excluded_path(r"D:\Games\steam.exe"));
        assert!(r.is_excluded_path(r"d:/games/Sub/Deep/game.EXE"));
        assert!(r.is_excluded_path(r"c:\tools\app.exe"));
        assert!(r.is_excluded_path(r"\\SERVER\share\keep\a\b.exe"));
        // 目录边界：前缀相同但不在同一个文件夹里
        assert!(!r.is_excluded_path(r"D:\Games2\steam.exe"));
        assert!(!r.is_excluded_path(r"C:\ToolsOld\app.exe"));
        assert!(!r.is_excluded_path(r"C:\Windows\notepad.exe"));
        assert!(!r.is_excluded_path(""));

        assert!(r.is_excluded_path(r"\\?\D:\Games\game.exe"));
        assert!(r.is_excluded_path(r"\\?\UNC\Server\Share\keep\app.exe"));
        assert!(same_folder(r"D:\Games", "d:/games/"));
        assert!(same_folder(r"D:\Games\\", r"d:\games"));
        assert!(!same_folder(r"D:\Games", r"D:\Games2"));

        let mut r = Record {
            excluded_paths: vec!["C:\\".into()],
            ..Default::default()
        };
        assert!(r.is_excluded_path(r"c:\windows\notepad.exe"));
        assert!(!r.is_excluded_path(r"D:\other\a.exe"));
        r.excluded_paths = vec!["C:".into()];
        assert!(r.is_excluded_path(r"C:\x\y.exe"));
    }

    #[test]
    fn accent_index_matches_design_order() {
        assert_eq!(AccentPreset::Apricot.index(), 0);
        assert_eq!(AccentPreset::Graphite.index(), 5);
        assert_eq!(AccentPreset::parse(" Sky "), Some(AccentPreset::Sky));
    }

    #[test]
    fn keyboard_layout_roundtrip_and_index() {
        for (i, layout) in KeyboardLayout::ALL.into_iter().enumerate() {
            assert_eq!(layout.index(), i);
            assert_eq!(KeyboardLayout::from_index(i), layout);
            assert_eq!(KeyboardLayout::parse(layout.as_str()), Some(layout));
            assert!(!layout.label().is_empty());
        }
        assert_eq!(KeyboardLayout::from_index(99), KeyboardLayout::Full104);
        assert_eq!(
            KeyboardLayout::parse(" COMPACT_65 "),
            Some(KeyboardLayout::Compact65)
        );
        assert_eq!(
            KeyboardLayout::parse("compact_75"),
            Some(KeyboardLayout::Compact75_81)
        );
    }

    #[test]
    fn font_size_roundtrip_and_index() {
        let expected_scales = [
            (FontSize::Small, 0.9),
            (FontSize::Normal, 1.0),
            (FontSize::Large, 1.1),
            (FontSize::ExtraLarge, 1.2),
        ];
        for (i, (size, scale)) in expected_scales.into_iter().enumerate() {
            assert_eq!(FontSize::ALL[i], size);
            assert_eq!(size.index(), i);
            assert_eq!(FontSize::from_index(i), size);
            assert_eq!(FontSize::parse(size.as_str()), Some(size));
            assert!(!size.label().is_empty());
            assert!((size.scale() - scale).abs() < 1e-6);
        }
        assert_eq!(FontSize::from_index(99), FontSize::Normal);
        assert_eq!(FontSize::parse(" EXTRA_LARGE "), Some(FontSize::ExtraLarge));
    }

    #[test]
    fn hex_color_parsing_and_formatting() {
        assert_eq!(parse_hex_color("#6366f1"), Some((0x63, 0x66, 0xF1)));
        assert_eq!(parse_hex_color("  f27a3e "), Some((0xF2, 0x7A, 0x3E)));
        assert_eq!(format_hex_color((0x63, 0x66, 0xF1)), "#6366F1");
        for bad in ["", "#fff", "#12345", "#1234567", "#GGGGGG", "+1+2+3", "red"] {
            assert_eq!(parse_hex_color(bad), None, "{bad}");
        }
    }

    #[test]
    fn gamepad_mode_roundtrip_and_lenient_fallback() {
        for (i, mode) in GamepadMode::ALL.into_iter().enumerate() {
            assert_eq!(mode.index(), i);
            assert_eq!(GamepadMode::from_index(i), mode);
            assert_eq!(GamepadMode::parse(mode.as_str()), Some(mode));
            assert!(!mode.label().is_empty());
        }
        assert_eq!(GamepadMode::default(), GamepadMode::Auto);
        assert!(GamepadMode::Auto.collects());
        assert!(GamepadMode::On.collects());
        assert!(!GamepadMode::Off.collects());
        assert_eq!(GamepadMode::from_index(99), GamepadMode::Auto);
        assert_eq!(GamepadMode::parse(" OFF "), Some(GamepadMode::Off));

        let parsed: Config = toml::from_str("[record]\ngamepad = \"off\"\n").unwrap();
        assert_eq!(parsed.record.gamepad, GamepadMode::Off);
        let fallback: Config = toml::from_str("[record]\ngamepad = \"unknown\"\n").unwrap();
        assert_eq!(fallback.record.gamepad, GamepadMode::Auto);
        let omitted: Config = toml::from_str("[record]\nidle_minutes = 10\n").unwrap();
        assert_eq!(omitted.record.gamepad, GamepadMode::Auto);
    }
}
