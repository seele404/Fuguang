use anyhow::{ensure, Result};
pub use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use std::{fs, path::Path, time::SystemTime};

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
                    "desktop" | "mobile_camera" | "mobile_screenshot"
                )
        );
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
    pub fn export(&self, base: &Path, out: &Path) -> Result<()> {
        ensure!(valid(&self.id));
        fs::create_dir_all(out.join("assets"))?;
        let file = out.join(format!("{}.md", self.id));
        if self.deleted_at.is_some() {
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
        c.execute_batch("PRAGMA journal_mode=WAL;CREATE TABLE IF NOT EXISTS notes(id TEXT PRIMARY KEY,t INTEGER,j TEXT,dirty INTEGER);
CREATE INDEX IF NOT EXISTS changes ON notes(t);
CREATE INDEX IF NOT EXISTS dirty_changes ON notes(t) WHERE dirty=1;
CREATE TABLE IF NOT EXISTS export_target(slot INTEGER PRIMARY KEY,path TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS export_queue(seq INTEGER PRIMARY KEY AUTOINCREMENT,id TEXT NOT NULL UNIQUE);
CREATE VIRTUAL TABLE IF NOT EXISTS search USING fts5(id UNINDEXED,body);
CREATE TABLE IF NOT EXISTS cursors(url TEXT PRIMARY KEY,t INTEGER);")?;
        Ok(Self(c))
    }
    pub fn get(&self, id: &str) -> Result<Note> {
        Ok(serde_json::from_str(&self.0.query_row(
            "SELECT j FROM notes WHERE id=?",
            [id],
            |r| r.get::<_, String>(0),
        )?)?)
    }
    // 服务端按提交顺序分配严格递增的游标。同毫秒的写入也不会漏拉。
    pub fn save(&self, mut n: Note, dirty: bool, server: bool) -> Result<Note> {
        n.normalize()?;
        let tx = self.0.unchecked_transaction()?;
        if server || dirty {
            n.updated_at =
                now().max(tx.query_row("SELECT IFNULL(MAX(t),0)+1 FROM notes", [], |r| r.get(0))?)
        }
        tx.execute(
            "INSERT OR REPLACE INTO notes VALUES(?,?,?,?)",
            params![n.id, n.updated_at, serde_json::to_string(&n)?, dirty],
        )?;
        // 在笔记事务内排队。每次变更新建序号，以便区分写盘期间的再次编辑。
        if !server {
            tx.execute(
                "INSERT OR REPLACE INTO export_queue(id) SELECT ? WHERE EXISTS(SELECT 1 FROM export_target)",
                [&n.id],
            )?;
        }
        tx.execute("DELETE FROM search WHERE id=?", [&n.id])?;
        if n.deleted_at.is_none() {
            tx.execute(
                "INSERT INTO search VALUES(?,?)",
                params![
                    n.id,
                    format!(
                        "{} {} {} {} {} {}",
                        n.content,
                        n.reflection,
                        n.tags.join(" "),
                        n.source_app,
                        n.source_title,
                        n.ocr_text
                    )
                ],
            )?;
        }
        tx.commit()?;
        Ok(n)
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
