//! 「待庆祝」列表：daemon 解锁成就后追加进 `meta["achievements.celebrate"]`（JSON 数组，成就 id），
//! UI 下次打开时读出来播放波波庆祝动画，播完调用 [`acknowledge_celebration`]（需要读写连接 `Db::open`）。
//!
//! 删除全部数据时随其余 meta 一起清掉。

use rusqlite::{Connection, OptionalExtension};

use super::{AchievementDef, find};
use crate::Db;
use crate::db::Result;

/// meta 里保存待庆祝列表的键。
pub const META_CELEBRATE: &str = "achievements.celebrate";

fn read_ids(conn: &Connection) -> Result<Vec<String>> {
    let v: Option<String> = conn
        .query_row(
            "SELECT value FROM meta WHERE key = ?1",
            [META_CELEBRATE],
            |r| r.get(0),
        )
        .optional()?;
    Ok(v.and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default())
}

/// 追加刚解锁的成就（去重，保持解锁顺序）。
pub fn push_pending_celebrations(db: &Db, ids: &[&str]) -> Result<()> {
    if ids.is_empty() {
        return Ok(());
    }
    let mut list = read_ids(db.conn())?;
    for id in ids {
        if !list.iter().any(|x| x == id) {
            list.push((*id).to_string());
        }
    }
    let json = serde_json::to_string(&list).unwrap_or_default();
    db.meta_set(META_CELEBRATE, &json)
}

/// 待庆祝的成就（按解锁顺序；未知 id 忽略）。只读连接也能用。
pub fn pending_celebrations(conn: &Connection) -> Result<Vec<&'static AchievementDef>> {
    Ok(read_ids(conn)?.iter().filter_map(|id| find(id)).collect())
}

/// 只确认用户已收下的这一张。先取得写锁再读，保留播放期间 daemon 追加的成就。
pub fn acknowledge_celebration(db: &Db, id: &str) -> Result<()> {
    let tx =
        rusqlite::Transaction::new_unchecked(db.conn(), rusqlite::TransactionBehavior::Immediate)?;
    let mut list = read_ids(&tx)?;
    if list.iter().any(|item| item == id) {
        list.retain(|item| item != id);
        if list.is_empty() {
            tx.execute("DELETE FROM meta WHERE key = ?1", [META_CELEBRATE])?;
        } else {
            db.meta_set(META_CELEBRATE, &serde_json::to_string(&list).unwrap())?;
        }
    }
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acknowledging_one_card_preserves_other_and_new_unlocks() {
        let db = Db::open_in_memory().unwrap();
        assert!(pending_celebrations(db.conn()).unwrap().is_empty());
        push_pending_celebrations(&db, &["first_echo"]).unwrap();
        push_pending_celebrations(&db, &["keys_10k", "first_echo", "no_such_id"]).unwrap();
        let ids: Vec<&str> = pending_celebrations(db.conn())
            .unwrap()
            .iter()
            .map(|d| d.id)
            .collect();
        assert_eq!(ids, ["first_echo", "keys_10k"]);
        push_pending_celebrations(&db, &["flow"]).unwrap();
        for id in ["first_echo", "first_echo", "keys_10k"] {
            acknowledge_celebration(&db, id).unwrap();
        }
        assert_eq!(read_ids(db.conn()).unwrap(), ["no_such_id", "flow"]);
        acknowledge_celebration(&db, "flow").unwrap();
        assert!(pending_celebrations(db.conn()).unwrap().is_empty());
        acknowledge_celebration(&db, "no_such_id").unwrap();
        assert!(db.meta_get(META_CELEBRATE).unwrap().is_none());
    }

    #[test]
    fn corrupt_value_reads_as_empty() {
        let db = Db::open_in_memory().unwrap();
        db.meta_set(META_CELEBRATE, "not json").unwrap();
        assert!(pending_celebrations(db.conn()).unwrap().is_empty());
        push_pending_celebrations(&db, &["flow"]).unwrap();
        assert_eq!(pending_celebrations(db.conn()).unwrap().len(), 1);
    }
}
