//! 确定性有限复盘候选策略、7 天「再见」调度与版本校验撤销。
//! 不建立用户画像、不产生未处理欠账，且所有撤销都在版本未变时才写回。

use crate::{params, Db, Note};
use anyhow::Result;
use std::collections::HashSet;

pub const DAY_MS: i64 = 86_400_000;
pub const COOLDOWN_MS: i64 = 7 * DAY_MS;
pub const OLD_THRESHOLD_MS: i64 = 14 * DAY_MS;

/// 单轮复盘的可逆操作快照，仅保存在本机内存，不写入同步 Note。
#[derive(Clone, Debug)]
pub struct ReviewUndo {
    pub note_id: String,
    pub expected_updated_at: i64,
    pub prev_status: String,
    pub prev_deleted_at: Option<i64>,
    pub prev_snooze_until: Option<i64>,
    pub note_changed: bool,
    pub prev_pos: usize,
}

impl Db {
    /// 构建本轮有限复盘快照（默认上限 5 条）：
    /// 至多 2 条到期的明确「再见」、至多 2 条近期 Inbox、至多 1 条 14 天前旧项。
    /// 绝不重复凑数，也不包含已归档或已删除条目。
    pub fn build_review_deck(
        &self,
        now_ms: i64,
        include_old: bool,
        max_items: usize,
        exclude_ids: &[String],
    ) -> Result<Vec<Note>> {
        if max_items == 0 {
            return Ok(vec![]);
        }
        let mut seen: HashSet<String> = exclude_ids.iter().cloned().collect();
        let mut deck: Vec<Note> = Vec::with_capacity(max_items);
        let cooldown_cutoff = now_ms - COOLDOWN_MS;
        let old_cutoff = now_ms - OLD_THRESHOLD_MS;

        let push_unique = |rows: Vec<Note>,
                           limit: usize,
                           seen: &mut HashSet<String>,
                           deck: &mut Vec<Note>| {
            let mut added = 0;
            for n in rows {
                if deck.len() >= max_items || added >= limit {
                    break;
                }
                if seen.insert(n.id.clone()) {
                    deck.push(n);
                    added += 1;
                }
            }
        };

        // 1. 到期的明确「再见」项，按约定时间先后。
        let due_rows = {
            let mut st = self.0.prepare(
                "SELECT n.j FROM notes n
                 JOIN review_state r ON r.id = n.id
                 WHERE json_extract(n.j,'$.deleted_at') IS NULL
                   AND json_extract(n.j,'$.status') = 'inbox'
                   AND r.snooze_until IS NOT NULL
                   AND r.snooze_until <= ?1
                 ORDER BY r.snooze_until ASC, n.id ASC
                 LIMIT ?2",
            )?;
            let mapped = st.query_map(params![now_ms, 2 + exclude_ids.len() as i64], |r| {
                r.get::<_, String>(0)
            })?;
            let mut v = Vec::new();
            for j in mapped {
                v.push(serde_json::from_str::<Note>(&j?)?);
            }
            v
        };
        push_unique(due_rows, 2, &mut seen, &mut deck);

        // 2. 近期 Inbox，排除未到期与 7 天冷却期内的项，按发生时间倒序。
        let recent_rows = {
            let mut st = self.0.prepare(
                "SELECT n.j FROM notes n
                 LEFT JOIN review_state r ON r.id = n.id
                 WHERE json_extract(n.j,'$.deleted_at') IS NULL
                   AND json_extract(n.j,'$.status') = 'inbox'
                   AND (r.snooze_until IS NULL OR r.snooze_until <= ?1)
                   AND (r.last_shown_at IS NULL OR r.last_shown_at <= ?2)
                 ORDER BY n.created_at DESC, n.id DESC
                 LIMIT ?3",
            )?;
            let mapped = st.query_map(
                params![now_ms, cooldown_cutoff, 4 + exclude_ids.len() as i64],
                |r| r.get::<_, String>(0),
            )?;
            let mut v = Vec::new();
            for j in mapped {
                v.push(serde_json::from_str::<Note>(&j?)?);
            }
            v
        };
        push_unique(recent_rows, 2, &mut seen, &mut deck);

        // 3. 可选 1 条至少 14 天前的旧 Inbox，优先最久未展示者。
        if include_old && deck.len() < max_items {
            let old_rows = {
                let mut st = self.0.prepare(
                    "SELECT n.j FROM notes n
                     LEFT JOIN review_state r ON r.id = n.id
                     WHERE json_extract(n.j,'$.deleted_at') IS NULL
                       AND json_extract(n.j,'$.status') = 'inbox'
                       AND n.created_at <= ?1
                       AND (r.snooze_until IS NULL OR r.snooze_until <= ?2)
                       AND (r.last_shown_at IS NULL OR r.last_shown_at <= ?3)
                     ORDER BY COALESCE(r.last_shown_at, 0) ASC, n.created_at ASC, n.id ASC
                     LIMIT ?4",
                )?;
                let mapped = st.query_map(
                    params![
                        old_cutoff,
                        now_ms,
                        cooldown_cutoff,
                        3 + exclude_ids.len() as i64
                    ],
                    |r| r.get::<_, String>(0),
                )?;
                let mut v = Vec::new();
                for j in mapped {
                    v.push(serde_json::from_str::<Note>(&j?)?);
                }
                v
            };
            push_unique(old_rows, 1, &mut seen, &mut deck);
        }

        Ok(deck)
    }

    pub fn get_snooze_until(&self, id: &str) -> Result<Option<i64>> {
        let val: Option<Option<i64>> = self
            .0
            .query_row(
                "SELECT snooze_until FROM review_state WHERE id=?",
                [id],
                |r| r.get(0),
            )
            .ok();
        Ok(val.flatten())
    }

    /// 卡片真实进入视口时记录本机曝光时间，并消费到期「再见」约定，避免次日重复追问。
    pub fn mark_review_shown(&self, id: &str, now_ms: i64) -> Result<()> {
        self.0.execute(
            "INSERT INTO review_state(id,snooze_until,last_shown_at) VALUES(?,NULL,?)
             ON CONFLICT(id) DO UPDATE SET snooze_until=NULL, last_shown_at=excluded.last_shown_at",
            params![id, now_ms],
        )?;
        Ok(())
    }

    /// 设置本机「再见」延后时间，返回之前的 snooze_until 供撤销使用。
    pub fn snooze_note(&self, id: &str, until_ms: i64) -> Result<Option<i64>> {
        let prev = self.get_snooze_until(id)?;
        self.0.execute(
            "INSERT INTO review_state(id,snooze_until,last_shown_at) VALUES(?,?,NULL)
             ON CONFLICT(id) DO UPDATE SET snooze_until=excluded.snooze_until",
            params![id, until_ms],
        )?;
        Ok(prev)
    }

    /// 撤销最近一次复盘动作；若其他设备已修改该记录（updated_at 不匹配），则拒绝覆盖。
    pub fn undo_review_action(&self, undo: &ReviewUndo) -> Result<bool> {
        let current = self.get(&undo.note_id)?;
        if current.updated_at != undo.expected_updated_at {
            return Ok(false);
        }
        if undo.note_changed {
            let mut restored = current;
            restored.status = undo.prev_status.clone();
            restored.deleted_at = undo.prev_deleted_at;
            let dirty = !restored.local_only;
            self.save_with_options(restored, dirty, false, true)?;
        }
        self.0.execute(
            "INSERT INTO review_state(id,snooze_until,last_shown_at) VALUES(?,?,NULL)
             ON CONFLICT(id) DO UPDATE SET snooze_until=excluded.snooze_until",
            params![undo.note_id, undo.prev_snooze_until],
        )?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finite_deck_caps_500_backlog_and_respects_rules() -> Result<()> {
        let db = Db::open(":memory:")?;
        let now_ms = 1_800_000_000_000i64;
        assert!(db.build_review_deck(now_ms, true, 5, &[])?.is_empty());

        let only = db.save(
            Note {
                content: "唯一一条".into(),
                created_at: now_ms - 1000,
                ..Default::default()
            },
            true,
            false,
        )?;
        assert_eq!(db.build_review_deck(now_ms, true, 5, &[])?.len(), 1);

        // 构造 500 条积压（含 3 条到期再见、3 条 20 天前旧项、其余为近期 Inbox）。
        let mut due_ids = Vec::new();
        for i in 0..3 {
            let n = db.save(
                Note {
                    content: format!("到期 {i}"),
                    created_at: now_ms - (30 + i) * DAY_MS,
                    ..Default::default()
                },
                true,
                false,
            )?;
            db.snooze_note(&n.id, now_ms - (3 - i) * 1000)?;
            due_ids.push(n.id);
        }
        for i in 0..3 {
            db.save(
                Note {
                    content: format!("旧项 {i}"),
                    created_at: now_ms - (20 + i) * DAY_MS,
                    ..Default::default()
                },
                true,
                false,
            )?;
        }
        for i in 0..493 {
            db.save(
                Note {
                    content: format!("近期 {i}"),
                    created_at: now_ms - (i + 1) * 60_000,
                    ..Default::default()
                },
                true,
                false,
            )?;
        }

        let deck = db.build_review_deck(now_ms, true, 5, &[])?;
        assert_eq!(deck.len(), 5);
        assert_eq!(deck[0].id, due_ids[0]);
        assert_eq!(deck[1].id, due_ids[1]);
        assert_eq!(deck[2].id, only.id);
        assert!(deck[3].content.starts_with("近期"));
        // 第 3 条到期项（32 天前）是最老且未展示过的旧项，优先进入旧项槽位。
        assert_eq!(deck[4].id, due_ids[2]);
        assert!(deck[4].created_at <= now_ms - OLD_THRESHOLD_MS);

        // 关闭旧项推荐后，最多返回 2 条到期 + 2 条近期。
        let no_old = db.build_review_deck(now_ms, false, 5, &[])?;
        assert_eq!(no_old.len(), 4);

        // 曝光后消费到期再见约定，并进入 7 天冷却。
        db.mark_review_shown(&due_ids[0], now_ms)?;
        assert_eq!(db.get_snooze_until(&due_ids[0])?, None);
        let next_deck = db.build_review_deck(now_ms, true, 5, &[])?;
        assert!(!next_deck.iter().any(|n| n.id == due_ids[0]));

        // 确认单条也能在 exclude_ids 下被过滤。
        let excluded = db.build_review_deck(now_ms, true, 5, &[only.id])?;
        assert_eq!(excluded.len(), 5);
        Ok(())
    }

    #[test]
    fn undo_restores_archive_delete_snooze_and_guards_remote_edits() -> Result<()> {
        let db = Db::open(":memory:")?;
        let now_ms = 1_800_000_000_000i64;
        let mut n = db.save(
            Note {
                content: "撤销测试".into(),
                created_at: now_ms - 1000,
                ..Default::default()
            },
            true,
            false,
        )?;

        // 1. 撤销「再见」。
        let prev_snz = db.snooze_note(&n.id, now_ms + COOLDOWN_MS)?;
        let u_snz = ReviewUndo {
            note_id: n.id.clone(),
            expected_updated_at: n.updated_at,
            prev_status: "inbox".into(),
            prev_deleted_at: None,
            prev_snooze_until: prev_snz,
            note_changed: false,
            prev_pos: 0,
        };
        assert!(db.undo_review_action(&u_snz)?);
        assert_eq!(db.get_snooze_until(&n.id)?, None);

        // 2. 撤销归档。
        n.status = "archived".into();
        let archived = db.save(n.clone(), true, false)?;
        let u_arch = ReviewUndo {
            note_id: archived.id.clone(),
            expected_updated_at: archived.updated_at,
            prev_status: "inbox".into(),
            prev_deleted_at: None,
            prev_snooze_until: None,
            note_changed: true,
            prev_pos: 0,
        };
        assert!(db.undo_review_action(&u_arch)?);
        assert_eq!(db.get(&n.id)?.status, "inbox");

        // 3. 撤销软删除。
        let mut del_target = db.get(&n.id)?;
        del_target.deleted_at = Some(now_ms);
        let deleted = db.save(del_target, true, false)?;
        let u_del = ReviewUndo {
            note_id: deleted.id.clone(),
            expected_updated_at: deleted.updated_at,
            prev_status: "inbox".into(),
            prev_deleted_at: None,
            prev_snooze_until: None,
            note_changed: true,
            prev_pos: 0,
        };
        assert!(db.undo_review_action(&u_del)?);
        assert!(db.get(&n.id)?.deleted_at.is_none());

        // 4. 远端更新后，过期撤销必须被拒绝，不得覆盖新内容。
        let mut remote = db.get(&n.id)?;
        remote.reflection = "远端新批注".into();
        db.save(remote, false, true)?;
        assert!(!db.undo_review_action(&u_del)?);
        assert_eq!(db.get(&n.id)?.reflection, "远端新批注");
        Ok(())
    }
}
