//! 「换算」系统：把冷冰冰的计数翻译成人能感受到的东西（PRODUCT 2.2、DESIGN 第 10 节）。
//!
//! - 本文件：换算常量、换算函数、数字 / 时长 / 距离的格式化，以及 `pick_*`（按日期稳定地选一条模板，返回完整句子）；
//! - [`lines`]：按时段的问候语、波波的「今日一句」、报告总结句。
//!
//! 所有换算假设都写在常量的注释里，改数字只改这里。
//! 「稳定」的意思是：同一天、同一个输入，选到的模板永远相同（不会每次刷新界面都换一句）。

pub mod lines;

use time::Date;

// ---------------------------------------------------------------- 换算常量

/// 拼音输入平均每个汉字约 2.5 次按键（含选词的空格 / 数字键和少量退格）。
pub const KEYS_PER_CHAR: f64 = 2.5;
/// 《小王子》中文版正文约 3 万字、约 100 页，按每页 300 字算。
pub const CHARS_PER_PAGE: f64 = 300.0;
/// 一条短微博按 140 字算。
pub const CHARS_PER_WEIBO: f64 = 140.0;
/// 明信片背面按 100 字、方格稿纸按一张 400 字算。
const CHARS_PER_POSTCARD: f64 = 100.0;
const CHARS_PER_SHEET: f64 = 400.0;
/// 一篇中学作文 800 字。
pub const CHARS_PER_ESSAY: f64 = 800.0;
/// 《卡农》钢琴简易版约 1000 个音，按一次按键 = 一个音粗略估算。
pub const NOTES_PER_CANON: f64 = 1000.0;

/// 标准田径场一圈 400 米。
pub const TRACK_LAP_MM: f64 = 400_000.0;
/// 天安门城楼沿中轴线走到午门（故宫博物院南入口）约 600 米。
pub const TIANANMEN_TO_PALACE_MM: f64 = 600_000.0;
/// 标准足球场长度 105 米（国际足联推荐尺寸）。
pub const FOOTBALL_PITCH_MM: f64 = 105_000.0;
/// 散步按一步 70 厘米、每分钟 70 米估算。
const STEP_MM: f64 = 700.0;
const WALK_MM_PER_MINUTE: f64 = 70_000.0;
/// 一辆公交车约 12 米，一节火车车厢约 25 米。
const BUS_MM: f64 = 12_000.0;
const CARRIAGE_MM: f64 = 25_000.0;

/// 浏览器里滚轮一格默认滚动 100 个 CSS 像素；96 DPI 下 1 像素 ≈ 0.2646 毫米，所以一格 ≈ 26.5 毫米。
pub const SCROLL_MM_PER_NOTCH: f64 = 26.5;
/// 一层楼按 3 米算。
pub const FLOOR_HEIGHT_MM: f64 = 3000.0;

/// 一部电影按 2 小时算。
pub const MOVIE_SECS: f64 = 7200.0;
/// 一首歌按 4 分钟算。
pub const SONG_SECS: f64 = 240.0;

// ---------------------------------------------------------------- 换算函数

pub fn chars_typed(keys: i64) -> f64 {
    keys.max(0) as f64 / KEYS_PER_CHAR
}
/// 按键 → 《小王子》页数。
pub fn book_pages(keys: i64) -> f64 {
    chars_typed(keys) / CHARS_PER_PAGE
}
/// 按键 → 写满 140 字的微博条数。
pub fn weibo_posts(keys: i64) -> f64 {
    chars_typed(keys) / CHARS_PER_WEIBO
}
/// 按键 → 800 字作文篇数。
pub fn essays(keys: i64) -> f64 {
    chars_typed(keys) / CHARS_PER_ESSAY
}
/// 按键 → 弹《卡农》的遍数。
pub fn canon_plays(keys: i64) -> f64 {
    keys.max(0) as f64 / NOTES_PER_CANON
}
/// 鼠标毫米 → 400 米操场圈数。
pub fn track_laps(mouse_mm: i64) -> f64 {
    mouse_mm.max(0) as f64 / TRACK_LAP_MM
}
/// 鼠标毫米 → 从天安门走到故宫的次数。
pub fn palace_walks(mouse_mm: i64) -> f64 {
    mouse_mm.max(0) as f64 / TIANANMEN_TO_PALACE_MM
}
/// 鼠标毫米 → 足球场长度的个数。
pub fn football_pitches(mouse_mm: i64) -> f64 {
    mouse_mm.max(0) as f64 / FOOTBALL_PITCH_MM
}
/// 滚轮格数 → 网页的「楼层」高度。
pub fn scroll_floors(notches: i64) -> f64 {
    notches.max(0) as f64 * SCROLL_MM_PER_NOTCH / FLOOR_HEIGHT_MM
}
/// 点击 → 点赞次数（一次点击就是一次点赞的力气）。
pub fn likes(clicks: i64) -> f64 {
    clicks.max(0) as f64
}
/// 屏幕秒数 → 电影部数。
pub fn movies(secs: i64) -> f64 {
    secs.max(0) as f64 / MOVIE_SECS
}
/// 屏幕秒数 → 歌曲首数。
pub fn songs(secs: i64) -> f64 {
    secs.max(0) as f64 / SONG_SECS
}

// ---------------------------------------------------------------- 格式化

/// 换算结果的数字：< 10 保留一位小数（去掉 `.0`），< 1 万取整，≥ 1 万用「万」。
pub fn format_amount(v: f64) -> String {
    let v = if v.is_finite() { v.max(0.0) } else { 0.0 };
    if v < 10.0 {
        let s = format!("{:.1}", v);
        s.strip_suffix(".0").map(str::to_string).unwrap_or(s)
    } else if v < 10_000.0 {
        format!("{}", v.round() as i64)
    } else {
        let w = format!("{:.1}", v / 10_000.0);
        format!("{} 万", w.strip_suffix(".0").unwrap_or(&w))
    }
}

/// 计数：千分位（`12,345`），≥ 100 万用「万」（`123.4 万`）。
pub fn format_count(n: i64) -> String {
    if n.abs() >= 1_000_000 {
        let w = format!("{:.1}", n as f64 / 10_000.0);
        return format!("{} 万", w.strip_suffix(".0").unwrap_or(&w));
    }
    let digits = n.unsigned_abs().to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    if n < 0 { format!("-{out}") } else { out }
}

/// 时长：`3 小时 12 分`、`45 分钟`、`不到 1 分钟`。
pub fn format_duration(secs: i64) -> String {
    let mins = secs.max(0) / 60;
    match (mins / 60, mins % 60) {
        (0, 0) => "不到 1 分钟".to_string(),
        (0, m) => format!("{m} 分钟"),
        (h, 0) => format!("{h} 小时"),
        (h, m) => format!("{h} 小时 {m} 分"),
    }
}

/// 距离（毫米）：`820 m`、`1.3 km`。
pub fn format_distance(mm: i64) -> String {
    let m = mm.max(0) as f64 / 1000.0;
    if m < 1000.0 {
        format!("{} m", m.round() as i64)
    } else {
        let s = format!("{:.1}", m / 1000.0);
        format!("{} km", s.strip_suffix(".0").unwrap_or(&s))
    }
}

// ---------------------------------------------------------------- 稳定选取

/// splitmix64：把相近的种子打散。
fn mix(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

/// 按日期 + 盐值稳定地选一个下标。`len == 0` 时返回 0。
pub fn stable_index(day: Date, salt: u64, len: usize) -> usize {
    if len == 0 {
        return 0;
    }
    let seed = (day.to_julian_day() as i64 as u64)
        .wrapping_mul(31)
        .wrapping_add(salt);
    (mix(seed) % len as u64) as usize
}

/// 每天往后读一句，读完一组再从头来。各组错开起点，不用保存阅读进度。
fn daily<T>(choices: &[T], day: Date, offset: u64) -> &T {
    let len = choices.len();
    let index = day.to_julian_day().rem_euclid(len as i32) as usize;
    &choices[(index + (offset % len as u64) as usize) % len]
}

/// 从模板里按日轮换一条，把 `{n}` 替换成数字。
pub fn pick_template(templates: &[&str], day: Date, salt: u64, n: &str) -> String {
    if templates.is_empty() {
        return String::new();
    }
    daily(templates, day, salt).replace("{n}", n)
}

// 有数据的句子也会用在昨日回顾、周视图和月视图里，时间交给外层说。
// 「够写几张 / 几首」只算完整的份数，页数、路程等近似值可以保留小数。
/// (模板, 换算函数)
type Conv = (&'static str, fn(i64) -> f64);

const KEYS_TEMPLATES: &[Conv] = &[
    ("能写 {n} 条 140 字的微博", |k| {
        weibo_posts(k).floor()
    }),
    ("光写「你好」，能跟我打 {n} 次招呼", |k| {
        (chars_typed(k) / 2.0).floor()
    }),
    ("够写满 {n} 张明信片", |k| {
        (chars_typed(k) / CHARS_PER_POSTCARD).floor()
    }),
    ("换成琴键，够弹 {n} 遍《卡农》", |k| {
        canon_plays(k).floor()
    }),
    ("一行写 20 个字，能写满 {n} 行", |k| {
        (chars_typed(k) / 20.0).floor()
    }),
    ("差不多能打 {n} 页《小王子》", book_pages),
    ("写五言绝句的话，够写 {n} 首", |k| {
        (chars_typed(k) / 20.0).floor()
    }),
    ("写成一封信，差不多 {n} 个字", |k| {
        chars_typed(k).round()
    }),
    ("够填满 {n} 张方格稿纸", |k| {
        (chars_typed(k) / CHARS_PER_SHEET).floor()
    }),
    ("写成日记，大约有 {n} 页", book_pages),
    ("一键一个音，能弹出 {n} 个音符", |k| k as f64),
];
const MOUSE_TEMPLATES: &[Conv] = &[
    ("跟着鼠标，咱俩绕了操场 {n} 圈", track_laps),
    ("要是一起散步，能聊上 {n} 分钟", |mm| {
        (mm as f64 / WALK_MM_PER_MINUTE).floor()
    }),
    ("把路拉直，约有 {n} 辆公交车长", |mm| {
        mm as f64 / BUS_MM
    }),
    ("小小一张鼠标垫，走出了 {n} 米", |mm| {
        mm as f64 / 1000.0
    }),
    ("够从天安门走到故宫 {n} 趟", |mm| {
        palace_walks(mm).floor()
    }),
    ("换到 50 米泳池，能游 {n} 趟", |mm| {
        (mm as f64 / 50_000.0).floor()
    }),
    ("差不多有 {n} 个足球场那么长", football_pitches),
    ("放到百米跑道上，能跑 {n} 趟", |mm| {
        (mm as f64 / 100_000.0).floor()
    }),
    ("沿站台走，约能走过 {n} 节车厢", |mm| {
        mm as f64 / CARRIAGE_MM
    }),
    ("走了 {n} 米，还没离开桌面", |mm| {
        mm as f64 / 1000.0
    }),
];
const SCROLL_TEMPLATES: &[&str] = &[
    "滚过的页面接起来，有 {n} 层楼高",
    "这趟电梯，坐了差不多 {n} 层楼",
    "这么一滑，滑过了约 {n} 层楼",
    "要是爬楼梯，咱俩爬了 {n} 层楼",
    "把网页当卷轴，能挂 {n} 层楼高",
    "滚轮带着我，上上下下 {n} 层楼",
];
const CLICK_TEMPLATES: &[&str] = &[
    "咔哒，陪你数到第 {n} 下了",
    "换成快门，能拍 {n} 张照片",
    "这 {n} 下，借我一下给你点赞",
    "要是翻书，已经翻过 {n} 页了",
    "够捏破泡泡纸上 {n} 个小泡泡",
    "跟着你的鼠标，打了 {n} 拍",
    "一下一颗，能点亮 {n} 颗星星",
    "换支圆珠笔，能咔哒 {n} 声",
    "攒了 {n} 个赞，都送给你",
    "一下盖个章，能盖 {n} 个小印子",
    "要是按门铃，我得跑 {n} 趟",
    "挨个点歌，能点上 {n} 首",
];

/// 不足一个单位时改用更小的比喻，避免「0 页」「0.1 趟」。
fn pick_fn(templates: &[Conv], v: i64, day: Date, offset: u64) -> Option<String> {
    let (t, f) = daily(templates, day, offset);
    let amount = f(v);
    (amount >= 1.0).then(|| t.replace("{n}", &format_amount(amount)))
}

/// 按键换算成一句话。只根据次数估算能写多少字。
pub fn pick_keys(keys: i64, day: Date) -> String {
    if keys <= 0 {
        return daily(
            &["键盘今天还在休息", "键盘上还静悄悄的", "键盘还没开口"],
            day,
            1,
        )
        .to_string();
    }
    if keys < 5 {
        return daily(
            &["嗒，键盘醒了", "听见键盘打招呼了", "第一声，像在敲门"],
            day,
            1,
        )
        .to_string();
    }
    pick_fn(KEYS_TEMPLATES, keys, day, 1).unwrap_or_else(|| {
        pick_template(
            &[
                "写在便签上，大约 {n} 个字",
                "换成铅笔，能写 {n} 个字",
                "够在纸上写下 {n} 个字",
            ],
            day,
            1,
            &format_amount(chars_typed(keys).floor()),
        )
    })
}

/// 鼠标距离换算成一句话。
pub fn pick_mouse(mouse_mm: i64, day: Date) -> String {
    if mouse_mm <= 0 {
        return daily(
            &["鼠标今天还没出门", "鼠标还停在原地", "光标还没迈出第一步"],
            day,
            2,
        )
        .to_string();
    }
    if mouse_mm < 1000 {
        return daily(&["鼠标刚溜达了几步", "光标探了探路", "鼠标刚出门"], day, 2).to_string();
    }
    pick_fn(MOUSE_TEMPLATES, mouse_mm, day, 2).unwrap_or_else(|| {
        pick_template(
            &[
                "陪你走了大约 {n} 步",
                "小小的光标，走了约 {n} 步",
                "换我来走，大概要走 {n} 步",
            ],
            day,
            2,
            &format_amount((mouse_mm as f64 / STEP_MM).round()),
        )
    })
}

/// 滚轮格数换算成一句话（网页楼层）。
pub fn pick_scroll(notches: i64, day: Date) -> String {
    if notches <= 0 {
        return daily(
            &["滚轮今天很安静", "滚轮还没转过", "滚轮也歇一会儿"],
            day,
            3,
        )
        .to_string();
    }
    let floors = scroll_floors(notches);
    if floors < 1.0 {
        return pick_template(
            &[
                "滚过的页面，约有 {n} 厘米长",
                "拿尺子量一量，约 {n} 厘米",
                "手指一拨，滑过约 {n} 厘米",
            ],
            day,
            3,
            &format_amount(notches as f64 * SCROLL_MM_PER_NOTCH / 10.0),
        );
    }
    pick_template(SCROLL_TEMPLATES, day, 3, &format_amount(floors))
}

/// 一次点击换成一声快门、一次翻页，或一个赞。
pub fn pick_clicks(clicks: i64, day: Date) -> String {
    if clicks <= 0 {
        return daily(
            &["还没听见第一声咔哒", "鼠标按键还在歇着", "今天还没点过一下"],
            day,
            4,
        )
        .to_string();
    }
    if clicks == 1 {
        return daily(
            &["咔哒，第一下", "这一声，算打过招呼了", "先给你点个赞"],
            day,
            4,
        )
        .to_string();
    }
    pick_template(CLICK_TEMPLATES, day, 4, &format_count(clicks))
}

/// 屏幕时间换算成一句话（电影 / 歌曲）。
pub fn pick_screen(secs: i64, day: Date) -> String {
    if secs <= 0 {
        return "今天我们还没怎么见面".to_string();
    }
    if songs(secs) < 1.0 {
        return daily(
            &[
                "一首歌还没听完的工夫",
                "才坐了一小会儿",
                "还不到一首歌的时间",
            ],
            day,
            5,
        )
        .to_string();
    }
    if movies(secs) >= 1.0 && day.to_julian_day() % 2 == 0 {
        return pick_template(
            &[
                "够咱俩看完 {n} 部电影",
                "要是在电影院，能等到 {n} 次散场",
                "排个片单，能看完 {n} 部电影",
            ],
            day,
            5,
            &format_amount(movies(secs).floor()),
        );
    }
    pick_template(
        &[
            "够把喜欢的歌听上 {n} 遍",
            "一人挑一首，能一起听 {n} 首歌",
            "排进歌单，差不多有 {n} 首歌",
        ],
        day,
        5,
        &format_amount(songs(secs).floor()),
    )
}

/// 收工和昨日回顾没有统计卡片的标题，补上这句话对应的项目。全为 0 时返回 `None`。
pub fn pick_fun(input: &crate::model::InputCounts, screen_secs: i64, day: Date) -> Option<String> {
    let mut pool = Vec::new();
    if input.keys > 0 {
        pool.push(("按键", pick_keys(input.keys, day)));
    }
    if input.mouse_mm > 0 {
        pool.push(("鼠标里程", pick_mouse(input.mouse_mm, day)));
    }
    if input.scroll > 0 {
        pool.push(("滚轮", pick_scroll(input.scroll, day)));
    }
    if input.clicks() > 0 {
        pool.push(("点击", pick_clicks(input.clicks(), day)));
    }
    if screen_secs > 0 {
        pool.push(("屏幕时间", pick_screen(screen_secs, day)));
    }
    let (label, line) = pool.get(stable_index(day, 6, pool.len()))?;
    Some(format!("{label} · {line}"))
}

#[cfg(test)]
mod tests;
