//! 第三方历史按原日期和粒度独立保存。绝不写入前台区间、采集表或成就。
//! 解析只读快照；预览和提交共用同一份已清洗数据，提交时再核对冲突。
#[cfg(test)]
mod fixtures;
mod keys;
mod query;
pub(crate) mod store;
mod tai;
#[cfg(test)]
mod tests;

use crate::{config::Record, daytime, import::ImportError, model::InputCounts};
pub use query::{HistoricalInput, Usage, app_icons, calendar, keyboard, link_icon, usage};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;
pub use store::{ArchivedBatch, ArchivedDay, Batch, Change, Preview, Summary, history, undo};
use time::Date;
type Result<T> = std::result::Result<T, ImportError>;
fn invalid(message: impl Into<String>) -> ImportError {
    ImportError::Format(message.into())
}
fn check(ok: bool, message: &str) -> Result<()> {
    if ok { Ok(()) } else { Err(invalid(message)) }
}
fn date(key: &str) -> Result<Date> {
    daytime::parse_day_key(key)
        .filter(|d| {
            d.year() >= 1970
                && *d <= daytime::next_day(time::OffsetDateTime::now_utc().date())
                && daytime::day_key(*d) == key
        })
        .ok_or_else(|| invalid("日期无效或超出范围，请检查源文件"))
}
fn label(s: &str) -> bool {
    s.len() <= 1024 && !s.chars().any(char::is_control)
}
fn valid_count(n: i64) -> bool {
    (0..=i64::from(i32::MAX)).contains(&n)
}
fn valid_input(c: InputCounts) -> bool {
    [c.keys, c.lclick, c.rclick, c.mclick, c.scroll, c.mouse_mm]
        .into_iter()
        .all(valid_count)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Source {
    KeyStats,
    Tai1,
    Tai2,
    TaiCsv,
}
impl Source {
    fn code(self) -> &'static str {
        match self {
            Self::KeyStats => "keystats",
            Self::Tai1 => "tai-1",
            Self::Tai2 => "tai-2",
            Self::TaiCsv => "tai-csv",
        }
    }
    fn from_code(code: &str) -> Option<Self> {
        [Self::KeyStats, Self::Tai1, Self::Tai2, Self::TaiCsv]
            .into_iter()
            .find(|s| s.code() == code)
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::KeyStats => "KeyStats",
            Self::Tai1 => "Tai 1.x",
            Self::Tai2 => "Tai 2.x",
            Self::TaiCsv => "Tai CSV",
        }
    }
    pub fn kind(self) -> &'static str {
        if self == Self::KeyStats {
            "input"
        } else {
            "usage"
        }
    }
    pub fn index(self) -> i32 {
        match self {
            Self::KeyStats => 1,
            Self::Tai1 => 2,
            _ => 3,
        }
    }
}

#[derive(Default, Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct App {
    /// 当前查询所属的来源批次，不接受源文件指定。
    #[serde(skip)]
    pub batch: i64,
    pub name: String,
    pub path: String,
    pub title: String,
    pub category: String,
    pub seconds: i64,
    pub hours: BTreeMap<u8, i64>,
    pub counts: InputCounts,
}
impl App {
    pub fn identity(&self) -> String {
        if self.path.is_empty() {
            self.name.to_lowercase()
        } else {
            self.path.replace('/', "\\").to_lowercase()
        }
    }
    fn excluded(&self, r: &Record) -> bool {
        r.is_excluded(&self.name)
            || (!self.path.is_empty()
                && r.is_excluded(self.path.rsplit(['\\', '/']).next().unwrap_or_default()))
    }
}
fn exe(name: &str) -> String {
    let n = name.trim();
    if n.is_empty() || n.to_ascii_lowercase().ends_with(".exe") {
        n.into()
    } else {
        format!("{n}.exe")
    }
}

#[derive(Default, Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Day {
    input: InputCounts,
    side_back: i64,
    side_forward: i64,
    mouse_units: f64,
    scroll_units: f64,
    keys: BTreeMap<u16, i64>,
    shortcuts: BTreeMap<String, i64>,
    unknown: i64,
    hours: BTreeMap<u8, [i64; 2]>,
    apps: Vec<App>,
}
impl Day {
    fn valid(&self, source: Source) -> bool {
        let input = source == Source::KeyStats;
        valid_input(self.input)
            && [self.side_back, self.side_forward, self.unknown]
                .into_iter()
                .all(valid_count)
            && [self.mouse_units, self.scroll_units]
                .into_iter()
                .all(|v| (0.0..=1e15).contains(&v))
            && self
                .keys
                .iter()
                .all(|(&k, &n)| (1..=255).contains(&k) && valid_count(n))
            && self.shortcuts.iter().all(|(k, &n)| {
                valid_count(n) && crate::shortcuts::Shortcut::parse(k).is_some_and(|s| s.name == *k)
            })
            && self
                .hours
                .iter()
                .all(|(&h, ns)| h < 24 && ns.iter().copied().all(valid_count))
            && (input
                || (self.input.is_zero()
                    && self.keys.is_empty()
                    && self.hours.is_empty()
                    && self.shortcuts.is_empty()))
            && self.apps.iter().all(|a| {
                !a.name.is_empty()
                    && !a.name.contains(['\\', '/'])
                    && label(&a.name)
                    && label(&a.title)
                    && label(&a.category)
                    && a.path.len() <= 32768
                    && !a.path.chars().any(char::is_control)
                    && valid_input(a.counts)
                    && (0..=86400).contains(&a.seconds)
                    && a.hours
                        .iter()
                        .all(|(&h, &s)| h < 24 && (0..=3600).contains(&s))
                    && (a.hours.is_empty() || a.hours.values().sum::<i64>() == a.seconds)
                    && if input {
                        a.seconds == 0
                    } else {
                        a.counts.is_zero()
                    }
            })
    }
    fn all_empty(&self) -> bool {
        self.apps.is_empty()
            && self.input.is_zero()
            && self.keys.is_empty()
            && self.shortcuts.is_empty()
            && self.side_back == 0
            && self.side_forward == 0
            && self.mouse_units == 0.
            && self.scroll_units == 0.
    }
}
pub struct FileData {
    source: Source,
    days: BTreeMap<String, Day>,
    notes: Vec<String>,
    /// 源文件中因重复行上限被裁掉的秒数，单独计入预览的原值。
    clipped: BTreeMap<String, i64>,
    incomplete: BTreeMap<String, usize>,
    // 仅允许从所选 Tai 目录的固定子目录读取真实 PNG。不会执行文件或访问网络。
    icons: BTreeMap<String, Vec<u8>>,
}
impl FileData {
    fn new(source: Source) -> Self {
        Self {
            source,
            days: BTreeMap::new(),
            notes: Vec::new(),
            clipped: BTreeMap::new(),
            incomplete: BTreeMap::new(),
            icons: BTreeMap::new(),
        }
    }
    pub fn source(&self) -> Source {
        self.source
    }
    fn validate(mut self) -> Result<Self> {
        self.days.retain(|_, d| !d.all_empty());
        check(!self.days.is_empty(), "没有可迁移的统计，请检查导出范围")?;
        for (key, d) in &self.days {
            date(key)?;
            check(
                d.valid(self.source),
                "统计值、应用名称或时长异常，请检查文件",
            )?;
        }
        Ok(self)
    }
}
pub enum File {
    Echo(Box<crate::import::PreparedImport>),
    External(FileData),
}

/// 依据签名、表头和内容识别。扩展名只用于文件选择器。
pub fn read(path: &Path) -> Result<File> {
    const LIMIT: u64 = 64 * 1024 * 1024;
    let mut f = std::fs::File::open(path)?;
    check(f.metadata()?.is_file(), "请选择普通文件")?;
    let mut head = [0u8; 16];
    let n = f.read(&mut head)?;
    if n == 16 && &head == b"SQLite format 3\0" {
        return Ok(File::External(tai::database(path)?.validate()?));
    }
    check(
        f.metadata()?.len() <= LIMIT,
        "JSON 或 CSV 超过 64 MiB，请分段导出",
    )?;
    let mut bytes = head[..n].to_vec();
    f.take(LIMIT + 1).read_to_end(&mut bytes)?;
    check(bytes.len() as u64 <= LIMIT, "文件过大，请分段导出")?;
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
    if bytes.iter().find(|b| !b.is_ascii_whitespace()) == Some(&b'{') {
        #[derive(Deserialize)]
        struct Header {
            app: Option<String>,
            version: Option<u32>,
        }
        let h: Header = serde_json::from_slice(bytes)
            .map_err(|e| invalid(format!("无法解析 JSON（第 {} 行），请重新导出", e.line())))?;
        if h.app.as_deref() == Some("Echo") {
            return crate::import::from_slice(bytes)
                .map(Box::new)
                .map(File::Echo);
        }
        check(
            h.version.is_some(),
            "无法识别 JSON，请使用 KeyStats 的导出功能或选择 Echo 导出的 JSON",
        )?;
        Ok(File::External(keys::parse(bytes)?.validate()?))
    } else {
        Ok(File::External(tai::csv_file(bytes)?.validate()?))
    }
}
