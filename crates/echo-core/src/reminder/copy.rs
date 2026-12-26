//! 提醒和仪式卡片的文案：波波的口吻，关心而不是命令（DESIGN 第 10 节）。
//!
//! 每类有几条备选，按日期稳定地选一条（同一天同一类提醒说法一致）。

use time::Date;

use super::ReminderKind;
use crate::convert::{format_duration, stable_index};

/// 一条提醒 / 卡片的文字。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub title: String,
    pub body: String,
    /// 按钮文字（界面文案，中性）
    pub button: &'static str,
    /// 波波插画
    pub illustration: &'static str,
}

fn pick<'a>(options: &[&'a str], day: Date, salt: u64) -> &'a str {
    options[stable_index(day, salt, options.len())]
}

/// 提醒的文案。`day` 用来稳定地选句子。
pub fn reminder_message(kind: &ReminderKind, day: Date) -> Message {
    match kind {
        ReminderKind::Sedentary { minutes } => Message {
            title: pick(
                &[
                    "歇一会儿吧",
                    "一起活动一下？",
                    "坐了有一会儿了",
                    "起来透口气？",
                ],
                day,
                300,
            )
            .to_string(),
            body: format!(
                "已经陪你坐了 {}，{}",
                format_duration(i64::from(*minutes) * 60),
                pick(
                    &[
                        "去走两步？我在这儿等你",
                        "要一起去接杯水吗？",
                        "我先伸个懒腰，你来不来？",
                        "要不要去窗边站一会儿？",
                        "趁这会儿转转肩膀吧",
                        "起来走一小圈怎么样？",
                    ],
                    day,
                    301,
                )
            ),
            button: "好的",
            illustration: "bobo-tea",
        },
        ReminderKind::EyeCare => Message {
            title: pick(&["看看远处", "眼睛也歇一歇", "一起看会儿窗外？"], day, 304).to_string(),
            body: pick(
                &[
                    "找个 6 米外的地方，看 20 秒",
                    "让眼睛休息 20 秒，看看远一点的东西",
                    "远处有树吗？看看树梢，歇 20 秒",
                    "挑个远一点的地方，一起看 20 秒吧",
                    "看远处 20 秒，我在这儿等你",
                ],
                day,
                302,
            )
            .to_string(),
            button: "好的",
            illustration: "bobo-glasses",
        },
        ReminderKind::LateNight { after } => Message {
            title: "夜深了".to_string(),
            body: format!(
                "已经过了 {after}，{}",
                pick(
                    &[
                        "要不要先存个档，明天接着来？",
                        "我先裹上毯子陪你",
                        "困了就先睡吧，咱们明天见",
                        "我有点困了，你呢？",
                        "还有事要忙的话，我陪你收个尾",
                        "怕你忘了时间，轻轻提醒一声",
                    ],
                    day,
                    303
                )
            ),
            button: "知道了",
            illustration: "bobo-blanket",
        },
        ReminderKind::AppLimit {
            exe_name,
            limit_minutes,
            used_minutes,
            percent,
        } => {
            let app = exe_name
                .strip_suffix(".exe")
                .or_else(|| exe_name.strip_suffix(".EXE"))
                .unwrap_or(exe_name);
            let used = format_duration(i64::from(*used_minutes) * 60);
            if *percent >= 100 {
                Message {
                    title: format!("{app} 到今天的额度了"),
                    body: format!("今天已经用了 {used}，要不要换件事做做"),
                    button: "知道了",
                    illustration: "bobo-idle",
                }
            } else {
                let left = limit_minutes.saturating_sub(*used_minutes);
                Message {
                    title: format!("{app} 今天用了 {used}"),
                    body: format!("离你给自己定的额度还有 {left} 分钟"),
                    button: "知道了",
                    illustration: "bobo-idle",
                }
            }
        }
    }
}
