use super::*;
use anyhow::{ensure, Context};
use reqwest::blocking::{multipart, Client};
use serde::{Deserialize, Serialize};

fn default_true() -> bool {
    true
}
fn default_zone_pct() -> i32 {
    10
}
fn default_left_action() -> String {
    "select".into()
}
fn default_mid_action() -> String {
    "detail".into()
}
fn default_right_action() -> String {
    "archive".into()
}
fn default_card_height() -> i32 {
    116
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(default)]
pub struct Config {
    pub url: String,
    pub token: String,
    pub path: String,
    pub light: bool,
    #[serde(default)]
    pub theme: String,
    #[serde(default = "default_true")]
    pub include_old_review: bool,
    #[serde(default = "default_zone_pct")]
    pub zone_left_pct: i32,
    #[serde(default = "default_zone_pct")]
    pub zone_right_pct: i32,
    #[serde(default = "default_left_action")]
    pub zone_left_action: String,
    #[serde(default = "default_mid_action")]
    pub zone_mid_action: String,
    #[serde(default = "default_right_action")]
    pub zone_right_action: String,
    #[serde(default = "default_card_height")]
    pub card_base_height: i32,
    #[serde(default = "default_true")]
    pub local_ocr: bool,
}

impl Config {
    /// 约束卡片分区比例、高度与动作名，防止旧配置或越界值破坏界面点击区。
    pub fn sanitized_layout(&mut self) {
        self.zone_left_pct = self.zone_left_pct.clamp(0, 40);
        self.zone_right_pct = self.zone_right_pct.clamp(0, 40);
        if self.zone_left_pct + self.zone_right_pct > 70 {
            self.zone_right_pct = (70 - self.zone_left_pct).max(0);
        }
        self.card_base_height = self.card_base_height.clamp(104, 220);
        let valid = |a: &str| matches!(a, "detail" | "select" | "archive" | "sync" | "none");
        if !valid(&self.zone_left_action) {
            self.zone_left_action = default_left_action();
        }
        if !valid(&self.zone_mid_action) {
            self.zone_mid_action = default_mid_action();
        }
        if !valid(&self.zone_right_action) {
            self.zone_right_action = default_right_action();
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            url: String::new(),
            token: String::new(),
            path: String::new(),
            light: true,
            theme: "晨纸海棠".into(),
            include_old_review: true,
            zone_left_pct: default_zone_pct(),
            zone_right_pct: default_zone_pct(),
            zone_left_action: default_left_action(),
            zone_mid_action: default_mid_action(),
            zone_right_action: default_right_action(),
            card_base_height: default_card_height(),
            local_ocr: true,
        }
    }
}
pub fn config(root: &Path) -> Config {
    let mut cfg: Config = fs::read(root.join("settings.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    cfg.sanitized_layout();
    cfg
}

pub fn sync(root: &Path, changed: &mut bool) -> Result<String> {
    let cfg = config(root);
    let db = Db::open(root.join("notes.sqlite"))?;
    let dir = root.join("assets");
    let url = cfg.url.trim_end_matches('/');
    // 网络和本地导出互不依赖。即使本轮只成功了一部分，仍然导出已写入的记录。
    let network = if url.is_empty() {
        Ok("仅本地保存")
    } else {
        exchange(&db, &dir, url, &cfg.token, changed).map(|_| "已同步")
    };
    let backup = if cfg.path.is_empty() {
        Ok(0)
    } else {
        db.export_pending(&dir, Path::new(&cfg.path))
    };
    match (network, backup) {
        (Ok(status), Ok(_)) => Ok(status.into()),
        (Ok(status), Err(e)) => anyhow::bail!("{status}，备份失败 {e:#}"),
        (Err(e), Ok(_)) => anyhow::bail!("同步失败 {e:#}"),
        (Err(e), Err(b)) => anyhow::bail!("同步失败 {e:#}，备份失败 {b:#}"),
    }
}

struct Remote<'a> {
    db: &'a Db,
    dir: &'a Path,
    url: &'a str,
    token: &'a str,
    key: String,
    client: Client,
}

fn migrate_legacy_cursor_keys(db: &Db, legacy_key: &str, new_key: &str) -> Result<()> {
    if legacy_key.is_empty() || legacy_key == new_key {
        return Ok(());
    }
    let tx = db.0.unchecked_transaction()?;
    let old_val: Option<SqlValue> = tx
        .query_row("SELECT t FROM cursors WHERE url=?", [legacy_key], |r| {
            r.get(0)
        })
        .ok();
    if let Some(val) = old_val {
        let has_new: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM cursors WHERE url=?)",
            [new_key],
            |r| r.get(0),
        )?;
        if !has_new {
            tx.execute(
                "INSERT OR REPLACE INTO cursors(url,t) VALUES(?,?)",
                params![new_key, val],
            )?;
        }
        tx.execute("DELETE FROM cursors WHERE url=?", [legacy_key])?;
    }
    let prefix = format!("{legacy_key}/");
    let rows: Vec<(String, SqlValue)> = {
        let mut st = tx.prepare("SELECT url,t FROM cursors WHERE substr(url,1,?)=?")?;
        let mapped = st.query_map(params![prefix.len() as i64, prefix], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, SqlValue>(1)?))
        })?;
        mapped.collect::<SqlResult<Vec<_>>>()?
    };
    for (old_url, val) in rows {
        if let Some(rest) = old_url.strip_prefix(&prefix) {
            let migrated = format!("{new_key}/{rest}");
            tx.execute(
                "INSERT OR IGNORE INTO cursors(url,t) VALUES(?,?)",
                params![migrated, val],
            )?;
        }
        tx.execute("DELETE FROM cursors WHERE url=?", [old_url])?;
    }
    tx.commit()?;
    Ok(())
}

fn exchange(db: &Db, dir: &Path, url: &str, token: &str, changed: &mut bool) -> Result<()> {
    let legacy_key = format!("{url}:{token}");
    let key = sync_cursor_key(url, token);
    // 迁移旧版含明文令牌的游标键，确保令牌不再留在数据库中。
    migrate_legacy_cursor_keys(db, &legacy_key, &key)?;
    let remote = Remote {
        db,
        dir,
        url,
        token,
        key,
        client: Client::builder()
            .timeout(Duration::from_secs(25))
            .redirect(reqwest::redirect::Policy::none())
            .build()?,
    };
    let sent = remote.uploads();
    // 上行单条失败时仍拉取其他设备的变更，并保留失败项的 dirty 标记。
    remote.pull(changed)?;
    sent
}

impl Remote<'_> {
    fn uploads(&self) -> Result<()> {
        let mut after = 0;
        let mut errors = 0;
        let mut first = None;
        let until: i64 = self.db.0.query_row(
            "SELECT IFNULL(MAX(t),0) FROM notes WHERE dirty=1 AND IFNULL(json_extract(j,'$.local_only'),0)=0",
            [],
            |r| r.get(0),
        )?;
        while after < until {
            let page = {
                let mut st = self.db.0.prepare(
                    "SELECT j FROM notes WHERE dirty=1 AND IFNULL(json_extract(j,'$.local_only'),0)=0 AND t>? AND t<=? ORDER BY t LIMIT 32",
                )?;
                let rows = st.query_map([after, until], |r| r.get::<_, String>(0))?;
                rows.collect::<std::result::Result<Vec<_>, _>>()?
            };
            if page.is_empty() {
                break;
            }
            for j in page {
                let n: Note = serde_json::from_str(&j)?;
                after = n.updated_at;
                if let Err(e) = self.upload(n) {
                    // 全站连接故障不必对每条笔记都等待一次超时。
                    if let Some(r) = e.downcast_ref::<reqwest::Error>() {
                        if r.is_connect()
                            || r.is_timeout()
                            || r.status() == Some(reqwest::StatusCode::UNAUTHORIZED)
                        {
                            return Err(e);
                        }
                    }
                    errors += 1;
                    first.get_or_insert(e);
                }
            }
        }
        if let Some(e) = first {
            return Err(e.context(format!("{errors} 条待重试")));
        }
        Ok(())
    }

    fn upload(&self, mut n: Note) -> Result<()> {
        let old = n.updated_at;
        if let Some(p) = n.image_path.as_ref().filter(|_| n.deleted_at.is_none()) {
            let key = format!("{}/{p}", self.key);
            let cached: Option<String> =
                self.db
                    .0
                    .query_row("SELECT (SELECT t FROM cursors WHERE url=?)", [&key], |r| {
                        r.get(0)
                    })?;
            let paths: serde_json::Value = if let Some(j) = cached {
                serde_json::from_str(&j)?
            } else {
                let form = multipart::Form::new()
                    .file("file", self.dir.join(p))
                    .with_context(|| format!("读取图片 {p}"))?;
                let v: serde_json::Value = self
                    .client
                    .post(format!("{}/upload", self.url))
                    .bearer_auth(self.token)
                    .multipart(form)
                    .send()?
                    .error_for_status()?
                    .json()?;
                self.db.0.execute(
                    "INSERT OR REPLACE INTO cursors VALUES(?,?)",
                    [key, v.to_string()],
                )?;
                v
            };
            n.image_path = Some(serde_json::from_value(paths["image_path"].clone())?);
            n.thumb_path = Some(serde_json::from_value(paths["thumb_path"].clone())?);
        }
        let ack: Note = self
            .client
            .post(format!("{}/notes", self.url))
            .bearer_auth(self.token)
            .json(&n)
            .send()?
            .error_for_status()?
            .json()?;
        ensure!(ack.id == n.id, "服务器返回的笔记 ID 不匹配");
        // 仅在版本未变时确认上传，防止慢请求覆盖用户刚写的批注。
        self.db.0.execute(
            "UPDATE notes SET dirty=0 WHERE id=? AND t=?",
            params![ack.id, old],
        )?;
        Ok(())
    }

    fn pull(&self, changed: &mut bool) -> Result<()> {
        let mut cursor: i64 = self.db.0.query_row(
            "SELECT COALESCE((SELECT t FROM cursors WHERE url=?),0)",
            [&self.key],
            |r| r.get(0),
        )?;
        let mut first = None;
        loop {
            let rows: Vec<Note> = self
                .client
                .get(format!("{}/notes?since={cursor}&limit=100", self.url))
                .bearer_auth(self.token)
                .send()?
                .error_for_status()?
                .json()?;
            if rows.is_empty() {
                break;
            }
            for n in rows {
                ensure!(n.updated_at > cursor, "服务器返回了无效游标");
                cursor = n.updated_at;
                match self.receive(n) {
                    Ok(true) => *changed = true,
                    Ok(false) => (),
                    Err(e) => {
                        first.get_or_insert(e);
                    }
                }
                // 缺失的远端图片不会卡住同页后面的文字。下次从首个失败点重试。
                if first.is_none() {
                    self.db.0.execute(
                        "INSERT OR REPLACE INTO cursors VALUES(?,?)",
                        params![self.key, cursor],
                    )?;
                }
            }
        }
        if let Some(e) = first {
            return Err(e);
        }
        Ok(())
    }

    fn receive(&self, mut n: Note) -> Result<bool> {
        n.normalize()?;
        if n.deleted_at.is_none() {
            for p in n.image_path.iter().chain(n.thumb_path.iter()) {
                if !self.dir.join(p).exists() {
                    let bytes = self
                        .client
                        .get(format!("{}/assets/{p}", self.url))
                        .bearer_auth(self.token)
                        .send()?
                        .error_for_status()?
                        .bytes()?;
                    let tmp = self.dir.join(id());
                    fs::write(&tmp, bytes)?;
                    fs::rename(tmp, self.dir.join(p))?;
                }
            }
            if let Some(p) = &n.image_path {
                self.db.0.execute(
                    "INSERT OR REPLACE INTO cursors VALUES(?,?)",
                    [
                        format!("{}/{p}", self.key),
                        serde_json::json!({"image_path":p,"thumb_path":n.thumb_path}).to_string(),
                    ],
                )?;
            }
        }
        let _lock = WRITE.lock().unwrap();
        // 拉取重试时跳过已经写入的内容；有本地编辑则留给下次上传。
        let skip: bool = self.db.0.query_row(
            "SELECT EXISTS(SELECT 1 FROM notes WHERE id=? AND (dirty=1 OR j=?))",
            params![n.id, serde_json::to_string(&n)?],
            |r| r.get(0),
        )?;
        if skip {
            return Ok(false);
        }
        self.db.save_with_options(n, false, false, false)?;
        Ok(true)
    }
}

#[test]
fn cursor_migration_removes_raw_token_and_local_only_is_not_uploaded() -> Result<()> {
    let db = Db::open(":memory:")?;
    let raw_key = "http://127.0.0.1:8787:secret-token";
    let hashed_key = sync_cursor_key("http://127.0.0.1:8787", "secret-token");
    db.0.execute("INSERT INTO cursors VALUES(?,?)", params![raw_key, 42])?;
    db.0.execute(
        "INSERT INTO cursors VALUES(?,?)",
        params![
            format!("{raw_key}/abc.webp"),
            r#"{"image_path":"abc.webp"}"#
        ],
    )?;
    migrate_legacy_cursor_keys(&db, raw_key, &hashed_key)?;
    let raw_left: i64 = db.0.query_row(
        "SELECT COUNT(*) FROM cursors WHERE url LIKE '%secret-token%'",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(raw_left, 0);
    let migrated_t: i64 =
        db.0.query_row("SELECT t FROM cursors WHERE url=?", [&hashed_key], |r| {
            r.get(0)
        })?;
    assert_eq!(migrated_t, 42);

    // local_only 笔记不得进入 uploads 查询。
    db.save(
        Note {
            content: "仅本机".into(),
            local_only: true,
            ..Default::default()
        },
        true,
        false,
    )?;
    let pending: i64 = db.0.query_row(
        "SELECT COUNT(*) FROM notes WHERE dirty=1 AND IFNULL(json_extract(j,'$.local_only'),0)=0",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(pending, 0);
    Ok(())
}

#[test]
fn dirty_edits_survive_download_and_tombstones_need_no_image() -> Result<()> {
    let db = Db::open(":memory:")?;
    let tmp = std::env::temp_dir().join(id());
    let remote = Remote {
        db: &db,
        dir: &tmp,
        url: "",
        token: "",
        key: String::new(),
        client: Client::new(),
    };
    let mut n = db.save(
        Note {
            content: "本地改动".into(),
            ..Default::default()
        },
        true,
        false,
    )?;
    n.content = "旧版本".into();
    assert!(!remote.receive(n.clone())?);
    assert_eq!(db.get(&n.id)?.content, "本地改动");
    let tombstone = Note {
        id: id(),
        image_path: Some(format!("{}.webp", id())),
        deleted_at: Some(now()),
        updated_at: now(),
        created_at: now(),
        ..Default::default()
    };
    assert!(remote.receive(tombstone.clone())?);
    assert!(!remote.receive(tombstone.clone())?);
    assert!(db.get(&tombstone.id)?.deleted_at.is_some());
    Ok(())
}

#[test]
fn layout_config_defaults_and_clamps() {
    let mut legacy: Config = serde_json::from_str(r#"{"theme":"晨纸海棠"}"#).unwrap();
    legacy.sanitized_layout();
    assert_eq!(legacy.zone_left_pct, 10);
    assert_eq!(legacy.zone_right_pct, 10);
    assert_eq!(legacy.zone_left_action, "select");
    assert_eq!(legacy.zone_mid_action, "detail");
    assert_eq!(legacy.zone_right_action, "archive");
    assert_eq!(legacy.card_base_height, 116);

    let mut invalid = Config {
        zone_left_pct: 45,
        zone_right_pct: 45,
        zone_left_action: "bogus".into(),
        zone_mid_action: "bad".into(),
        zone_right_action: "nope".into(),
        card_base_height: 999,
        ..Default::default()
    };
    invalid.sanitized_layout();
    assert_eq!(invalid.zone_left_pct, 40);
    assert_eq!(invalid.zone_right_pct, 30);
    assert_eq!(invalid.card_base_height, 220);
    assert_eq!(invalid.zone_left_action, "select");
    assert_eq!(invalid.zone_mid_action, "detail");
    assert_eq!(invalid.zone_right_action, "archive");
}
