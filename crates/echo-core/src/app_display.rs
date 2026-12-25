//! 仅用于展示。原始 ID 在查询排除规则、合并实时增量后才映射到主应用。
//! 规则和 app 表由 delete_all_data 在同一个事务清空，避免 ID 复用。

use std::collections::HashMap;

use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::model::{AppId, AppInfo, AppUsage, FocusSpan};
use crate::stats::period::{AppShare, to_shares};
use crate::{Db, db, stats};

const KEY: &str = "app.display.v1";

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayRules {
    aliases: HashMap<AppId, String>,
    // 每个成员只指向一个主应用；不允许嵌套。
    members: HashMap<AppId, AppId>,
}

impl DisplayRules {
    pub fn read(conn: &Connection) -> db::Result<Self> {
        let json: Option<String> = conn
            .query_row("SELECT value FROM meta WHERE key = ?1", [KEY], |row| {
                row.get(0)
            })
            .optional()?;
        match json {
            None => Ok(Self::default()),
            Some(s) => serde_json::from_str(&s).map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(
                    0,
                    rusqlite::types::Type::Text,
                    Box::new(e),
                )
                .into()
            }),
        }
    }

    pub fn primary(&self, id: AppId) -> AppId {
        self.members.get(&id).copied().unwrap_or(id)
    }

    pub fn alias(&self, id: AppId) -> Option<&str> {
        self.aliases.get(&id).map(String::as_str)
    }

    pub fn label<'a>(&'a self, app: &'a AppInfo) -> &'a str {
        self.alias(app.id).unwrap_or_else(|| app.label())
    }

    pub fn can_join(&self, id: AppId, primary: AppId) -> bool {
        id != primary
            && (self.primary(id) == primary
                || (self.primary(id) == id && !self.members.values().any(|&p| p == id)))
    }

    /// 只修改当前一组，成员原来的别名在拆分后仍然有效。
    pub fn save(
        &self,
        db: &Db,
        primary: &AppInfo,
        alias: &str,
        selected: &[&AppInfo],
    ) -> Result<(), &'static str> {
        let alias = alias.trim();
        if alias.chars().count() > 48 || alias.chars().any(char::is_control) {
            return Err("名称限 48 个字符，请勿换行");
        }
        let id = primary.id;
        if self.primary(id) != id || selected.iter().any(|a| !self.can_join(a.id, id)) {
            return Err("请先取消已有合并");
        }

        let mut next = self.clone();
        next.members.retain(|_, p| *p != id);
        next.members.extend(selected.iter().map(|a| (a.id, id)));
        if alias.is_empty() {
            next.aliases.remove(&id);
        } else {
            next.aliases.insert(id, alias.into());
        }

        // 防止编辑期间另一个进程清库并重新分配了相同的 ID。
        const FAILED: &str = "保存失败，请稍后重试";
        const STALE: &str = "应用记录已变化，请重新打开";
        let tx = db.conn().unchecked_transaction().map_err(|_| FAILED)?;
        if Self::read(&tx).map_err(|_| FAILED)? != *self {
            return Err(STALE);
        }
        for app in std::iter::once(primary).chain(selected.iter().copied()) {
            if db.find_app(&app.exe_path).map_err(|_| FAILED)? != Some(app.id) {
                return Err(STALE);
            }
        }
        if next == Self::default() {
            tx.execute("DELETE FROM meta WHERE key = ?1", [KEY])
                .map_err(|_| FAILED)?;
        } else {
            let json = serde_json::to_string(&next).map_err(|_| FAILED)?;
            db.meta_set(KEY, &json).map_err(|_| FAILED)?;
        }
        tx.commit().map_err(|_| FAILED)
    }

    pub fn project_spans(&self, spans: &mut [FocusSpan]) {
        if !self.members.is_empty() {
            for s in spans {
                s.app_id = self.primary(s.app_id);
            }
        }
    }

    pub fn project_usage(&self, apps: &mut Vec<AppUsage>) {
        if self.members.is_empty() {
            return;
        }
        let mut totals = HashMap::new();
        for a in apps.drain(..) {
            *totals.entry(self.primary(a.app_id)).or_insert(0) += a.secs;
        }
        apps.extend(
            totals
                .into_iter()
                .map(|(app_id, secs)| AppUsage { app_id, secs }),
        );
        stats::sort_usage(apps);
    }

    pub fn shares(&self, apps: &[AppShare]) -> Vec<AppShare> {
        let mut usage = apps
            .iter()
            .map(|a| AppUsage {
                app_id: a.app_id,
                secs: a.secs,
            })
            .collect();
        self.project_usage(&mut usage);
        to_shares(&usage)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daytime::DayStart;
    use crate::model::{FlushBatch, NewApp, TimeRange};
    use crate::testutil::*;
    use time::macros::{date, datetime};

    fn java(db: &Db, folder: &str) -> AppInfo {
        let id = db
            .ensure_app(
                &NewApp {
                    exe_path: format!(r"C:\{folder}\javaw.exe"),
                    exe_name: "javaw.exe".into(),
                    display_name: Some("Java".into()),
                    ..Default::default()
                },
                1,
            )
            .unwrap();
        db.app(id).unwrap().unwrap()
    }

    #[test]
    fn group_before_ranking_and_after_exclusions() {
        let mut db = Db::open_in_memory().unwrap();
        let a = java(&db, "one");
        let b = java(&db, "two");
        let c = java(&db, "three");
        let d = java(&db, "four");
        let day = date!(2026 - 12 - 07);
        let start = DayStart::default();
        let first = datetime!(2026-12-07 09:00);
        let last = datetime!(2026-12-08 12:00);
        let range = TimeRange::new(local(first), local(last));
        write(
            &mut db,
            FlushBatch {
                focus: vec![
                    focus(a.id, first, datetime!(2026-12-07 10:00)),
                    focus(
                        b.id,
                        datetime!(2026-12-07 10:00),
                        datetime!(2026-12-07 11:00),
                    ),
                    focus(
                        c.id,
                        datetime!(2026-12-07 12:00),
                        datetime!(2026-12-07 14:00),
                    ),
                ],
                ..Default::default()
            },
        );
        DisplayRules::default()
            .save(&db, &b, "旧别名", &[])
            .unwrap();
        let read = || DisplayRules::read(db.conn()).unwrap();
        read().save(&db, &a, "  Minecraft  ", &[&b, &d]).unwrap();
        write(
            &mut db,
            FlushBatch {
                focus: vec![focus(d.id, datetime!(2026-12-08 11:00), last)],
                ..Default::default()
            },
        );
        let rules = DisplayRules::read(db.conn()).unwrap();
        let mut spans = stats::focus_spans(db.conn(), range).unwrap();
        rules.project_spans(&mut spans);
        assert_eq!(
            spans.iter().map(|s| s.app_id).collect::<Vec<_>>(),
            [a.id, a.id, c.id, a.id]
        );
        let report = || crate::report::weekly_report(db.conn(), day, start, &TZ).unwrap();
        let r = report();
        assert_eq!(r.top_app_names, ["Minecraft", "Java"]);
        assert_eq!(r.top_apps[0].secs, 10800);
        assert_eq!(r.top_apps[0].share, 0.6);
        let extra = crate::report::report_extras(db.conn(), &r, start, &TZ).unwrap();
        assert_eq!(extra.ranking[0].secs, 10800);
        assert_eq!(extra.ranking[0].name, "Minecraft");
        assert_eq!(stats::app_usage(db.conn(), range).unwrap().len(), 4);
        db.set_app_excluded(b.id, true).unwrap();
        assert_eq!(report().total_secs, 14400);
        assert_eq!(report().top_apps[0].secs, 7200);
        db.set_app_excluded(b.id, false).unwrap();
        rules.save(&db, &a, "", &[]).unwrap();
        assert_eq!(report().top_apps.len(), 3);
        let restored = DisplayRules::read(db.conn()).unwrap();
        assert_eq!(restored.label(&a), "Java");
        assert_eq!(restored.label(&b), "旧别名");
        assert_eq!(db.app(a.id).unwrap().unwrap(), a);
    }

    #[test]
    fn reject_nested_groups_stale_edits_and_recycled_ids() {
        let db = Db::open_in_memory().unwrap();
        let a = java(&db, "a");
        let b = java(&db, "b");
        let c = java(&db, "c");
        let initial = DisplayRules::default();
        assert!(initial.save(&db, &a, "a\nb", &[]).is_err());
        initial.save(&db, &a, "A", &[&b]).unwrap();
        assert!(initial.save(&db, &a, "B", &[]).is_err());
        let current = DisplayRules::read(db.conn()).unwrap();
        assert!(current.save(&db, &c, "C", &[&a]).is_err());
        assert!(current.save(&db, &c, "C", &[&b]).is_err());
        crate::export::delete_all_data(&db).unwrap();
        assert_eq!(java(&db, "new").id, a.id);
        assert!(initial.save(&db, &a, "A", &[]).is_err());
        assert_eq!(DisplayRules::read(db.conn()).unwrap(), initial);
    }
}
