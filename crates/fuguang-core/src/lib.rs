use anyhow::{ensure, Result};
pub use rusqlite::{params, types::Value as SqlValue, Connection, Result as SqlResult};
use serde::{Deserialize, Serialize};
use std::{fs, path::Path, time::SystemTime};

pub mod crypto;
pub mod mcp;
pub mod pack;
pub mod review;
pub mod rich;
pub mod search;
pub use crypto::{sha256_hex, sync_cursor_key};

#[derive(Clone, Default, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Note {
    pub id: String,
    pub content: String,
    pub note_type: String,
    pub image_path: Option<String>,
    pub thumb_path: Option<String>,
    pub source_app: String,
    pub source_title: String,
    pub source_device: String,
    pub capture_method: String,
    pub source_url: Option<String>,
    pub local_only: bool,
    pub status: String,
    pub tags: Vec<String>,
    pub reflection: String,
    pub ocr_text: String,
    pub ai_summary: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub deleted_at: Option<i64>,
}
pub fn id() -> String {
    uuid::Uuid::new_v4().to_string()
}
pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}
pub fn valid(s: &str) -> bool {
    uuid::Uuid::parse_str(s).is_ok() && s.len() == 36
}
pub fn asset(s: &str) -> bool {
    s.strip_suffix(".webp")
        .is_some_and(|x| valid(x.trim_end_matches("-sm")) && x.len() <= 39)
}
impl Note {
    pub fn normalize(&mut self) -> Result<()> {
        if self.id.is_empty() {
            self.id = id()
        }
        ensure!(valid(&self.id));
        for p in self.image_path.iter().chain(self.thumb_path.iter()) {
            ensure!(asset(p))
        }
        if self.created_at == 0 {
            self.created_at = now()
        }
        if self.status.is_empty() {
            self.status = "inbox".into()
        }
        if self.source_device.is_empty() {
            self.source_device = "desktop".into()
        }
        ensure!(
            matches!(self.status.as_str(), "inbox" | "archived")
                && matches!(
                    self.source_device.as_str(),
                    "desktop"
                        | "mobile_camera"
                        | "mobile_screenshot"
                        | "mobile_image"
                        | "mobile_text"
                )
        );
        self.source_url = self.source_url.take().and_then(|u| {
            let trimmed = u.trim();
            if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
                Some(trimmed.to_owned())
            } else {
                None
            }
        });
        self.content = self.content.replace("\r\n", "\n").replace('\r', "\n");
        self.reflection = self.reflection.replace("\r\n", "\n").replace('\r', "\n");
        self.note_type = match (self.image_path.is_some(), self.content.trim().is_empty()) {
            (true, true) => "image",
            (true, false) => "mixed",
            (false, false) => "text",
            _ => anyhow::bail!("内容为空"),
        }
        .into();
        self.tags.retain(|x| !x.is_empty());
        self.tags.sort();
        self.tags.dedup();
        Ok(())
    }
    pub fn hashtags(&mut self) {
        for x in self
            .content
            .split_whitespace()
            .chain(self.reflection.split_whitespace())
        {
            if let Some(t) = x.strip_prefix('#') {
                self.tags.push(t.into())
            }
        }
    }
    /// 返回去掉凭证、查询参数与片段的安全展示链接，绝不外泄敏感 query。
    pub fn safe_display_url(&self) -> Option<String> {
        let raw = self.source_url.as_deref()?.trim();
        let (scheme, rest) = if let Some(r) = raw.strip_prefix("https://") {
            ("https://", r)
        } else if let Some(r) = raw.strip_prefix("http://") {
            ("http://", r)
        } else {
            return None;
        };
        let end = rest.find(['?', '#']).unwrap_or(rest.len());
        let without_q = &rest[..end];
        let (authority, path) = match without_q.find('/') {
            Some(i) => (&without_q[..i], &without_q[i..]),
            None => (without_q, ""),
        };
        let host = authority
            .rsplit_once('@')
            .map(|(_, h)| h)
            .unwrap_or(authority);
        if host.is_empty() {
            return None;
        }
        Some(format!("{scheme}{host}{path}"))
    }
    pub fn export(&self, base: &Path, out: &Path) -> Result<()> {
        ensure!(valid(&self.id));
        fs::create_dir_all(out.join("assets"))?;
        let file = out.join(format!("{}.md", self.id));
        // 仅本机记录与已删除墓碑都不允许留在导出目录（包括云盘同步目录）。
        if self.deleted_at.is_some() || self.local_only {
            if file.exists() {
                fs::remove_file(file)?
            }
            return Ok(());
        }
        let mut body = String::from("---\n");
        // JSON 标量及数组可直接作为 YAML 值，避免标题中的冒号破坏元数据。
        for (k, v) in serde_json::to_value(self)?.as_object().unwrap() {
            if k != "content" && k != "reflection" {
                body += &format!("{k}: {v}\n")
            }
        }
        body += &format!("---\n\n{}\n", self.content);
        if let Some(p) = &self.image_path {
            ensure!(asset(p));
            let dest = out.join("assets").join(p);
            if !dest.exists() {
                // 中断时保留原文件，避免把残缺图片误认为已备份。
                let tmp = dest.with_extension(id());
                let result = fs::copy(base.join(p), &tmp).and_then(|_| fs::rename(&tmp, &dest));
                if let Err(e) = result {
                    let _ = fs::remove_file(&tmp);
                    return Err(e.into());
                }
            }
            body += &format!("\n![](assets/{p})\n")
        }
        body += &format!("\n## 复盘\n\n{}\n", self.reflection);
        if fs::read(&file).is_ok_and(|old| old == body.as_bytes()) {
            return Ok(());
        }
        let tmp = file.with_extension(id());
        fs::write(&tmp, body)?;
        fs::rename(tmp, file)?;
        Ok(())
    }
}
pub struct Db(pub Connection);
impl Db {
    pub fn open(p: impl AsRef<Path>) -> Result<Self> {
        let c = Connection::open(p)?;
        // 先设置 busy_timeout 再切 WAL，缓解多进程/多线程首次并发打开时的锁竞争。
        c.execute_batch(
            "PRAGMA busy_timeout=5000;
PRAGMA journal_mode=WAL;
CREATE TABLE IF NOT EXISTS notes(id TEXT PRIMARY KEY,t INTEGER,j TEXT,dirty INTEGER);
CREATE INDEX IF NOT EXISTS changes ON notes(t);
CREATE INDEX IF NOT EXISTS dirty_changes ON notes(t) WHERE dirty=1;
CREATE TABLE IF NOT EXISTS export_target(slot INTEGER PRIMARY KEY,path TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS export_queue(seq INTEGER PRIMARY KEY AUTOINCREMENT,id TEXT NOT NULL UNIQUE);
CREATE VIRTUAL TABLE IF NOT EXISTS search USING fts5(id UNINDEXED,body);
CREATE TABLE IF NOT EXISTS cursors(url TEXT PRIMARY KEY,t INTEGER);
CREATE TABLE IF NOT EXISTS client_ops(op_id TEXT PRIMARY KEY,note_id TEXT NOT NULL,created_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS review_state(id TEXT PRIMARY KEY,snooze_until INTEGER,last_shown_at INTEGER);
CREATE TABLE IF NOT EXISTS privacy_rules(app TEXT PRIMARY KEY,hide_title INTEGER NOT NULL DEFAULT 1);
CREATE TABLE IF NOT EXISTS mcp_scopes(
    scope_id TEXT PRIMARY KEY,
    label TEXT NOT NULL,
    client_name TEXT NOT NULL,
    allow_reflection INTEGER NOT NULL DEFAULT 0,
    allow_source INTEGER NOT NULL DEFAULT 0,
    allow_images INTEGER NOT NULL DEFAULT 0,
    expires_at INTEGER,
    revoked_at INTEGER,
    created_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS mcp_scope_notes(
    scope_id TEXT NOT NULL,
    note_id TEXT NOT NULL,
    PRIMARY KEY(scope_id,note_id)
);",
        )?;
        // 渐进式迁移：为旧库 notes 表补充 created_at 列并回填发生时间，保持向后兼容。
        let has_created: bool = {
            let mut st = c.prepare("PRAGMA table_info(notes)")?;
            let cols = st.query_map([], |r| r.get::<_, String>(1))?;
            let mut found = false;
            for col in cols {
                if col? == "created_at" {
                    found = true;
                    break;
                }
            }
            found
        };
        if !has_created {
            c.execute(
                "ALTER TABLE notes ADD COLUMN created_at INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
        }
        c.execute(
            "UPDATE notes SET created_at = COALESCE(CAST(json_extract(j,'$.created_at') AS INTEGER), t) WHERE created_at = 0",
            [],
        )?;
        c.execute(
            "CREATE INDEX IF NOT EXISTS notes_created ON notes(created_at DESC, id DESC)",
            [],
        )?;
        Ok(Self(c))
    }
    pub fn get(&self, id: &str) -> Result<Note> {
        Ok(serde_json::from_str(&self.0.query_row(
            "SELECT j FROM notes WHERE id=?",
            [id],
            |r| r.get::<_, String>(0),
        )?)?)
    }
    pub fn save(&self, n: Note, dirty: bool, server: bool) -> Result<Note> {
        self.save_with_options(n, dirty, server, false)
    }
    // 服务端按提交顺序分配严格递增的游标。墓碑默认优先于过期编辑，仅显式恢复可复活。
    pub fn save_with_options(
        &self,
        mut n: Note,
        mut dirty: bool,
        server: bool,
        allow_restore: bool,
    ) -> Result<Note> {
        n.normalize()?;
        let tx = self.0.unchecked_transaction()?;
        if !allow_restore && n.deleted_at.is_none() {
            let existing: Option<String> = tx
                .query_row(
                    "SELECT j FROM notes WHERE id=? AND json_extract(j,'$.deleted_at') IS NOT NULL",
                    [&n.id],
                    |r| r.get(0),
                )
                .ok();
            if let Some(j) = existing {
                return Ok(serde_json::from_str(&j)?);
            }
        }
        // 仅本机记录在本地写入时强制 dirty=0，防止进入网络同步队列。
        if !server && n.local_only {
            dirty = false;
        }
        if server || dirty || n.updated_at == 0 {
            n.updated_at =
                now().max(tx.query_row("SELECT IFNULL(MAX(t),0)+1 FROM notes", [], |r| r.get(0))?)
        }
        tx.execute(
            "INSERT OR REPLACE INTO notes(id,t,j,dirty,created_at) VALUES(?,?,?,?,?)",
            params![
                n.id,
                n.updated_at,
                serde_json::to_string(&n)?,
                dirty,
                n.created_at
            ],
        )?;
        // 在笔记事务内排队。每次变更新建序号，以便区分写盘期间的再次编辑。
        if !server {
            tx.execute(
                "INSERT OR REPLACE INTO export_queue(id) SELECT ? WHERE EXISTS(SELECT 1 FROM export_target)",
                [&n.id],
            )?;
        }
        if n.deleted_at.is_some() || n.status == "archived" {
            tx.execute("DELETE FROM review_state WHERE id=?", [&n.id])?;
        }
        if n.deleted_at.is_some() || n.local_only {
            tx.execute("DELETE FROM mcp_scope_notes WHERE note_id=?", [&n.id])?;
        }
        tx.execute("DELETE FROM search WHERE id=?", [&n.id])?;
        if n.deleted_at.is_none() {
            let safe_url = n.safe_display_url().unwrap_or_default();
            tx.execute(
                "INSERT INTO search VALUES(?,?)",
                params![
                    n.id,
                    format!(
                        "{} {} {} {} {} {} {}",
                        n.content,
                        n.reflection,
                        n.tags.join(" "),
                        n.source_app,
                        n.source_title,
                        n.ocr_text,
                        safe_url
                    )
                ],
            )?;
        }
        tx.commit()?;
        Ok(n)
    }
    /// 查询幂等操作 ID 对应的已存笔记，避免客户端重试造成重复记录。
    pub fn lookup_op(&self, op_id: &str) -> Result<Option<Note>> {
        if op_id.is_empty() {
            return Ok(None);
        }
        let note_id: Option<String> = self
            .0
            .query_row(
                "SELECT note_id FROM client_ops WHERE op_id=?",
                [op_id],
                |r| r.get(0),
            )
            .ok();
        match note_id {
            Some(id) => Ok(Some(self.get(&id)?)),
            None => Ok(None),
        }
    }
    pub fn record_op(&self, op_id: &str, note_id: &str) -> Result<()> {
        if op_id.is_empty() {
            return Ok(());
        }
        self.0.execute(
            "INSERT OR IGNORE INTO client_ops(op_id,note_id,created_at) VALUES(?,?,?)",
            params![op_id, note_id, now()],
        )?;
        Ok(())
    }
    /// 读取隐藏窗口标题的应用名单（小写）。
    pub fn hidden_title_apps(&self) -> Result<Vec<String>> {
        let mut st = self
            .0
            .prepare("SELECT app FROM privacy_rules WHERE hide_title=1 ORDER BY app")?;
        let rows = st.query_map([], |r| r.get::<_, String>(0))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }
    pub fn set_hidden_title_apps(&self, apps: &[String]) -> Result<()> {
        let tx = self.0.unchecked_transaction()?;
        tx.execute("DELETE FROM privacy_rules", [])?;
        for app in apps {
            let norm = app.trim().to_ascii_lowercase();
            if !norm.is_empty() {
                tx.execute(
                    "INSERT OR REPLACE INTO privacy_rules(app,hide_title) VALUES(?,1)",
                    [norm],
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }
    pub fn is_title_hidden(&self, app: &str) -> Result<bool> {
        let norm = app.trim().to_ascii_lowercase();
        if norm.is_empty() {
            return Ok(false);
        }
        Ok(self.0.query_row(
            "SELECT EXISTS(SELECT 1 FROM privacy_rules WHERE app=? AND hide_title=1)",
            [norm],
            |r| r.get(0),
        )?)
    }
    /// 清除单条记录的窗口标题并同步更新 FTS5、导出队列和同步脏标记。
    pub fn clear_source_title(&self, note_id: &str) -> Result<Note> {
        let mut n = self.get(note_id)?;
        n.source_title.clear();
        let dirty = !n.local_only;
        self.save_with_options(n, dirty, false, false)
    }
    /// 仅首次启用、切换路径或备份目录被移除后重建时，才把全部记录重新入队。
    pub fn export_pending(&self, base: &Path, out: &Path) -> Result<usize> {
        let assets = out.join("assets");
        let recreate = !assets.exists();
        fs::create_dir_all(&assets)?;
        let dest = fs::canonicalize(out)?;
        let target = dest.to_string_lossy();
        let switched = self.0.query_row(
            "SELECT NOT EXISTS(SELECT 1 FROM export_target WHERE slot=1 AND path=?)",
            [&*target],
            |r| r.get::<_, bool>(0),
        )?;
        if recreate || switched {
            let tx = self.0.unchecked_transaction()?;
            tx.execute(
                "INSERT OR REPLACE INTO export_target VALUES(1,?)",
                [&*target],
            )?;
            tx.execute(
                "INSERT OR REPLACE INTO export_queue(id) SELECT id FROM notes",
                [],
            )?;
            tx.commit()?;
        }

        let until: i64 =
            self.0
                .query_row("SELECT IFNULL(MAX(seq),0) FROM export_queue", [], |r| {
                    r.get(0)
                })?;
        let mut after = 0;
        let mut saved = 0;
        let mut errors = 0;
        let mut first = None;
        while after < until {
            // 磁盘 I/O 不在数据库事务中执行。失败项留到下轮，其他笔记继续导出。
            let page = {
                let mut st = self.0.prepare(
                    "SELECT q.seq,n.j FROM export_queue q JOIN notes n ON n.id=q.id
                     WHERE q.seq>? AND q.seq<=? ORDER BY q.seq LIMIT 32",
                )?;
                let rows = st.query_map([after, until], |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
                })?;
                rows.collect::<rusqlite::Result<Vec<_>>>()?
            };
            if page.is_empty() {
                break;
            }
            let mut ack = Vec::new();
            for (seq, j) in page {
                after = seq;
                let n: Note = serde_json::from_str(&j)?;
                match n.export(base, out) {
                    Ok(()) => ack.push(seq),
                    Err(e) => {
                        errors += 1;
                        first.get_or_insert(e.context(format!("导出 {}", n.id)));
                    }
                }
            }
            if !ack.is_empty() {
                let tx = self.0.unchecked_transaction()?;
                for seq in ack {
                    saved += tx.execute("DELETE FROM export_queue WHERE seq=?", [seq])?;
                }
                tx.commit()?;
            }
        }
        if let Some(err) = first {
            return Err(err.context(format!("{errors} 条备份失败，将重试")));
        }
        Ok(saved)
    }
    pub fn list(&self, since: Option<i64>, q: &str, tag: &str, dirty: bool) -> Result<Vec<Note>> {
        self.page(since, q, tag, dirty, -1)
    }
    pub fn page(
        &self,
        since: Option<i64>,
        q: &str,
        tag: &str,
        dirty: bool,
        limit: i64,
    ) -> Result<Vec<Note>> {
        let order = if since.is_some() { "ASC" } else { "DESC" };
        let mut st=self.0.prepare(&format!("SELECT j FROM notes WHERE t>?1 AND dirty>=?2 AND (?3 OR json_extract(j,'$.deleted_at') IS NULL)
AND (?4='' OR id IN (SELECT id FROM search WHERE search MATCH ?5 UNION SELECT id FROM search WHERE instr(lower(body),lower(?4))>0))
AND (?6='' OR EXISTS(SELECT 1 FROM json_each(j,'$.tags') WHERE value=?6)) ORDER BY t {order} LIMIT ?7"))?;
        let rows = st.query_map(
            params![
                since.unwrap_or(-1),
                dirty,
                since.is_some(),
                q,
                format!("\"{}\"", q.replace('"', "\"\"")),
                tag,
                limit
            ],
            |r| r.get::<_, String>(0),
        )?;
        let mut v = Vec::new();
        for r in rows {
            v.push(serde_json::from_str(&r?)?)
        }

        Ok(v)
    }
}
pub fn pictures(bytes: &[u8], dir: &Path) -> Result<(String, String)> {
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes)).with_guessed_format()?;
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(180_000_000);
    limits.max_image_width = Some(10000);
    limits.max_image_height = Some(10000);
    reader.limits(limits);
    let mut decoder = reader.into_decoder()?;
    let orientation = decoder.orientation()?;
    let mut img = image::DynamicImage::from_decoder(decoder)?;
    img.apply_orientation(orientation);
    fs::create_dir_all(dir)?;
    let key = id();
    let a = format!("{key}.webp");
    let b = format!("{key}-sm.webp");
    img.thumbnail(360, 360).save(dir.join(&b))?;
    if img.width().max(img.height()) > 2560 {
        img = img.thumbnail(2560, 2560)
    }
    img.save(dir.join(&a))?;
    Ok((a, b))
}
use image::ImageDecoder;
#[test]
fn roundtrip() -> Result<()> {
    let db = Db::open(":memory:")?;
    let mut n = Note {
        content: "今日浮光 #随记".into(),
        ..Default::default()
    };
    n.hashtags();
    let mut n = db.save(n, true, false)?;
    assert_eq!(db.list(None, "浮光", "随记", true)?.len(), 1);
    let d = std::env::temp_dir().join(id());
    n.export(&d, &d)?;
    assert!(fs::read_to_string(d.join(format!("{}.md", n.id)))?.contains("tags: [\"随记\"]"));
    let t = n.updated_at;
    n.deleted_at = Some(now());
    db.save(n, false, true)?;
    assert_eq!(db.list(Some(t), "", "", false)?.len(), 1);
    assert!(db.list(None, "", "", false)?.is_empty());
    fs::remove_dir_all(d)?;
    Ok(())
}

#[test]
fn incremental_backup_retries_only_failed_notes() -> Result<()> {
    let db = Db::open(":memory:")?;
    let base = std::env::temp_dir().join(id());
    let out = base.join("backup");
    let mut first = db.save(
        Note {
            content: "初始文字".into(),
            ..Default::default()
        },
        true,
        false,
    )?;
    assert_eq!(db.export_pending(&base, &out)?, 1);
    assert_eq!(db.export_pending(&base, &out)?, 0);
    let image = db.save(
        Note {
            image_path: Some(format!("{}.webp", id())),
            ..Default::default()
        },
        true,
        false,
    )?;
    // 两端时钟可能存在偏差。较早时间戳的远端变更也必须进入导出队列。
    first.updated_at = 1;
    first.content = "远端变更".into();
    db.save(first.clone(), false, false)?;
    assert!(db.export_pending(&base, &out).is_err());
    let md = out.join(format!("{}.md", first.id));
    assert!(fs::read_to_string(&md)?.contains("远端变更"));
    image::RgbImage::new(2, 2).save(base.join(image.image_path.as_ref().unwrap()))?;
    assert_eq!(db.export_pending(&base, &out)?, 1);
    assert_eq!(db.export_pending(&base, &base.join("second"))?, 2);
    assert_eq!(db.export_pending(&base, &out)?, 2);
    first.deleted_at = Some(now());
    db.save(first, true, false)?;
    assert_eq!(db.export_pending(&base, &out)?, 1);
    assert!(!md.exists());
    fs::remove_dir_all(base)?;
    Ok(())
}

#[test]
fn tombstone_blocks_stale_edit_until_explicit_restore() -> Result<()> {
    let db = Db::open(":memory:")?;
    let mut n = db.save(
        Note {
            content: "原文".into(),
            ..Default::default()
        },
        true,
        false,
    )?;
    n.deleted_at = Some(now());
    let deleted = db.save(n.clone(), false, true)?;
    assert!(deleted.deleted_at.is_some());

    // 模拟旧设备离线修改后回写，不得静默复活已删除记录。
    let mut stale = n.clone();
    stale.deleted_at = None;
    stale.content = "旧设备改动".into();
    let kept = db.save(stale.clone(), false, false)?;
    assert!(kept.deleted_at.is_some());
    assert_eq!(db.get(&n.id)?.content, "原文");

    // 显式恢复允许复活。
    let restored = db.save_with_options(stale, true, false, true)?;
    assert!(restored.deleted_at.is_none());
    assert_eq!(db.get(&n.id)?.content, "旧设备改动");
    Ok(())
}

#[test]
fn local_only_blocks_export_and_clears_title_from_fts() -> Result<()> {
    let db = Db::open(":memory:")?;
    let base = std::env::temp_dir().join(id());
    let out = base.join("backup");
    let mut n = db.save(
        Note {
            content: "公开正文".into(),
            source_app: "Code.exe".into(),
            source_title: "SecretClientReport".into(),
            ..Default::default()
        },
        true,
        false,
    )?;
    assert_eq!(db.export_pending(&base, &out)?, 1);
    let md = out.join(format!("{}.md", n.id));
    assert!(md.exists());
    assert_eq!(db.list(None, "SecretClientReport", "", false)?.len(), 1);

    // 清除来源标题后应同步从 FTS 索引消失。
    n = db.clear_source_title(&n.id)?;
    assert!(n.source_title.is_empty());
    assert!(db.list(None, "SecretClientReport", "", false)?.is_empty());

    // 标记为仅本机后不得进入 dirty 队列，且导出时会移除旧 Markdown。
    n.local_only = true;
    db.save(n.clone(), true, false)?;
    assert!(db.list(None, "", "", true)?.is_empty());
    db.export_pending(&base, &out)?;
    assert!(!md.exists());
    fs::remove_dir_all(base)?;
    Ok(())
}

#[test]
fn privacy_rules_ops_and_safe_display_url() -> Result<()> {
    let db = Db::open(":memory:")?;
    db.set_hidden_title_apps(&["  WeChat.exe ".into(), "Slack.EXE".into()])?;
    assert!(db.is_title_hidden("wechat.exe")?);
    assert!(db.is_title_hidden("slack.exe")?);
    assert!(!db.is_title_hidden("Code.exe")?);
    assert_eq!(db.hidden_title_apps()?, vec!["slack.exe", "wechat.exe"]);

    let n = db.save(
        Note {
            content: "幂等测试".into(),
            source_url: Some("https://user:pass@example.com/a/b?token=secret#frag".into()),
            ..Default::default()
        },
        true,
        false,
    )?;
    assert_eq!(
        n.safe_display_url().as_deref(),
        Some("https://example.com/a/b")
    );
    assert_eq!(db.list(None, "example.com", "", false)?.len(), 1);
    assert!(db.list(None, "secret", "", false)?.is_empty());
    db.record_op("op-123", &n.id)?;
    assert_eq!(db.lookup_op("op-123")?.unwrap().id, n.id);
    assert!(db.lookup_op("missing")?.is_none());

    let crlf = db.save(
        Note {
            content: "第一行\r\n第二行\r第三行".into(),
            reflection: "批注A\r\n批注B".into(),
            ..Default::default()
        },
        true,
        false,
    )?;
    assert_eq!(crlf.content, "第一行\n第二行\n第三行");
    assert_eq!(crlf.reflection, "批注A\n批注B");
    Ok(())
}
