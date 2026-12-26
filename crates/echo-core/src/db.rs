//! SQLite：schema、迁移、写入。
//!
//! - daemon：[`Db::open`]（读写，自动迁移，WAL），之后每次落盘调用 [`Db::write_batch`]。
//! - UI：[`Db::open_readonly`]，查询见 [`crate::stats`]。
//!
//! 迁移：`meta.schema_version` 记录当前版本；[`MIGRATIONS`] 第 i 项把版本从 i 升到 i+1。
//! 以后改表只能在末尾追加迁移，不要修改已有的迁移。

use std::fmt;
use std::path::Path;
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, OptionalExtension, Transaction, params};

use crate::model::{AppId, AppInfo, FlushBatch, NewApp, PresenceState};

/// 当前 schema 版本（= 迁移个数）。
pub const SCHEMA_VERSION: i64 = MIGRATIONS.len() as i64;

/// 同一应用的两个前台区间间隔不超过这么多秒就合并成一个。
/// daemon 每次落盘会在 now 处切开进行中的区间，下一次落盘接着写，靠这个合并回去。
pub const FOCUS_MERGE_GAP_SECS: i64 = 0;

const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

const MIGRATIONS: &[&str] = &[
    // v1：ARCHITECTURE.md 第 4 节
    r#"
CREATE TABLE app (
  id           INTEGER PRIMARY KEY,
  exe_path     TEXT NOT NULL UNIQUE COLLATE NOCASE,
  exe_name     TEXT NOT NULL,
  display_name TEXT,
  icon         BLOB,
  excluded     INTEGER NOT NULL DEFAULT 0,
  first_seen   INTEGER NOT NULL
);

CREATE TABLE focus_span (
  app_id   INTEGER NOT NULL REFERENCES app(id),
  start_ts INTEGER NOT NULL,
  end_ts   INTEGER NOT NULL
);
CREATE INDEX idx_focus_start ON focus_span(start_ts);

CREATE TABLE presence_span (
  start_ts INTEGER NOT NULL,
  end_ts   INTEGER NOT NULL,
  state    INTEGER NOT NULL
);
CREATE INDEX idx_presence_start ON presence_span(start_ts);

CREATE TABLE input_minute (
  minute_ts INTEGER NOT NULL,
  app_id    INTEGER NOT NULL,
  keys      INTEGER NOT NULL DEFAULT 0,
  lclick    INTEGER NOT NULL DEFAULT 0,
  rclick    INTEGER NOT NULL DEFAULT 0,
  mclick    INTEGER NOT NULL DEFAULT 0,
  scroll    INTEGER NOT NULL DEFAULT 0,
  mouse_mm  INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (minute_ts, app_id)
) WITHOUT ROWID;

CREATE TABLE key_hour (
  hour_ts INTEGER NOT NULL,
  vk      INTEGER NOT NULL,
  count   INTEGER NOT NULL,
  PRIMARY KEY (hour_ts, vk)
) WITHOUT ROWID;

CREATE TABLE shortcut_day (
  day   TEXT NOT NULL,
  combo TEXT NOT NULL,
  count INTEGER NOT NULL,
  PRIMARY KEY (day, combo)
) WITHOUT ROWID;

CREATE TABLE sys_event (ts INTEGER NOT NULL, kind INTEGER NOT NULL);
CREATE INDEX idx_sys_event_ts ON sys_event(ts);

CREATE TABLE achievement (id TEXT PRIMARY KEY, progress INTEGER, unlocked_at INTEGER);
CREATE TABLE ritual_log  (day TEXT NOT NULL, kind TEXT NOT NULL, PRIMARY KEY (day, kind));
"#,
    // v2：通知历史（提醒 / 仪式 / 成就），通知管理页用，见 crate::notifications
    r#"
CREATE TABLE notification_log (
  ts    INTEGER NOT NULL,
  kind  TEXT NOT NULL,
  title TEXT NOT NULL,
  body  TEXT NOT NULL
);
CREATE INDEX idx_notification_ts ON notification_log(ts);
"#,
    // v3：历史汇总与原生时间线隔离。一个来源类型在一个日期只有一份权威汇总。
    r#"
CREATE TABLE import_batch (
  id INTEGER PRIMARY KEY AUTOINCREMENT, source TEXT NOT NULL, created INTEGER NOT NULL,
  report TEXT NOT NULL
);
CREATE TABLE import_day (
  kind TEXT NOT NULL, day TEXT NOT NULL,
  batch INTEGER NOT NULL REFERENCES import_batch(id) ON DELETE CASCADE,
  payload TEXT NOT NULL, PRIMARY KEY (kind, day)
) WITHOUT ROWID;
CREATE INDEX idx_import_batch ON import_day(batch);
CREATE TABLE import_icon (
  batch INTEGER NOT NULL REFERENCES import_batch(id) ON DELETE CASCADE,
  app TEXT NOT NULL, png BLOB NOT NULL, PRIMARY KEY (batch, app)
) WITHOUT ROWID;
"#,
    // v4：多端同步的只读副本（来自其他设备的每日汇总）
    r#"
CREATE TABLE sync_device (
  device    TEXT PRIMARY KEY,
  last_seen INTEGER NOT NULL
);

CREATE TABLE sync_day (
  device    TEXT NOT NULL,
  day       TEXT NOT NULL,
  hash      TEXT NOT NULL,
  layout    TEXT NOT NULL,
  PRIMARY KEY (device, day)
) WITHOUT ROWID;

CREATE TABLE sync_focus (
  device  TEXT NOT NULL,
  day     TEXT NOT NULL,
  app_id  INTEGER NOT NULL REFERENCES app(id) ON DELETE CASCADE,
  start_ts INTEGER NOT NULL,
  end_ts   INTEGER NOT NULL
);
CREATE INDEX idx_sync_focus_start ON sync_focus(start_ts);
CREATE INDEX idx_sync_focus_day ON sync_focus(device, day);

CREATE TABLE sync_input (
  device    TEXT NOT NULL,
  day       TEXT NOT NULL,
  app_id    INTEGER NOT NULL REFERENCES app(id) ON DELETE CASCADE,
  minute_ts INTEGER NOT NULL,
  keys      INTEGER NOT NULL DEFAULT 0,
  lclick    INTEGER NOT NULL DEFAULT 0,
  rclick    INTEGER NOT NULL DEFAULT 0,
  mclick    INTEGER NOT NULL DEFAULT 0,
  scroll    INTEGER NOT NULL DEFAULT 0,
  mouse_mm  INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (device, day, app_id)
) WITHOUT ROWID;
CREATE INDEX idx_sync_input_minute ON sync_input(minute_ts);

CREATE TABLE sync_key_hour (
  device  TEXT NOT NULL,
  day     TEXT NOT NULL,
  hour_ts INTEGER NOT NULL,
  vk      INTEGER NOT NULL,
  count   INTEGER NOT NULL,
  PRIMARY KEY (device, day, hour_ts, vk)
) WITHOUT ROWID;
CREATE INDEX idx_sync_key_hour_ts ON sync_key_hour(hour_ts);

CREATE TABLE sync_shortcut (
  device TEXT NOT NULL,
  day    TEXT NOT NULL,
  combo  TEXT NOT NULL,
  count  INTEGER NOT NULL,
  PRIMARY KEY (device, day, combo)
) WITHOUT ROWID;
CREATE INDEX idx_sync_shortcut_day ON sync_shortcut(day);
"#,
];

#[derive(Debug)]
pub enum DbError {
    Sqlite(rusqlite::Error),
    /// 数据库比程序新（例如降级安装），拒绝打开以免损坏数据。
    SchemaTooNew {
        found: i64,
        supported: i64,
    },
}

impl fmt::Display for DbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DbError::Sqlite(e) => write!(f, "sqlite: {e}"),
            DbError::SchemaTooNew { found, supported } => {
                write!(f, "数据库版本 {found} 比程序支持的 {supported} 新")
            }
        }
    }
}

impl std::error::Error for DbError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            DbError::Sqlite(e) => Some(e),
            DbError::SchemaTooNew { .. } => None,
        }
    }
}

impl From<rusqlite::Error> for DbError {
    fn from(e: rusqlite::Error) -> Self {
        DbError::Sqlite(e)
    }
}

pub type Result<T> = std::result::Result<T, DbError>;

pub struct Db {
    conn: Connection,
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

impl Db {
    /// 读写打开（不存在就创建），设置 WAL / busy_timeout，并自动迁移到 [`SCHEMA_VERSION`]。daemon 用。
    pub fn open(path: &Path) -> Result<Db> {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        Self::setup(Connection::open(path)?)
    }

    /// 内存数据库（测试用）。
    pub fn open_in_memory() -> Result<Db> {
        Self::setup(Connection::open_in_memory()?)
    }

    /// 只读打开（UI 用）。数据库必须已经由 daemon 创建；版本比程序新时返回 [`DbError::SchemaTooNew`]。
    pub fn open_readonly(path: &Path) -> Result<Db> {
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        let db = Db { conn };
        let found = db.schema_version()?;
        if found > SCHEMA_VERSION {
            return Err(DbError::SchemaTooNew {
                found,
                supported: SCHEMA_VERSION,
            });
        }
        Ok(db)
    }

    fn setup(conn: Connection) -> Result<Db> {
        conn.busy_timeout(BUSY_TIMEOUT)?;
        // 内存库不支持 WAL，会返回 "memory"，忽略即可
        let _: String = conn.query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))?;
        conn.execute_batch("PRAGMA synchronous = NORMAL; PRAGMA foreign_keys = ON;")?;
        let mut db = Db { conn };
        db.migrate()?;
        Ok(db)
    }

    pub fn conn(&self) -> &Connection {
        &self.conn
    }

    /// 将外部读数和同一时刻的 SQLite 视图配对。先记下本连接的数据版本，
    /// 再取后台增量、固定读事务。期间其他连接写过就重试，持续繁忙时只读库。
    /// 返回的事务在调用方完成所有汇总前必须保持存活。
    pub fn snapshot_with<T>(
        &self,
        mut fetch: impl FnMut() -> T,
    ) -> Result<(Transaction<'_>, Option<T>)> {
        let version = || {
            self.conn
                .query_row("PRAGMA data_version", [], |r| r.get::<_, i64>(0))
        };
        for _ in 0..2 {
            let before = version()?;
            let value = fetch();
            let tx = self.conn.unchecked_transaction()?;
            // BEGIN DEFERRED 本身不会固定 WAL 快照。
            tx.query_row("SELECT COUNT(*) FROM sqlite_schema", [], |_| Ok(()))?;
            if before == version()? {
                return Ok((tx, Some(value)));
            }
        }
        Ok((self.conn.unchecked_transaction()?, None))
    }

    /// `meta.schema_version`，空库（还没有 meta 表）返回 0。
    pub fn schema_version(&self) -> Result<i64> {
        let has_meta: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='meta')",
            [],
            |r| r.get(0),
        )?;
        if !has_meta {
            return Ok(0);
        }
        Ok(self
            .meta_get("schema_version")?
            .and_then(|v| v.parse().ok())
            .unwrap_or(0))
    }

    fn migrate(&mut self) -> Result<()> {
        let current = self.schema_version()?;
        if current > SCHEMA_VERSION {
            return Err(DbError::SchemaTooNew {
                found: current,
                supported: SCHEMA_VERSION,
            });
        }
        if current == SCHEMA_VERSION {
            return Ok(());
        }
        let tx = self.conn.transaction()?;
        tx.execute_batch("CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT);")?;
        for sql in &MIGRATIONS[current as usize..] {
            tx.execute_batch(sql)?;
        }
        if current == 0 {
            tx.execute(
                "INSERT OR IGNORE INTO meta(key, value) VALUES ('installed_at', ?1)",
                [now_unix().to_string()],
            )?;
        }
        tx.execute(
            "INSERT INTO meta(key, value) VALUES ('schema_version', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [SCHEMA_VERSION.to_string()],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn meta_get(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
            .optional()?)
    }

    pub fn meta_set(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO meta(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [key, value],
        )?;
        Ok(())
    }

    /// 第一次建库的时间（unix 秒），用于「相处第 N 天」。
    pub fn installed_at(&self) -> Result<Option<i64>> {
        Ok(self.meta_get("installed_at")?.and_then(|v| v.parse().ok()))
    }

    // ------------------------------------------------------------ 应用

    /// 按 exe 路径（大小写不敏感）get-or-insert，返回 id。
    /// 已存在时只补上缺失的 display_name / icon，不覆盖已有值。
    /// daemon 应在第一次见到应用时立刻调用，这样 [`crate::ipc::LiveDelta`] 里的 app_id 都是有效的。
    pub fn ensure_app(&self, app: &NewApp, now: i64) -> Result<AppId> {
        self.conn.execute(
            "INSERT INTO app(exe_path, exe_name, display_name, icon, first_seen)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(exe_path) DO UPDATE SET
               display_name = COALESCE(app.display_name, excluded.display_name),
               icon = COALESCE(app.icon, excluded.icon)",
            params![app.exe_path, app.exe_name, app.display_name, app.icon, now],
        )?;
        Ok(self.conn.query_row(
            "SELECT id FROM app WHERE exe_path = ?1",
            [&app.exe_path],
            |r| r.get(0),
        )?)
    }

    pub fn find_app(&self, exe_path: &str) -> Result<Option<AppId>> {
        Ok(self
            .conn
            .query_row("SELECT id FROM app WHERE exe_path = ?1", [exe_path], |r| {
                r.get(0)
            })
            .optional()?)
    }

    pub fn set_app_icon(&self, id: AppId, png: &[u8]) -> Result<()> {
        self.conn
            .execute("UPDATE app SET icon = ?2 WHERE id = ?1", params![id, png])?;
        Ok(())
    }

    pub fn set_app_display_name(&self, id: AppId, name: Option<&str>) -> Result<()> {
        self.conn.execute(
            "UPDATE app SET display_name = ?2 WHERE id = ?1",
            params![id, name],
        )?;
        Ok(())
    }

    pub fn set_app_excluded(&self, id: AppId, excluded: bool) -> Result<()> {
        self.conn.execute(
            "UPDATE app SET excluded = ?2 WHERE id = ?1",
            params![id, excluded],
        )?;
        Ok(())
    }

    pub fn app(&self, id: AppId) -> Result<Option<AppInfo>> {
        Ok(self
            .conn
            .query_row(
                "SELECT id, exe_path, exe_name, display_name, excluded, first_seen
                 FROM app WHERE id = ?1",
                [id],
                row_to_app,
            )
            .optional()?)
    }

    /// 全部应用（不含图标），UI 可以缓存成 id → AppInfo 的表。
    pub fn apps(&self) -> Result<Vec<AppInfo>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, exe_path, exe_name, display_name, excluded, first_seen FROM app ORDER BY id",
        )?;
        let rows = stmt.query_map([], row_to_app)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn app_icon(&self, id: AppId) -> Result<Option<Vec<u8>>> {
        Ok(self
            .conn
            .query_row("SELECT icon FROM app WHERE id = ?1", [id], |r| r.get(0))
            .optional()?
            .flatten())
    }

    // ------------------------------------------------------------ 批量写入

    /// 一个事务写完一批数据：
    /// - focus_span：按开始时间排序后写入；和库里最后一个区间（或本批上一个区间）同应用且相邻时直接延长；
    /// - presence_span：同理，同状态相邻时延长；
    /// - input_minute / key_hour / shortcut_day：UPSERT 累加；
    /// - sys_event：直接插入。
    pub fn write_batch(&mut self, batch: &FlushBatch) -> Result<()> {
        if batch.is_empty() {
            return Ok(());
        }
        let tx = self.conn.transaction()?;
        write_focus(&tx, batch)?;
        write_presence(&tx, batch)?;
        {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO input_minute(minute_ts, app_id, keys, lclick, rclick, mclick, scroll, mouse_mm)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT(minute_ts, app_id) DO UPDATE SET
                   keys = keys + excluded.keys,
                   lclick = lclick + excluded.lclick,
                   rclick = rclick + excluded.rclick,
                   mclick = mclick + excluded.mclick,
                   scroll = scroll + excluded.scroll,
                   mouse_mm = mouse_mm + excluded.mouse_mm",
            )?;
            for m in batch.input.iter().filter(|m| !m.counts.is_zero()) {
                let c = &m.counts;
                stmt.execute(params![
                    m.minute_ts,
                    m.app_id,
                    c.keys,
                    c.lclick,
                    c.rclick,
                    c.mclick,
                    c.scroll,
                    c.mouse_mm
                ])?;
            }
        }
        {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO key_hour(hour_ts, vk, count) VALUES (?1, ?2, ?3)
                 ON CONFLICT(hour_ts, vk) DO UPDATE SET count = count + excluded.count",
            )?;
            for k in batch.key_hours.iter().filter(|k| k.count != 0) {
                stmt.execute(params![k.hour_ts, k.vk, k.count])?;
            }
        }
        {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO shortcut_day(day, combo, count) VALUES (?1, ?2, ?3)
                 ON CONFLICT(day, combo) DO UPDATE SET count = count + excluded.count",
            )?;
            for s in batch.shortcuts.iter().filter(|s| s.count != 0) {
                stmt.execute(params![s.day, s.combo, s.count])?;
            }
        }
        {
            let mut stmt = tx.prepare_cached("INSERT INTO sys_event(ts, kind) VALUES (?1, ?2)")?;
            for e in &batch.sys_events {
                stmt.execute(params![e.ts, e.kind as i64])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    // ------------------------------------------------------------ 仪式

    /// 记录某天某种仪式已触发；返回 `true` 表示这是第一次（应该展示）。
    pub fn mark_ritual(&self, day: &str, kind: &str) -> Result<bool> {
        let n = self.conn.execute(
            "INSERT OR IGNORE INTO ritual_log(day, kind) VALUES (?1, ?2)",
            [day, kind],
        )?;
        Ok(n > 0)
    }
}

fn row_to_app(r: &rusqlite::Row<'_>) -> rusqlite::Result<AppInfo> {
    Ok(AppInfo {
        id: r.get(0)?,
        exe_path: r.get(1)?,
        exe_name: r.get(2)?,
        display_name: r.get(3)?,
        excluded: r.get(4)?,
        first_seen: r.get(5)?,
    })
}

/// 库里或本批中最后一个区间：(rowid, key, start, end)。key 是 app_id 或 presence state。
type LastSpan = Option<(i64, i64, i64, i64)>;

/// 通用的「相邻同 key 则延长，否则插入」写入。
fn write_spans(
    tx: &Transaction<'_>,
    table: &str,
    key_col: &str,
    mut spans: Vec<(i64, i64, i64)>,
    merge_gap: i64,
) -> Result<()> {
    spans.retain(|&(_, s, e)| e > s);
    if spans.is_empty() {
        return Ok(());
    }
    spans.sort_by_key(|&(_, s, _)| s);
    let mut last: LastSpan = tx
        .query_row(
            &format!(
                "SELECT rowid, {key_col}, start_ts, end_ts FROM {table}
                 ORDER BY start_ts DESC, rowid DESC LIMIT 1"
            ),
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let mut update =
        tx.prepare_cached(&format!("UPDATE {table} SET end_ts = ?2 WHERE rowid = ?1"))?;
    let mut insert = tx.prepare_cached(&format!(
        "INSERT INTO {table}({key_col}, start_ts, end_ts) VALUES (?1, ?2, ?3)"
    ))?;
    for (key, start, end) in spans {
        match &mut last {
            Some((rowid, lkey, lstart, lend))
                if *lkey == key && start >= *lstart && start <= *lend + merge_gap =>
            {
                if end > *lend {
                    *lend = end;
                    update.execute(params![*rowid, end])?;
                }
            }
            _ => {
                insert.execute(params![key, start, end])?;
                last = Some((tx.last_insert_rowid(), key, start, end));
            }
        }
    }
    Ok(())
}

fn write_focus(tx: &Transaction<'_>, batch: &FlushBatch) -> Result<()> {
    let spans = batch
        .focus
        .iter()
        .map(|f| (f.app_id, f.start_ts, f.end_ts))
        .collect();
    write_spans(tx, "focus_span", "app_id", spans, FOCUS_MERGE_GAP_SECS)
}

fn write_presence(tx: &Transaction<'_>, batch: &FlushBatch) -> Result<()> {
    let spans = batch
        .presence
        .iter()
        .map(|p| (p.state as i64, p.start_ts, p.end_ts))
        .collect();
    write_spans(tx, "presence_span", "state", spans, FOCUS_MERGE_GAP_SECS)
}

/// 读出全部 presence_span（测试和调试用）。
pub fn presence_spans(conn: &Connection) -> Result<Vec<crate::model::PresenceSpan>> {
    let mut stmt =
        conn.prepare("SELECT start_ts, end_ts, state FROM presence_span ORDER BY start_ts")?;
    let rows = stmt.query_map([], |r| {
        Ok(crate::model::PresenceSpan {
            start_ts: r.get(0)?,
            end_ts: r.get(1)?,
            state: PresenceState::from_i64(r.get(2)?),
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::*;

    fn app(db: &Db, name: &str) -> AppId {
        db.ensure_app(
            &NewApp {
                exe_path: format!("C:\\Apps\\{name}"),
                exe_name: name.into(),
                display_name: None,
                icon: None,
            },
            0,
        )
        .unwrap()
    }

    fn focus_rows(db: &Db) -> Vec<(i64, i64, i64)> {
        let mut stmt = db
            .conn()
            .prepare("SELECT app_id, start_ts, end_ts FROM focus_span ORDER BY start_ts")
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    #[test]
    fn snapshot_retries_flush_race_and_pins_all_queries() {
        let path = std::env::temp_dir().join(format!(
            "echo-snapshot-{}-{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut writer = Db::open(&path).unwrap();
        let id = app(&writer, "a.exe");
        let batch = |s, e| FlushBatch {
            focus: vec![FocusSpan {
                app_id: id,
                start_ts: s,
                end_ts: e,
            }],
            ..Default::default()
        };
        writer.write_batch(&batch(0, 60)).unwrap();
        let reader = Db::open_readonly(&path).unwrap();
        let mut reads = 0;
        let (snapshot, delta) = reader
            .snapshot_with(|| {
                reads += 1;
                if reads == 1 {
                    writer.write_batch(&batch(60, 120)).unwrap();
                    60
                } else {
                    0
                }
            })
            .unwrap();
        assert_eq!(reads, 2);
        assert_eq!(delta, Some(0));
        writer.write_batch(&batch(120, 150)).unwrap();
        assert_eq!(focus_rows(&reader), vec![(id, 0, 120)]);
        drop(snapshot);
        assert_eq!(focus_rows(&reader), vec![(id, 0, 150)]);
        drop(reader);
        drop(writer);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn migrate_creates_schema_and_is_idempotent() {
        let db = Db::open_in_memory().unwrap();
        assert_eq!(db.schema_version().unwrap(), SCHEMA_VERSION);
        assert!(db.installed_at().unwrap().is_some());
        let mut db = db;
        db.migrate().unwrap();
        assert_eq!(db.schema_version().unwrap(), SCHEMA_VERSION);
    }

    #[test]
    fn refuses_newer_schema() {
        let mut db = Db::open_in_memory().unwrap();
        db.meta_set("schema_version", "999").unwrap();
        assert!(matches!(
            db.migrate(),
            Err(DbError::SchemaTooNew { found: 999, .. })
        ));
    }

    #[test]
    fn ensure_app_is_get_or_insert_case_insensitive() {
        let db = Db::open_in_memory().unwrap();
        let a = db
            .ensure_app(
                &NewApp {
                    exe_path: "C:\\X\\Code.exe".into(),
                    exe_name: "Code.exe".into(),
                    display_name: None,
                    icon: None,
                },
                10,
            )
            .unwrap();
        let b = db
            .ensure_app(
                &NewApp {
                    exe_path: "c:\\x\\code.EXE".into(),
                    exe_name: "code.EXE".into(),
                    display_name: Some("Visual Studio Code".into()),
                    icon: Some(vec![1, 2, 3]),
                },
                20,
            )
            .unwrap();
        assert_eq!(a, b);
        let info = db.app(a).unwrap().unwrap();
        assert_eq!(info.first_seen, 10);
        assert_eq!(info.label(), "Visual Studio Code");
        assert_eq!(db.app_icon(a).unwrap(), Some(vec![1, 2, 3]));
        assert_eq!(db.find_app("C:\\X\\CODE.exe").unwrap(), Some(a));
        assert_eq!(db.apps().unwrap().len(), 1);
        db.set_app_excluded(a, true).unwrap();
        assert!(db.app(a).unwrap().unwrap().excluded);
    }

    #[test]
    fn focus_spans_merge_across_batches() {
        let mut db = Db::open_in_memory().unwrap();
        let a = app(&db, "a.exe");
        let b = app(&db, "b.exe");
        let span = |app_id, s, e| FocusSpan {
            app_id,
            start_ts: s,
            end_ts: e,
        };

        // 第一批：a 100–160
        db.write_batch(&FlushBatch {
            focus: vec![span(a, 100, 160)],
            ..Default::default()
        })
        .unwrap();
        // 第二批：a 接着 160–220（落盘切开的同一区间）、b 220–300、a 301–320（间隔 1 秒，但前一个是 b，不合并）
        db.write_batch(&FlushBatch {
            focus: vec![span(b, 220, 300), span(a, 160, 220), span(a, 301, 320)],
            ..Default::default()
        })
        .unwrap();
        // 第三批：a 321–400（中间有 1 秒空白，不得填补）、a 500–510（间隔太大，不合并）、空区间忽略
        db.write_batch(&FlushBatch {
            focus: vec![span(a, 321, 400), span(a, 500, 510), span(b, 600, 600)],
            ..Default::default()
        })
        .unwrap();
        assert_eq!(
            focus_rows(&db),
            vec![
                (a, 100, 220),
                (b, 220, 300),
                (a, 301, 320),
                (a, 321, 400),
                (a, 500, 510)
            ]
        );
    }

    #[test]
    fn presence_spans_merge_by_state() {
        let mut db = Db::open_in_memory().unwrap();
        let p = |s, e, state| PresenceSpan {
            start_ts: s,
            end_ts: e,
            state,
        };
        db.write_batch(&FlushBatch {
            presence: vec![
                p(0, 60, PresenceState::Active),
                p(60, 120, PresenceState::Active),
            ],
            ..Default::default()
        })
        .unwrap();
        db.write_batch(&FlushBatch {
            presence: vec![
                p(120, 400, PresenceState::Away),
                p(400, 500, PresenceState::Active),
            ],
            ..Default::default()
        })
        .unwrap();
        let rows = presence_spans(db.conn()).unwrap();
        assert_eq!(
            rows,
            vec![
                p(0, 120, PresenceState::Active),
                p(120, 400, PresenceState::Away),
                p(400, 500, PresenceState::Active)
            ]
        );
    }

    #[test]
    fn counters_upsert_and_accumulate() {
        let mut db = Db::open_in_memory().unwrap();
        let a = app(&db, "a.exe");
        let c = InputCounts {
            keys: 10,
            lclick: 2,
            rclick: 1,
            mclick: 0,
            scroll: 5,
            mouse_mm: 300,
        };
        let batch = FlushBatch {
            input: vec![
                InputMinute {
                    minute_ts: 60,
                    app_id: a,
                    counts: c,
                },
                InputMinute {
                    minute_ts: 60,
                    app_id: a,
                    counts: c,
                },
            ],
            key_hours: vec![KeyHourCount {
                hour_ts: 0,
                vk: 0x41,
                count: 7,
            }],
            shortcuts: vec![ShortcutCount {
                day: "2026-12-11".into(),
                combo: "Ctrl+C".into(),
                count: 3,
            }],
            sys_events: vec![SysEvent {
                ts: 5,
                kind: SysEventKind::Unlock,
            }],
            ..Default::default()
        };
        db.write_batch(&batch).unwrap();
        db.write_batch(&batch).unwrap();
        let (keys, mm): (i64, i64) = db
            .conn()
            .query_row("SELECT keys, mouse_mm FROM input_minute", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!((keys, mm), (40, 1200));
        let n: i64 = db
            .conn()
            .query_row("SELECT count FROM key_hour", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 14);
        let n: i64 = db
            .conn()
            .query_row("SELECT count FROM shortcut_day", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 6);
        let n: i64 = db
            .conn()
            .query_row("SELECT COUNT(*) FROM sys_event", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 2);
    }

    #[test]
    fn ritual_only_once_per_day() {
        let db = Db::open_in_memory().unwrap();
        assert!(db.mark_ritual("2026-12-11", "morning").unwrap());
        assert!(!db.mark_ritual("2026-12-11", "morning").unwrap());
        assert!(db.mark_ritual("2026-12-12", "morning").unwrap());
    }

    #[test]
    fn file_db_wal_and_readonly_open() {
        let dir = std::env::temp_dir().join(format!("echo-db-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("echo.db");
        {
            let mut db = Db::open(&path).unwrap();
            let mode: String = db
                .conn()
                .query_row("PRAGMA journal_mode", [], |r| r.get(0))
                .unwrap();
            assert_eq!(mode.to_lowercase(), "wal");
            let a = app(&db, "a.exe");
            db.write_batch(&FlushBatch {
                focus: vec![FocusSpan {
                    app_id: a,
                    start_ts: 0,
                    end_ts: 10,
                }],
                ..Default::default()
            })
            .unwrap();

            // 写端还开着时，只读端也能读
            let ro = Db::open_readonly(&path).unwrap();
            assert_eq!(ro.apps().unwrap().len(), 1);
            assert!(ro.conn().execute("DELETE FROM app", []).is_err());
        }
        // 写端关闭后（-wal/-shm 已清理）只读端仍能打开
        let ro = Db::open_readonly(&path).unwrap();
        assert_eq!(ro.schema_version().unwrap(), SCHEMA_VERSION);
        drop(ro);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
