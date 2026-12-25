//! 成就（PRODUCT 2.6）：规则写在代码里的静态表 [`ACHIEVEMENTS`]，daemon 每次落盘后调用 [`evaluate`] 增量评估。
//!
//! - 进度和解锁时间存在 `achievement` 表（`progress`、`unlocked_at`）；已解锁的不会重复解锁；
//! - 评估用到的游标存在 `meta["achievements.state"]`（JSON），删除全部数据时一起清掉；
//! - 徽章墙用 [`list_with_progress`]；隐藏成就未解锁时名字和描述显示为「???」。

mod celebrate;
mod eval;

pub use celebrate::{
    META_CELEBRATE, clear_pending_celebrations, pending_celebrations, push_pending_celebrations,
};
pub use eval::{META_STATE, evaluate};

use rusqlite::{Connection, OptionalExtension};

use crate::db::Result;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum AchievementKind {
    /// 累计型：数字慢慢攒到目标
    Cumulative,
    /// 时刻型：某个时刻发生过一次
    Moment,
    /// 习惯型：一段时间里保持某种状态
    Habit,
    /// 隐藏型：解锁时才揭晓
    Hidden,
}

impl AchievementKind {
    pub fn label(self) -> &'static str {
        match self {
            AchievementKind::Cumulative => "累计",
            AchievementKind::Moment => "时刻",
            AchievementKind::Habit => "习惯",
            AchievementKind::Hidden => "隐藏",
        }
    }
}

/// 判定规则（内部用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Rule {
    /// 第一次评估就解锁
    FirstRun,
    TotalKeys,
    TotalClicks,
    TotalScroll,
    /// 鼠标累计米数
    MouseMeters,
    /// 某个快捷键的累计次数
    Shortcut(&'static str),
    /// 两个快捷键都达到目标（进度取较小的那个）
    ShortcutPair(&'static str, &'static str),
    /// 本地时间 `[from, to)`（时）有使用
    UsedBetween(u8, u8),
    /// 本地时间 `[from, to)`（时）开机
    BootBetween(u8, u8),
    /// 单个应用连续专注的分钟数
    FlowMinutes,
    /// 某个工作日的屏幕时长在 (0, 1 小时)
    LightWeekday,
    DaysTogether,
    /// 连续有使用记录的天数
    DayStreak,
    /// 在某个日历日（月, 日）使用过
    UsedOnDate(u8, u8),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AchievementDef {
    /// 稳定 id（存进数据库，不要改）
    pub id: &'static str,
    pub name: &'static str,
    pub description: &'static str,
    pub kind: AchievementKind,
    /// 目标值（时刻型 / 隐藏型多为 1）
    pub target: i64,
    /// 进度的单位（「次」「米」「天」「分钟」），界面显示「12,345 / 1,000,000 次」
    pub unit: &'static str,
    /// 解锁时用的波波插画（`assets/illustrations/<名字>.png`）
    pub illustration: &'static str,
    pub(crate) rule: Rule,
}

#[allow(clippy::too_many_arguments)]
const fn def(
    id: &'static str,
    name: &'static str,
    description: &'static str,
    kind: AchievementKind,
    target: i64,
    unit: &'static str,
    illustration: &'static str,
    rule: Rule,
) -> AchievementDef {
    AchievementDef {
        id,
        name,
        description,
        kind,
        target,
        unit,
        illustration,
        rule,
    }
}

use AchievementKind::{Cumulative as C, Habit as H, Hidden as X, Moment as M};

/// 首批 20 个成就（前 11 个来自 PRODUCT 2.6，「???」对应程序员节）。
#[rustfmt::skip]
pub const ACHIEVEMENTS: &[AchievementDef] = &[
    def("first_echo", "初次回响", "第一次打开 Echo", M, 1, "次", "bobo-wave", Rule::FirstRun),
    def("keys_1m", "千锤百炼", "累计按键 100 万次", C, 1_000_000, "次", "bobo-celebrate", Rule::TotalKeys),
    def("marathon", "跑完马拉松", "鼠标累计移动 42.195 km", C, 42_195, "米", "bobo-celebrate", Rule::MouseMeters),
    def("undo_master", "后悔药大师", "Ctrl+Z 累计 1 万次", C, 10_000, "次", "bobo-surprised", Rule::Shortcut("Ctrl+Z")),
    def("copy_paste", "复制粘贴工程师", "Ctrl+C 与 Ctrl+V 各 1 万次", C, 10_000, "次", "bobo-glasses", Rule::ShortcutPair("Ctrl+C", "Ctrl+V")),
    def("night_owl", "夜猫子", "凌晨 3:00 后仍在使用", M, 1, "次", "bobo-blanket", Rule::UsedBetween(3, 5)),
    def("early_bird", "早鸟", "6:00 前开机", M, 1, "次", "bobo-tea", Rule::BootBetween(4, 6)),
    def("flow", "心流", "单个应用连续专注 2 小时", H, 120, "分钟", "bobo-glasses", Rule::FlowMinutes),
    def("digital_detox", "数字断舍离", "某个工作日活跃时长少于 1 小时", H, 1, "天", "bobo-nap", Rule::LightWeekday),
    def("old_friend", "老朋友", "与 Echo 相处 365 天", C, 365, "天", "bobo-celebrate", Rule::DaysTogether),
    def("programmer_day", "1024", "在 10 月 24 日程序员节和我见面", X, 1, "次", "bobo-glasses", Rule::UsedOnDate(10, 24)),
    // —— 以下是补充的 9 个
    def("keys_10k", "初试身手", "累计按键 1 万次", C, 10_000, "次", "bobo-wave", Rule::TotalKeys),
    def("first_lap", "第一圈", "鼠标累计移动 400 米，绕操场一圈", C, 400, "米", "bobo-idle", Rule::MouseMeters),
    def("hundred_days", "百日之约", "与 Echo 相处 100 天", C, 100, "天", "bobo-celebrate", Rule::DaysTogether),
    def("scroll_100k", "滚滚长江", "滚轮累计滚动 10 万格", C, 100_000, "格", "bobo-surprised", Rule::TotalScroll),
    def("clicks_100k", "点点点", "累计点击 10 万次", C, 100_000, "次", "bobo-idle", Rule::TotalClicks),
    def("save_often", "存档强迫症", "Ctrl+S 累计 1000 次", C, 1_000, "次", "bobo-tea", Rule::Shortcut("Ctrl+S")),
    def("week_streak", "七日之约", "连续 7 天都见面", H, 7, "天", "bobo-wave", Rule::DayStreak),
    def("time_travel", "时光倒流", "用 Ctrl+Shift+T 找回关掉的标签页 100 次", X, 100, "次", "bobo-surprised", Rule::Shortcut("Ctrl+Shift+T")),
    def("new_year", "新年第一声", "在 1 月 1 日和我见面", X, 1, "次", "bobo-celebrate", Rule::UsedOnDate(1, 1)),
];

pub fn find(id: &str) -> Option<&'static AchievementDef> {
    ACHIEVEMENTS.iter().find(|a| a.id == id)
}

/// 解锁时是否弹通知：成就通知开着，并且当前不在免打扰 / 不在场 / 暂停记录。
/// 不弹的时候成就仍然记进「待庆祝」，下次打开界面再播放庆祝动画。
pub fn should_announce(
    cfg: &crate::config::Config,
    now: i64,
    dnd: crate::reminder::DndInput,
    active: bool,
    tz: &dyn crate::daytime::TimeZone,
) -> bool {
    cfg.rituals.achievements && !crate::reminder::dnd_blocked(cfg, now, dnd, active, tz)
}

/// 刚刚解锁的成就（daemon 据此弹 Toast，UI 下次打开时播放庆祝动画）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unlocked {
    pub def: &'static AchievementDef,
    pub unlocked_at: i64,
}

/// 徽章墙的一格。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AchievementStatus {
    pub def: &'static AchievementDef,
    /// 已夹到 `[0, target]`
    pub progress: i64,
    pub unlocked_at: Option<i64>,
}

impl AchievementStatus {
    pub fn is_unlocked(&self) -> bool {
        self.unlocked_at.is_some()
    }

    /// 0–1
    pub fn fraction(&self) -> f64 {
        if self.is_unlocked() {
            return 1.0;
        }
        (self.progress as f64 / self.def.target.max(1) as f64).clamp(0.0, 1.0)
    }

    fn masked(&self) -> bool {
        self.def.kind == AchievementKind::Hidden && !self.is_unlocked()
    }

    /// 界面上显示的名字（隐藏成就未解锁时是「???」）。
    pub fn shown_name(&self) -> &'static str {
        if self.masked() { "???" } else { self.def.name }
    }

    pub fn shown_description(&self) -> &'static str {
        if self.masked() {
            "解锁时才揭晓"
        } else {
            self.def.description
        }
    }
}

/// 读一个成就的 (progress, unlocked_at)。
pub(crate) fn read_row(conn: &Connection, id: &str) -> Result<Option<(i64, Option<i64>)>> {
    Ok(conn
        .query_row(
            "SELECT COALESCE(progress, 0), unlocked_at FROM achievement WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?)
}

/// 徽章墙：全部成就（按静态表顺序）+ 进度 + 解锁时间。
pub fn list_with_progress(conn: &Connection) -> Result<Vec<AchievementStatus>> {
    // 主页入口和成就墙都会读全表。一次读取同一份快照，避免每次切页逐枚查询。
    let mut stmt =
        conn.prepare("SELECT id, COALESCE(progress, 0), unlocked_at FROM achievement")?;
    let saved = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                (row.get::<_, i64>(1)?, row.get(2)?),
            ))
        })?
        .collect::<rusqlite::Result<std::collections::HashMap<_, _>>>()?;
    Ok(ACHIEVEMENTS
        .iter()
        .map(|def| {
            let (progress, unlocked_at) = saved.get(def.id).copied().unwrap_or_default();
            AchievementStatus {
                def,
                progress: progress.clamp(0, def.target),
                unlocked_at,
            }
        })
        .collect())
}

/// 最近解锁的 `n` 个（主页入口卡片用），新的在前。
pub fn recent_unlocked(conn: &Connection, n: usize) -> Result<Vec<Unlocked>> {
    let mut v: Vec<Unlocked> = list_with_progress(conn)?
        .into_iter()
        .filter_map(|s| {
            s.unlocked_at.map(|t| Unlocked {
                def: s.def,
                unlocked_at: t,
            })
        })
        .collect();
    v.sort_by_key(|u| std::cmp::Reverse(u.unlocked_at));
    v.truncate(n);
    Ok(v)
}

#[cfg(test)]
mod tests;
