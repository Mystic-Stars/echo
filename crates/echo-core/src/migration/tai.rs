use super::*;
use rusqlite::{Connection, OpenFlags};
use std::collections::HashMap;

#[derive(Default)]
struct Rows {
    apps: BTreeMap<i64, App>,
    days: BTreeMap<(String, i64), Bucket>,
    orphan: usize,
    size: usize,
}
#[derive(Default)]
struct Bucket {
    daily: Option<i64>,
    hours: BTreeMap<u8, i64>,
}

impl Rows {
    fn push(&mut self, id: i64, stamp: &str, seconds: i64, hourly: bool) -> Result<()> {
        self.size += 1;
        check(
            self.size <= 3_000_000,
            "应用时段记录超过 300 万行，请按年份导出 CSV",
        )?;
        if seconds == 0 {
            return Ok(());
        }
        check(
            (0..=86400).contains(&seconds),
            "Tai 时长超出一天或为负数，请检查记录",
        )?;
        if !self.apps.contains_key(&id) {
            self.orphan += 1;
            return Ok(());
        }
        let stamp = stamp.trim();
        let raw = stamp
            .get(..10)
            .ok_or_else(|| invalid("无法读取 Tai 日期"))?;
        let day = if raw.as_bytes().get(2) == Some(&b'/') && raw.is_ascii() {
            format!("{}-{}-{}", &raw[6..], &raw[..2], &raw[3..5])
        } else {
            raw.to_owned()
        };
        date(&day)?;
        let slot = self.days.entry((day, id)).or_default();
        if hourly {
            let h = stamp
                .get(11..13)
                .and_then(|h| h.parse::<u8>().ok())
                .filter(|h| *h < 24)
                .ok_or_else(|| invalid("Tai 时段格式无效"))?;
            *slot.hours.entry(h).or_default() += seconds;
        } else {
            *slot.daily.get_or_insert(0) += seconds
        }
        Ok(())
    }
    fn finish(self, source: Source) -> Result<FileData> {
        let mut file = FileData::new(source);
        let mut mismatch = 0;
        let mut capped = 0;
        let mut size = 0usize;
        for ((day, id), mut b) in self.days {
            let mut a = self.apps[&id].clone();
            size += a.name.len() + a.path.len() + a.title.len() + a.category.len() + 200;
            check(size <= 128 * 1024 * 1024, "统计范围太大，请按年份导出 CSV")?;
            let original = b.daily.unwrap_or_else(|| b.hours.values().sum());
            for n in b.hours.values_mut() {
                if *n > 3600 {
                    *n = 3600;
                    capped += 1
                }
            }
            let sum = b.hours.values().sum();
            a.seconds = b.daily.unwrap_or(sum);
            if a.seconds > 86400 {
                a.seconds = 86400;
                capped += 1
            }
            if original > a.seconds {
                *file.clipped.entry(day.clone()).or_default() += original - a.seconds;
            }
            if sum == a.seconds {
                a.hours = b.hours
            } else if !b.hours.is_empty() {
                *file.incomplete.entry(day.clone()).or_default() += 1;
                mismatch += 1
            }
            file.days.entry(day).or_default().apps.push(a);
        }
        if self.orphan > 0 {
            file.notes
                .push(format!("{} 条记录找不到所属应用，已跳过。", self.orphan))
        }
        if mismatch > 0 {
            file.notes.push(format!(
                "{mismatch} 组应用日汇总与小时合计不符，按日汇总保留，省略对应的小时分布。"
            ))
        }
        if capped > 0 {
            file.notes.push(format!(
                "{capped} 个重复汇总超出时段上限，已按每应用每小时 60 分钟、每日 24 小时截断。"
            ))
        }
        file.notes
            .push("按应用汇总时长，日表和小时表只计一次。不会生成前台区间或改变屏幕时间。".into());
        if source == Source::Tai2 {
            file.notes.push("按库中自然日期读取，跳过关联计时、时间线和网站。使用自定义换日时，建议选择 Tai 的每日 CSV。".into());
        } else {
            file.notes
                .push("原记录可能包含同时计时的应用。无法推算精确屏幕时间或切换顺序。".into());
        }
        Ok(file)
    }
}

pub(super) fn csv_file(bytes: &[u8]) -> Result<FileData> {
    let mut reader = csv::ReaderBuilder::new()
        .trim(csv::Trim::All)
        .from_reader(bytes);
    let header = reader
        .headers()
        .map_err(|_| invalid("请选择 UTF-8 编码的 Tai 每日或时段 CSV"))?;
    let fields = header.iter().collect::<Vec<_>>();
    let (hourly, source) = match fields.as_slice() {
        [
            period @ ("日期" | "时段"),
            "应用",
            "描述",
            seconds @ ("时长（秒）" | "时长" | "时长(秒)"),
            "分类",
        ] => (
            *period == "时段",
            if *seconds == "时长" {
                Source::Tai1
            } else {
                Source::TaiCsv
            },
        ),
        [
            period @ ("Date" | "Hour"),
            "App",
            "Description",
            "Seconds",
            "Category",
        ] => (*period == "Hour", Source::TaiCsv),
        _ => {
            return Err(invalid(
                "请选择 KeyStats / Echo 导出 JSON、Tai 数据库或每日、时段 CSV。网站、窗口和时间线文件不支持导入。",
            ));
        }
    };
    let mut rows = Rows::default();
    let mut names = HashMap::new();
    for (i, line) in reader.records().enumerate() {
        let bad = || invalid(format!("Tai CSV 第 {} 条记录的编码、列数或秒数无效", i + 1));
        let row = line.map_err(|_| bad())?;
        let seconds = row[3].parse::<i64>().map_err(|_| bad())?;
        let id = names.len() as i64;
        let id = *names
            .entry((row[1].to_string(), row[2].to_string(), row[4].to_string()))
            .or_insert(id);
        rows.apps.entry(id).or_insert_with(|| App {
            name: exe(&row[1]),
            title: row[2].into(),
            category: row[4].into(),
            ..Default::default()
        });
        rows.push(id, &row[0], seconds, hourly)?;
    }
    rows.finish(source)
}

fn has(c: &Connection, table: &str) -> rusqlite::Result<bool> {
    c.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name=?1 AND rootpage>0)",
        [table],
        |r| r.get(0),
    )
}
pub(super) fn database(path: &Path) -> Result<FileData> {
    let c = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    c.busy_timeout(std::time::Duration::from_secs(2))?;
    c.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF; BEGIN")?;
    let days = has(&c, "DailyLogModels")?;
    let hours = has(&c, "HoursLogModels")?;
    check(
        has(&c, "AppModels")? && (days || hours),
        "数据库缺少 Tai 的应用和时长表，请选择 Data 目录中的 data.db",
    )?;
    let source = if has(&c, "LinkLogModels")?
        || has(&c, "SessionLogModels")?
        || has(&c, "ImportSourceModels")?
    {
        Source::Tai2
    } else {
        Source::Tai1
    };
    let mut rows = Rows::default();
    let mut icons = BTreeMap::new();
    let mut categories = HashMap::new();
    if has(&c, "CategoryModels")? {
        let mut stmt = c.prepare("SELECT ID, Name FROM CategoryModels LIMIT 50000")?;
        for pair in stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, Option<String>>(1)?.unwrap_or_default(),
            ))
        })? {
            let (id, s) = pair?;
            categories.insert(id, s);
        }
    }
    let mut stmt = c.prepare("SELECT * FROM AppModels LIMIT 50001")?;
    let mut apps = stmt.query([])?;
    while let Some(r) = apps.next()? {
        check(rows.apps.len() < 50000, "Tai 应用数量超过限制")?;
        let text = |k: &str| r.get::<_, String>(k).unwrap_or_default();
        let id = r.get::<_, i64>("ID")?;
        let name = text("Name");
        if name.trim().is_empty() {
            continue;
        }
        let alias = text("Alias");
        let category = categories
            .get(&r.get::<_, i64>("CategoryID").unwrap_or_default())
            .cloned()
            .unwrap_or_default();
        let app = App {
            name: exe(&name),
            path: text("File"),
            title: if alias.is_empty() {
                text("Description")
            } else {
                alias
            },
            category,
            ..Default::default()
        };
        let icon = text("IconFile");
        if !icon.is_empty() {
            icons.insert(app.identity(), icon);
        }
        rows.apps.insert(id, app);
    }
    for (present, hourly, sql) in [
        (
            days,
            false,
            "SELECT AppModelID,Date,Time FROM DailyLogModels",
        ),
        (
            hours,
            true,
            "SELECT AppModelID,DataTime,Time FROM HoursLogModels",
        ),
    ] {
        if !present {
            continue;
        }
        let mut stmt = c.prepare(sql)?;
        let mut data = stmt.query([])?;
        while let Some(r) = data.next()? {
            rows.push(r.get(0)?, &r.get::<_, String>(1)?, r.get(2)?, hourly)?;
        }
    }
    c.execute_batch("COMMIT")?;
    let mut file = rows.finish(source)?;
    // 绝不跟随数据库提供的绝对路径、目录联接或文件链接。
    if let Some(data) = path.parent().filter(|p| {
        p.file_name()
            .is_some_and(|n| n.eq_ignore_ascii_case("Data"))
    }) && let Some(root) = data.parent()
    {
        let dir = root.join("AppIcons");
        if dir
            .symlink_metadata()
            .is_ok_and(|m| m.file_type().is_dir() && !m.is_symlink())
        {
            let mut size = 0;
            for (app, raw) in icons {
                if size > 16 * 1024 * 1024 {
                    break;
                }
                let name = raw.rsplit(['\\', '/']).next().unwrap_or_default();
                if name.contains(':') || !name.to_ascii_lowercase().ends_with(".png") {
                    continue;
                }
                let p = dir.join(name);
                if p.symlink_metadata()
                    .is_ok_and(|m| m.is_file() && m.len() <= 256 * 1024)
                    && let Ok(b) = std::fs::read(&p)
                    && b.starts_with(b"\x89PNG\r\n\x1a\n")
                {
                    size += b.len();
                    file.icons.insert(app, b);
                }
            }
        }
    }
    Ok(file)
}
