//! 生成一份演示数据库，用来测试周报 / 月报、成就、日历、热力图等需要长期数据的页面。
//!
//! 写到独立的数据目录（默认 `%LOCALAPPDATA%\Echo-demo`），不碰正式数据；用 `ECHO_DATA_DIR` 指向它启动界面。
//! 一般直接跑 `scripts/demo.ps1`，它会顺带提取本机应用图标并启动界面。
//!
//! ```text
//! cargo run -p echo-core --example demo_data -- [--out DIR] [--days N] [--seed N] [--icons DIR] [--force]
//! cargo run -p echo-core --example demo_data -- --print-paths    # 列出本机存在的应用 exe（给脚本提取图标）
//! ```
//!
//! 数据是按「人」的作息模拟的：工作日白天写代码、查资料、聊天，晚上看视频打游戏，偶尔熬夜；
//! 周末起得晚、娱乐多；偶尔整天不开电脑。成就按天增量评估，解锁时间和通知历史都是真实的先后顺序。
//! 隐私：和正式采集一样只有计数，键码分布是按字母频率合成的，不对应任何真实输入。

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use time::{Date, Duration, OffsetDateTime, Weekday};

use echo_core::config::Config;
use echo_core::daytime::{self, DayStart, SystemTz, TimeZone};
use echo_core::model::*;
use echo_core::notifications as nk;
use echo_core::{Db, achievements, paths};

// ---------------------------------------------------------------- 随机数

/// splitmix64，够用且可复现。
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    /// [0, 1)
    fn f(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
    fn range(&mut self, lo: f64, hi: f64) -> f64 {
        lo + (hi - lo) * self.f()
    }
    fn int(&mut self, lo: i64, hi: i64) -> i64 {
        lo + (self.f() * (hi - lo + 1) as f64) as i64
    }
    fn chance(&mut self, p: f64) -> bool {
        self.f() < p
    }
    /// 期望为 `mean` 的非负整数（四舍五入 + 抖动，足够像泊松）。
    fn count(&mut self, mean: f64) -> i64 {
        if mean <= 0.0 {
            return 0;
        }
        (mean * self.range(0.5, 1.5) + self.f()).floor() as i64
    }
    fn pick<'a, T>(&mut self, items: &'a [(T, f64)]) -> &'a T {
        let total: f64 = items.iter().map(|(_, w)| w).sum();
        let mut x = self.f() * total;
        for (item, w) in items {
            if x < *w {
                return item;
            }
            x -= w;
        }
        &items[items.len() - 1].0
    }
}

// ---------------------------------------------------------------- 应用

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Kind {
    Code,
    Terminal,
    Browser,
    Chat,
    Office,
    Notes,
    Video,
    Game,
    Music,
    Tool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mood {
    Work,
    Evening,
    Weekend,
}

struct AppDef {
    exe: &'static str,
    name: &'static str,
    kind: Kind,
    /// 候选安装位置（`%VAR%` 会展开），第一个存在的作为 exe_path；都不存在就用第一个
    paths: &'static [&'static str],
    /// 三种时段的权重：工作 / 晚上 / 周末
    weight: [f64; 3],
}

const APPS: &[AppDef] = &[
    AppDef {
        exe: "Code.exe",
        name: "Visual Studio Code",
        kind: Kind::Code,
        paths: &[
            r"%LOCALAPPDATA%\Programs\Microsoft VS Code\Code.exe",
            r"%ProgramFiles%\Microsoft VS Code\Code.exe",
        ],
        weight: [30.0, 9.0, 6.0],
    },
    AppDef {
        exe: "WindowsTerminal.exe",
        name: "Windows Terminal",
        kind: Kind::Terminal,
        paths: &[r"%LOCALAPPDATA%\Microsoft\WindowsApps\wt.exe"],
        weight: [10.0, 2.5, 1.5],
    },
    AppDef {
        exe: "chrome.exe",
        name: "Google Chrome",
        kind: Kind::Browser,
        paths: &[
            r"%ProgramFiles%\Google\Chrome\Application\chrome.exe",
            r"%LOCALAPPDATA%\Google\Chrome\Application\chrome.exe",
        ],
        weight: [22.0, 24.0, 24.0],
    },
    AppDef {
        exe: "msedge.exe",
        name: "Microsoft Edge",
        kind: Kind::Browser,
        paths: &[
            r"%ProgramFiles(x86)%\Microsoft\Edge\Application\msedge.exe",
            r"%ProgramFiles%\Microsoft\Edge\Application\msedge.exe",
        ],
        weight: [4.0, 2.0, 2.0],
    },
    AppDef {
        exe: "Weixin.exe",
        name: "微信",
        kind: Kind::Chat,
        paths: &[
            r"%ProgramFiles%\Tencent\Weixin\Weixin.exe",
            r"%ProgramFiles(x86)%\Tencent\WeChat\WeChat.exe",
        ],
        weight: [8.0, 9.0, 10.0],
    },
    AppDef {
        exe: "QQ.exe",
        name: "QQ",
        kind: Kind::Chat,
        paths: &[r"%ProgramFiles%\Tencent\QQNT\QQ.exe"],
        weight: [3.0, 6.0, 6.0],
    },
    AppDef {
        exe: "explorer.exe",
        name: "Windows 资源管理器",
        kind: Kind::Tool,
        paths: &[r"%WINDIR%\explorer.exe"],
        weight: [5.0, 2.5, 3.0],
    },
    AppDef {
        exe: "WINWORD.EXE",
        name: "Microsoft Word",
        kind: Kind::Office,
        paths: &[r"%ProgramFiles%\Microsoft Office\root\Office16\WINWORD.EXE"],
        weight: [4.0, 0.5, 0.8],
    },
    AppDef {
        exe: "Typora.exe",
        name: "Typora",
        kind: Kind::Notes,
        paths: &[r"%ProgramFiles%\Typora\Typora.exe"],
        weight: [4.0, 1.5, 1.0],
    },
    AppDef {
        exe: "Obsidian.exe",
        name: "Obsidian",
        kind: Kind::Notes,
        paths: &[r"%LOCALAPPDATA%\Programs\Obsidian\Obsidian.exe"],
        weight: [3.0, 3.0, 2.0],
    },
    AppDef {
        exe: "Notion.exe",
        name: "Notion",
        kind: Kind::Notes,
        paths: &[r"%LOCALAPPDATA%\Programs\Notion\Notion.exe"],
        weight: [3.0, 1.0, 3.0],
    },
    AppDef {
        exe: "Xmind.exe",
        name: "Xmind",
        kind: Kind::Office,
        paths: &[r"%LOCALAPPDATA%\Programs\Xmind\Xmind.exe"],
        weight: [1.5, 0.3, 0.5],
    },
    AppDef {
        exe: "PotPlayerMini64.exe",
        name: "PotPlayer",
        kind: Kind::Video,
        paths: &[r"%ProgramFiles%\DAUM\PotPlayer\PotPlayerMini64.exe"],
        weight: [0.3, 12.0, 14.0],
    },
    AppDef {
        exe: "YuanShen.exe",
        name: "原神",
        kind: Kind::Game,
        paths: &[r"%ProgramFiles%\Genshin Impact\Genshin Impact Game\YuanShen.exe"],
        weight: [0.0, 12.0, 18.0],
    },
    AppDef {
        exe: "steam.exe",
        name: "Steam",
        kind: Kind::Tool,
        paths: &[r"%ProgramFiles(x86)%\Steam\steam.exe"],
        weight: [0.2, 3.0, 5.0],
    },
    AppDef {
        exe: "cloudmusic.exe",
        name: "网易云音乐",
        kind: Kind::Music,
        paths: &[r"%ProgramFiles%\NetEase\CloudMusic\cloudmusic.exe"],
        weight: [1.0, 3.0, 4.0],
    },
    AppDef {
        exe: "PixPin.exe",
        name: "PixPin",
        kind: Kind::Tool,
        paths: &[r"%LOCALAPPDATA%\Programs\PixPin\PixPin.exe"],
        weight: [1.0, 0.5, 0.5],
    },
    AppDef {
        exe: "notepad.exe",
        name: "记事本",
        kind: Kind::Notes,
        paths: &[r"%WINDIR%\notepad.exe"],
        weight: [1.0, 0.5, 0.3],
    },
];

impl Kind {
    /// 一次停留的秒数范围
    fn stay(self) -> (i64, i64) {
        match self {
            Kind::Code => (240, 2700),
            Kind::Terminal => (40, 600),
            Kind::Browser => (60, 1500),
            Kind::Chat => (30, 480),
            Kind::Office | Kind::Notes => (180, 1800),
            Kind::Video => (900, 3600),
            Kind::Game => (1200, 4800),
            Kind::Music => (20, 180),
            Kind::Tool => (15, 240),
        }
    }

    /// 每分钟的平均键鼠量：键、左键、右键、中键、滚轮格、鼠标毫米
    fn rates(self) -> [f64; 6] {
        match self {
            Kind::Code => [58.0, 2.2, 0.3, 0.02, 7.0, 320.0],
            Kind::Terminal => [34.0, 1.0, 0.4, 0.0, 3.0, 140.0],
            Kind::Browser => [9.0, 6.5, 0.4, 0.15, 26.0, 950.0],
            Kind::Chat => [32.0, 4.0, 0.5, 0.0, 6.0, 420.0],
            Kind::Office => [46.0, 3.5, 0.6, 0.0, 6.0, 380.0],
            Kind::Notes => [38.0, 2.5, 0.3, 0.0, 6.0, 300.0],
            Kind::Video => [0.4, 0.2, 0.0, 0.0, 0.3, 25.0],
            Kind::Game => [72.0, 28.0, 9.0, 0.3, 3.0, 2600.0],
            Kind::Music => [1.0, 5.0, 0.2, 0.0, 4.0, 500.0],
            Kind::Tool => [3.0, 8.0, 1.2, 0.05, 6.0, 1100.0],
        }
    }
}

// ---------------------------------------------------------------- 键码分布

/// 某类输入的键码分布：(vk, 权重)
fn key_profile(kind: Kind) -> Vec<(u8, f64)> {
    // 英文字母频率（写代码）与全拼输入频率（聊天、写文档）
    const EN: &[(u8, f64)] = &[
        (b'E', 12.0),
        (b'T', 9.1),
        (b'A', 8.2),
        (b'O', 7.5),
        (b'I', 7.0),
        (b'N', 6.7),
        (b'S', 6.3),
        (b'R', 6.0),
        (b'H', 4.0),
        (b'L', 4.0),
        (b'D', 4.3),
        (b'C', 2.8),
        (b'U', 2.8),
        (b'M', 2.4),
        (b'F', 2.2),
        (b'P', 1.9),
        (b'G', 1.6),
        (b'W', 1.6),
        (b'Y', 2.0),
        (b'B', 1.5),
        (b'V', 1.0),
        (b'K', 0.8),
        (b'X', 0.4),
        (b'J', 0.2),
        (b'Q', 0.1),
        (b'Z', 0.1),
    ];
    const PINYIN: &[(u8, f64)] = &[
        (b'I', 11.5),
        (b'A', 10.0),
        (b'N', 10.5),
        (b'E', 8.0),
        (b'U', 7.5),
        (b'H', 7.0),
        (b'G', 6.5),
        (b'O', 5.0),
        (b'Z', 4.0),
        (b'S', 3.5),
        (b'D', 3.5),
        (b'Y', 4.0),
        (b'J', 3.0),
        (b'X', 3.0),
        (b'L', 2.8),
        (b'W', 2.5),
        (b'B', 2.0),
        (b'M', 2.0),
        (b'Q', 2.0),
        (b'T', 1.8),
        (b'C', 1.6),
        (b'G', 1.0),
        (b'R', 0.8),
        (b'F', 0.8),
        (b'K', 0.6),
        (b'P', 0.6),
    ];
    const SPACE: u8 = 0x20;
    const BACK: u8 = 0x08;
    const ENTER: u8 = 0x0D;
    const TAB: u8 = 0x09;
    const ESC: u8 = 0x1B;
    const LSHIFT: u8 = 0xA0;
    const LCTRL: u8 = 0xA2;
    const LALT: u8 = 0xA4;
    const LWIN: u8 = 0x5B;
    const LEFT: u8 = 0x25;
    const UP: u8 = 0x26;
    const RIGHT: u8 = 0x27;
    const DOWN: u8 = 0x28;
    const DELETE: u8 = 0x2E;

    let mut v: Vec<(u8, f64)> = Vec::new();
    let mut letters = |table: &[(u8, f64)], share: f64| {
        let sum: f64 = table.iter().map(|(_, w)| w).sum();
        for &(k, w) in table {
            v.push((k, w / sum * share));
        }
    };
    match kind {
        Kind::Code | Kind::Terminal => {
            letters(EN, 0.56);
            v.extend([
                (SPACE, 0.11),
                (BACK, 0.07),
                (ENTER, 0.05),
                (TAB, 0.02),
                (LSHIFT, 0.04),
                (LCTRL, 0.04),
                (LALT, 0.005),
                (ESC, 0.006),
                (DELETE, 0.004),
                (LEFT, 0.008),
                (RIGHT, 0.008),
                (UP, 0.01),
                (DOWN, 0.012),
                (0xBA, 0.012), // ;
                (0xBC, 0.01),  // ,
                (0xBE, 0.016), // .
                (0xBF, 0.006), // /
                (0xDB, 0.006), // [
                (0xDD, 0.006), // ]
                (0xDE, 0.008), // '
                (0xBD, 0.006), // -
                (0xBB, 0.007), // =
                (b'0', 0.003),
                (b'1', 0.004),
                (b'2', 0.003),
                (b'3', 0.002),
                (b'8', 0.002),
                (b'9', 0.003),
            ]);
        }
        Kind::Chat | Kind::Office | Kind::Notes => {
            letters(PINYIN, 0.68);
            v.extend([
                (SPACE, 0.14),
                (BACK, 0.075),
                (ENTER, 0.04),
                (LSHIFT, 0.012),
                (LCTRL, 0.02),
                (0xBC, 0.008),
                (0xBE, 0.006),
                (b'1', 0.004),
                (b'2', 0.003),
                (LEFT, 0.002),
                (RIGHT, 0.002),
            ]);
        }
        Kind::Browser => {
            letters(PINYIN, 0.38);
            letters(EN, 0.12);
            v.extend([
                (SPACE, 0.1),
                (BACK, 0.07),
                (ENTER, 0.07),
                (LCTRL, 0.07),
                (LSHIFT, 0.03),
                (TAB, 0.02),
                (ESC, 0.02),
                (UP, 0.015),
                (DOWN, 0.04),
                (0x74, 0.01), // F5
                (b'1', 0.006),
                (b'2', 0.006),
                (0xBE, 0.01),
                (0xBF, 0.008),
            ]);
        }
        Kind::Game => {
            v.extend([
                (b'W', 0.33),
                (b'A', 0.11),
                (b'S', 0.08),
                (b'D', 0.12),
                (SPACE, 0.08),
                (LSHIFT, 0.07),
                (b'E', 0.05),
                (b'Q', 0.04),
                (b'R', 0.02),
                (b'F', 0.03),
                (b'1', 0.015),
                (b'2', 0.015),
                (b'3', 0.012),
                (b'4', 0.01),
                (TAB, 0.006),
                (ESC, 0.008),
                (b'M', 0.004),
                (LALT, 0.006),
            ]);
        }
        Kind::Video | Kind::Music => {
            v.extend([
                (SPACE, 0.48),
                (LEFT, 0.18),
                (RIGHT, 0.24),
                (UP, 0.03),
                (DOWN, 0.03),
                (ESC, 0.04),
            ]);
        }
        Kind::Tool => {
            letters(PINYIN, 0.3);
            v.extend([
                (ENTER, 0.15),
                (BACK, 0.1),
                (LCTRL, 0.1),
                (LWIN, 0.08),
                (ESC, 0.08),
                (DELETE, 0.06),
                (0x71, 0.03), // F2
                (UP, 0.05),
                (DOWN, 0.05),
            ]);
        }
    }
    v
}

// ---------------------------------------------------------------- 一天

struct Session {
    /// 相对日历日 0 点的秒数，可以超过 86400（跨过午夜）
    start: i64,
    end: i64,
    mood: Mood,
}

/// 一天的作息。返回 `None` 表示这天没开电脑。
fn plan_day(date: Date, rng: &mut Rng) -> Option<Vec<Session>> {
    let weekend = daytime::is_weekend(date);
    if rng.chance(if weekend { 0.08 } else { 0.035 }) {
        return None;
    }
    let h = |x: f64| (x * 3600.0) as i64;
    let mut s = Vec::new();
    if weekend {
        let mut t = h(rng.range(9.6, 11.8));
        let end = h(rng.range(22.5, 25.6));
        while t < end {
            let len = h(rng.range(0.8, 2.8));
            let e = (t + len).min(end);
            s.push(Session {
                start: t,
                end: e,
                mood: Mood::Weekend,
            });
            t = e + h(rng.range(0.15, 1.6));
        }
    } else {
        // 上午 → 午休 → 下午（中间有短暂离开）→ 晚饭 → 晚上（可能熬夜）
        let morning = h(rng.range(8.6, 9.6));
        let lunch = h(rng.range(11.9, 12.4));
        let back = lunch + h(rng.range(0.9, 1.4));
        let off = h(rng.range(17.8, 19.4));
        let push_work = |s: &mut Vec<Session>, from: i64, to: i64, rng: &mut Rng| {
            let mut t = from;
            while t < to {
                let e = (t + h(rng.range(0.7, 1.8))).min(to);
                s.push(Session {
                    start: t,
                    end: e,
                    mood: Mood::Work,
                });
                t = e + rng.int(240, 900);
            }
        };
        push_work(&mut s, morning, lunch, rng);
        push_work(&mut s, back, off, rng);
        if rng.chance(0.72) {
            let start = off + h(rng.range(1.0, 2.2));
            let late = rng.chance(0.22);
            let end = if late {
                h(rng.range(24.2, 26.2))
            } else {
                h(rng.range(22.3, 23.8))
            };
            let mut t = start;
            while t < end {
                let e = (t + h(rng.range(0.6, 2.0))).min(end);
                s.push(Session {
                    start: t,
                    end: e,
                    mood: Mood::Evening,
                });
                t = e + rng.int(300, 1500);
            }
        }
    }
    Some(s)
}

// ---------------------------------------------------------------- 生成器

struct Gen<'a> {
    db: &'a mut Db,
    rng: Rng,
    tz: SystemTz,
    start: DayStart,
    now: i64,
    apps: Vec<(AppId, &'static AppDef)>,
    profiles: HashMap<Kind, Vec<(u8, f64)>>,
    notifications: bool,
    stats: Totals,
}

#[derive(Default)]
struct Totals {
    days: usize,
    focus_secs: i64,
    keys: i64,
    unlocked: usize,
}

impl Gen<'_> {
    /// 日历日 `date` 的 0 点之后 `secs` 秒 → unix 秒（按系统时区）。
    fn ts(&self, date: Date, secs: i64) -> i64 {
        let naive = date.midnight().assume_utc().unix_timestamp() + secs;
        naive - i64::from(self.tz.offset_at(naive))
    }

    fn day(&mut self, date: Date) -> echo_core::db::Result<()> {
        let Some(sessions) = plan_day(date, &mut self.rng) else {
            return Ok(());
        };
        let mut batch = FlushBatch::default();
        // (小时, 类型) → 按键数，最后再按类型的键码分布拆开
        let mut hour_keys: HashMap<(i64, Kind), f64> = HashMap::new();
        // 用来算快捷键：每类应用的分钟数、切换次数
        let mut kind_mins: HashMap<Kind, f64> = HashMap::new();
        let mut switches = 0i64;
        let mut first_ts = None;
        let mut last_ts = 0;
        let mut breaks = Vec::new();

        for (i, ses) in sessions.iter().enumerate() {
            let s = self.ts(date, ses.start);
            let e = self.ts(date, ses.end).min(self.now - 60);
            if e <= s {
                break;
            }
            first_ts.get_or_insert(s);
            if i > 0 {
                // 两段之间离开：先 Away
                batch.presence.push(PresenceSpan {
                    start_ts: last_ts,
                    end_ts: s,
                    state: PresenceState::Away,
                });
                breaks.push((last_ts, s));
            }
            batch.presence.push(PresenceSpan {
                start_ts: s,
                end_ts: e,
                state: PresenceState::Active,
            });
            last_ts = e;

            let mood = ses.mood as usize;
            let weights: Vec<(usize, f64)> = self
                .apps
                .iter()
                .enumerate()
                .map(|(i, (_, d))| (i, d.weight[mood]))
                .collect();
            let mut t = s;
            let mut prev = usize::MAX;
            while t < e {
                let mut idx = *self.rng.pick(&weights);
                if idx == prev {
                    idx = *self.rng.pick(&weights);
                }
                prev = idx;
                let (app_id, def) = self.apps[idx];
                let (lo, hi) = def.kind.stay();
                let stay = self.rng.int(lo, hi);
                let end = (t + stay).min(e);
                batch.focus.push(FocusSpan {
                    app_id,
                    start_ts: t,
                    end_ts: end,
                });
                switches += 1;
                *kind_mins.entry(def.kind).or_default() += (end - t) as f64 / 60.0;
                self.stats.focus_secs += end - t;
                self.input(&mut batch, &mut hour_keys, app_id, def.kind, t, end);
                t = end;
            }
        }
        let Some(first_ts) = first_ts else {
            return Ok(());
        };

        // 按小时拆键码
        for ((hour_ts, kind), keys) in hour_keys {
            let profile = &self.profiles[&kind];
            for &(vk, w) in profile {
                let n = (keys * w * self.rng.range(0.85, 1.15)).round() as i64;
                if n > 0 {
                    batch.key_hours.push(KeyHourCount {
                        hour_ts,
                        vk: u16::from(vk),
                        count: n,
                    });
                }
            }
        }

        self.shortcuts(&mut batch, date, &kind_mins, switches, breaks.len());

        // 系统事件：开机、午休锁屏、关机或睡眠
        batch.sys_events.push(SysEvent {
            ts: first_ts - 40,
            kind: SysEventKind::Boot,
        });
        batch.sys_events.push(SysEvent {
            ts: first_ts - 25,
            kind: SysEventKind::DaemonStart,
        });
        for &(a, b) in &breaks {
            if b - a > 1800 {
                batch.sys_events.push(SysEvent {
                    ts: a,
                    kind: SysEventKind::Lock,
                });
                batch.sys_events.push(SysEvent {
                    ts: b,
                    kind: SysEventKind::Unlock,
                });
            }
        }
        if last_ts < self.now - 120 {
            let kind = if self.rng.chance(0.7) {
                SysEventKind::Shutdown
            } else {
                SysEventKind::Sleep
            };
            batch.sys_events.push(SysEvent { ts: last_ts, kind });
        }

        self.db.write_batch(&batch)?;
        self.stats.days += 1;

        if self.notifications {
            self.notify(date, first_ts, last_ts, &sessions)?;
        }

        // 成就：按天增量评估，解锁时间落在当天
        let eval_at = (last_ts + 300).min(self.now);
        let unlocked = achievements::evaluate(self.db, eval_at, self.start, &self.tz)?;
        for u in &unlocked {
            // 演示数据模拟已看完的历史成就，避免首次打开被连续遮挡。
            achievements::acknowledge_celebration(self.db, u.def.id)?;
            self.stats.unlocked += 1;
            if self.notifications {
                nk::log_notification(
                    self.db.conn(),
                    u.unlocked_at,
                    nk::KIND_ACHIEVEMENT,
                    &format!("解锁成就：{}", u.def.name),
                    u.def.description,
                )?;
            }
        }
        Ok(())
    }

    /// `[s, e)` 这段前台时间按分钟生成键鼠计数。
    fn input(
        &mut self,
        batch: &mut FlushBatch,
        hour_keys: &mut HashMap<(i64, Kind), f64>,
        app_id: AppId,
        kind: Kind,
        s: i64,
        e: i64,
    ) {
        let r = kind.rates();
        let mut m = daytime::minute_floor(s);
        while m < e {
            let frac = (e.min(m + 60) - s.max(m)) as f64 / 60.0;
            // 有的分钟只是在看，几乎不动
            let busy = if self.rng.chance(0.18) {
                self.rng.range(0.0, 0.15)
            } else {
                self.rng.range(0.4, 1.7)
            };
            let k = frac * busy;
            let counts = InputCounts {
                keys: self.rng.count(r[0] * k),
                lclick: self.rng.count(r[1] * k),
                rclick: self.rng.count(r[2] * k),
                mclick: self.rng.count(r[3] * k),
                scroll: self.rng.count(r[4] * k),
                mouse_mm: self.rng.count(r[5] * k),
            };
            if !counts.is_zero() {
                self.stats.keys += counts.keys;
                *hour_keys
                    .entry((daytime::local_hour_floor(m, &self.tz), kind))
                    .or_default() += counts.keys as f64;
                batch.input.push(InputMinute {
                    minute_ts: m,
                    app_id,
                    counts,
                });
            }
            m += 60;
        }
    }

    fn shortcuts(
        &mut self,
        batch: &mut FlushBatch,
        date: Date,
        mins: &HashMap<Kind, f64>,
        switches: i64,
        breaks: usize,
    ) {
        let m = |k: Kind| mins.get(&k).copied().unwrap_or(0.0);
        let code = m(Kind::Code) + m(Kind::Terminal) * 0.5;
        let web = m(Kind::Browser);
        let chat = m(Kind::Chat);
        let docs = m(Kind::Office) + m(Kind::Notes);
        let sw = switches as f64;
        let table: [(&str, f64); 28] = [
            (
                "Ctrl+C",
                code * 0.22 + web * 0.07 + chat * 0.04 + docs * 0.12,
            ),
            (
                "Ctrl+V",
                code * 0.28 + web * 0.05 + chat * 0.07 + docs * 0.15,
            ),
            ("Ctrl+X", code * 0.04 + docs * 0.03),
            ("Ctrl+Z", code * 0.13 + docs * 0.09),
            ("Ctrl+Y", code * 0.004 + docs * 0.01),
            ("Ctrl+S", code * 0.45 + docs * 0.12),
            ("Ctrl+A", code * 0.02 + chat * 0.006 + docs * 0.01),
            ("Ctrl+F", code * 0.05 + web * 0.02 + docs * 0.02),
            ("Ctrl+T", web * 0.05),
            ("Ctrl+W", web * 0.08),
            ("Ctrl+N", docs * 0.004 + web * 0.002),
            ("Ctrl+P", code * 0.03),
            ("Ctrl+R", web * 0.02),
            ("Ctrl+Tab", code * 0.02 + web * 0.04),
            ("Ctrl+Shift+T", web * 0.004),
            ("Ctrl+Shift+Z", code * 0.01),
            ("Ctrl+Shift+Esc", 0.03),
            ("Alt+Tab", sw * 0.35),
            ("Alt+F4", sw * 0.04),
            ("Win+D", sw * 0.02),
            ("Win+E", sw * 0.03),
            ("Win+L", breaks as f64 * 0.4),
            ("Win+V", 0.4),
            ("Win+R", 0.25),
            ("Win+I", 0.05),
            ("Win+Tab", 0.1),
            ("Win+Shift+S", 1.2),
            ("Win+.", 0.3),
        ];
        let day = daytime::day_key(date);
        for (combo, mean) in table {
            let n = self.rng.count(mean);
            if n > 0 {
                batch.shortcuts.push(ShortcutCount {
                    day: day.clone(),
                    combo: combo.to_string(),
                    count: n,
                });
            }
        }
    }

    /// 最近两周的通知历史：早安、久坐、护眼、深夜、收尾。
    fn notify(
        &mut self,
        date: Date,
        first: i64,
        last: i64,
        sessions: &[Session],
    ) -> echo_core::db::Result<()> {
        if self.now - first > 14 * 86_400 {
            return Ok(());
        }
        let c = self.db.conn();
        nk::log_notification(
            c,
            first + 30,
            nk::KIND_MORNING,
            "早上好",
            "新的一天开始啦，今天也一起慢慢来",
        )?;
        for ses in sessions {
            let s = self.ts(date, ses.start);
            let e = self.ts(date, ses.end).min(self.now);
            if e - s > 50 * 60 {
                nk::log_notification(
                    c,
                    s + 50 * 60,
                    nk::KIND_SEDENTARY,
                    "歇一会儿吧",
                    "已经陪你坐了 50 分钟，站起来走两步，我在这儿等你",
                )?;
            }
            if e - s > 25 * 60 && self.rng.chance(0.6) {
                nk::log_notification(
                    c,
                    s + 20 * 60,
                    nk::KIND_EYE,
                    "看看远处",
                    "找个 6 米外的地方，看 20 秒",
                )?;
            }
        }
        if last - self.ts(date, 0) > 23 * 3600 + 1800 {
            nk::log_notification(
                c,
                self.ts(date, 23 * 3600 + 1800),
                nk::KIND_LATE_NIGHT,
                "夜深了",
                "已经过了 23:30，记得早点休息",
            )?;
        }
        if last < self.now - 600 && self.rng.chance(0.5) {
            nk::log_notification(
                c,
                last - 300,
                nk::KIND_WRAP_UP,
                "今天辛苦了",
                "今天的回响已经整理好，点开看看吧",
            )?;
        }
        Ok(())
    }
}

// ---------------------------------------------------------------- 入口

struct Args {
    out: PathBuf,
    days: i64,
    seed: u64,
    icons: Option<PathBuf>,
    force: bool,
    print_paths: bool,
}

fn parse_args() -> Result<Args, String> {
    let default_out = std::env::var_os("LOCALAPPDATA")
        .map(|v| PathBuf::from(v).join("Echo-demo"))
        .ok_or("没有 LOCALAPPDATA，请用 --out 指定目录")?;
    let mut a = Args {
        out: default_out,
        days: 200,
        seed: 20_261_212,
        icons: None,
        force: false,
        print_paths: false,
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let mut val = || it.next().ok_or(format!("{arg} 需要一个值"));
        match arg.as_str() {
            "--out" => a.out = PathBuf::from(val()?),
            "--days" => a.days = val()?.parse().map_err(|_| "--days 需要整数")?,
            "--seed" => a.seed = val()?.parse().map_err(|_| "--seed 需要整数")?,
            "--icons" => a.icons = Some(PathBuf::from(val()?)),
            "--force" => a.force = true,
            "--print-paths" => a.print_paths = true,
            "-h" | "--help" => {
                println!(
                    "用法：demo_data [--out DIR] [--days N] [--seed N] [--icons DIR] [--force] [--print-paths]"
                );
                std::process::exit(0);
            }
            other => return Err(format!("不认识的参数：{other}")),
        }
    }
    if !(7..=730).contains(&a.days) {
        return Err("--days 取 7 到 730".into());
    }
    Ok(a)
}

/// 展开 `%VAR%`
fn expand(p: &str) -> PathBuf {
    let mut out = String::new();
    let mut rest = p;
    while let Some(i) = rest.find('%') {
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        match after.find('%') {
            Some(j) => {
                let var = &after[..j];
                out.push_str(&std::env::var(var).unwrap_or_default());
                rest = &after[j + 1..];
            }
            None => {
                out.push_str(&rest[i..]);
                rest = "";
            }
        }
    }
    out.push_str(rest);
    PathBuf::from(out)
}

fn exe_path(def: &AppDef) -> (PathBuf, bool) {
    for p in def.paths {
        let path = expand(p);
        if path.is_file() {
            return (path, true);
        }
    }
    (expand(def.paths[0]), false)
}

fn same_dir(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| {
        std::fs::canonicalize(p)
            .unwrap_or_else(|_| p.to_path_buf())
            .to_string_lossy()
            .trim_end_matches(['\\', '/'])
            .to_lowercase()
    };
    norm(a) == norm(b)
}

fn main() {
    if let Err(e) = run() {
        eprintln!("demo_data：{e}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let args = parse_args()?;

    if args.print_paths {
        for def in APPS {
            if let (path, true) = exe_path(def) {
                println!("{}\t{}", def.exe, path.display());
            }
        }
        return Ok(());
    }

    // 绝不写正式数据目录
    if let Some(base) = std::env::var_os("LOCALAPPDATA")
        && same_dir(&args.out, &PathBuf::from(base).join("Echo"))
    {
        return Err("不能写入正式数据目录 %LOCALAPPDATA%\\Echo，请换一个 --out".into());
    }
    std::fs::create_dir_all(args.out.join(paths::LOGS_DIR))?;
    let db_path = args.out.join(paths::DB_FILE);
    if db_path.exists() {
        if !args.force {
            return Err(format!(
                "{} 已存在，加 --force 覆盖（只删这个演示库）",
                db_path.display()
            )
            .into());
        }
        for suffix in ["", "-wal", "-shm"] {
            let p = args.out.join(format!("{}{suffix}", paths::DB_FILE));
            if p.exists() {
                std::fs::remove_file(&p).map_err(|e| {
                    format!("删除 {} 失败（演示版 Echo 还开着？）：{e}", p.display())
                })?;
            }
        }
    }

    // 配置：沿用目录里已有的，没有就写默认值
    let config_path = args.out.join(paths::CONFIG_FILE);
    let config = Config::load_or_default(&config_path);
    if !config_path.exists() {
        config.save(&config_path)?;
    }
    let start = config.day_start();

    let tz = SystemTz;
    let now = OffsetDateTime::now_utc().unix_timestamp();
    let today = daytime::logical_day(now, start, &tz);
    let first_day = today - Duration::days(args.days - 1);

    let mut db = Db::open(&db_path)?;

    let mut apps = Vec::new();
    let mut with_icon = 0;
    for def in APPS {
        let (path, _) = exe_path(def);
        let icon = args
            .icons
            .as_ref()
            .map(|dir| dir.join(format!("{}.png", def.exe)))
            .and_then(|p| std::fs::read(p).ok());
        with_icon += usize::from(icon.is_some());
        let id = db.ensure_app(
            &NewApp {
                exe_path: path.to_string_lossy().into_owned(),
                exe_name: def.exe.to_string(),
                display_name: Some(def.name.to_string()),
                icon,
            },
            0,
        )?;
        apps.push((id, def));
    }

    // 「相处第 N 天」从第一天算起；欢迎卡片视为已经看过
    let installed = daytime::day_start_ts(first_day, start, &tz) + 5 * 3600;
    db.meta_set("installed_at", &installed.to_string())?;
    db.meta_set(
        echo_core::reminder::card::META_WELCOME,
        &installed.to_string(),
    )?;
    db.conn()
        .execute("UPDATE app SET first_seen = ?1", [installed])?;

    let profiles = [
        Kind::Code,
        Kind::Terminal,
        Kind::Browser,
        Kind::Chat,
        Kind::Office,
        Kind::Notes,
        Kind::Video,
        Kind::Game,
        Kind::Music,
        Kind::Tool,
    ]
    .into_iter()
    .map(|k| (k, key_profile(k)))
    .collect();

    let mut g = Gen {
        db: &mut db,
        rng: Rng(args.seed),
        tz,
        start,
        now,
        apps,
        profiles,
        notifications: true,
        stats: Totals::default(),
    };

    // 按日历日逐天生成；熬夜到凌晨的部分按一天起点仍算在前一天
    let mut d = first_day;
    while d <= today {
        g.day(d)?;
        d = d.next_day().expect("日期溢出");
    }
    let stats = std::mem::take(&mut g.stats);
    drop(g);
    db.conn()
        .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;

    println!("演示数据已写入：{}", db_path.display());
    println!(
        "  {} 天（{} → {}），其中 {} 天有使用记录",
        args.days, first_day, today, stats.days
    );
    println!(
        "  前台时长合计 {:.0} 小时，按键 {} 次，解锁成就 {} 个，应用 {} 个（{} 个带图标）",
        stats.focus_secs as f64 / 3600.0,
        stats.keys,
        stats.unlocked,
        APPS.len(),
        with_icon
    );
    if today.weekday() == Weekday::Monday {
        println!("  今天是周一：上周的周报已经可以看了");
    }
    Ok(())
}
