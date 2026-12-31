use super::*;
use anyhow::{ensure, Context};
use reqwest::blocking::{multipart, Client};
use serde::{Deserialize, Serialize};

#[derive(Default, Serialize, Deserialize, Clone)]
#[serde(default)]
pub struct Config {
    pub url: String,
    pub token: String,
    pub path: String,
    pub light: bool,
}
pub fn config(root: &Path) -> Config {
    fs::read(root.join("settings.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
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

fn exchange(db: &Db, dir: &Path, url: &str, token: &str, changed: &mut bool) -> Result<()> {
    let remote = Remote {
        db,
        dir,
        url,
        token,
        key: format!("{url}:{token}"),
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
            "SELECT IFNULL(MAX(t),0) FROM notes WHERE dirty=1",
            [],
            |r| r.get(0),
        )?;
        while after < until {
            let page = {
                let mut st = self.db.0.prepare(
                    "SELECT j FROM notes WHERE dirty=1 AND t>? AND t<=? ORDER BY t LIMIT 32",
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
        self.db.save(n, false, false)?;
        Ok(true)
    }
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
