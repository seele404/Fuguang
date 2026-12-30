use super::*;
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
pub fn sync(root: &Path, w: &slint::Weak<Main>) -> Result<String> {
    let cfg = config(root);
    let db = Db::open(root.join("notes.sqlite"))?;
    let dir = root.join("assets");
    if !cfg.path.is_empty() {
        let out = Path::new(&cfg.path);
        for n in db.list(Some(0), "", "", false)? {
            n.export(&dir, out)?
        }
    }
    let url = cfg.url.trim_end_matches('/');
    if url.is_empty() {
        return Ok("仅本地保存".into());
    }
    let c = Client::builder()
        .timeout(Duration::from_secs(25))
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let notes = format!("{url}/notes");
    let key = format!("{}:{}", url, cfg.token);
    let mut cursor =
        db.0.query_row("SELECT t FROM cursors WHERE url=?", [&key], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap_or(0);
    // 仅在版本未变时确认上传，防止慢请求覆盖用户刚写的批注。
    for mut n in db.list(Some(0), "", "", true)? {
        let old = n.updated_at;
        if let Some(p) = &n.image_path {
            let map =
                db.0.query_row(
                    "SELECT t FROM cursors WHERE url=?",
                    [format!("{key}/{p}")],
                    |r| r.get::<_, String>(0),
                )
                .ok();
            let paths: serde_json::Value = if let Some(j) = map {
                serde_json::from_str(&j)?
            } else {
                let v: serde_json::Value = c
                    .post(format!("{url}/upload"))
                    .bearer_auth(&cfg.token)
                    .multipart(multipart::Form::new().file("file", dir.join(p))?)
                    .send()?
                    .error_for_status()?
                    .json()?;
                db.0.execute(
                    "INSERT OR REPLACE INTO cursors VALUES(?,?)",
                    [format!("{key}/{p}"), v.to_string()],
                )?;
                v
            };
            n.image_path = Some(serde_json::from_value(paths["image_path"].clone())?);
            n.thumb_path = Some(serde_json::from_value(paths["thumb_path"].clone())?);
        }
        let ack: Note = c
            .post(&notes)
            .bearer_auth(&cfg.token)
            .json(&n)
            .send()?
            .error_for_status()?
            .json()?;
        db.0.execute(
            "UPDATE notes SET dirty=0 WHERE id=? AND t=?",
            params![ack.id, old],
        )?;
    }
    let mut changed = false;
    loop {
        let rows: Vec<Note> = c
            .get(format!("{notes}?since={cursor}&limit=100"))
            .bearer_auth(&cfg.token)
            .send()?
            .error_for_status()?
            .json()?;
        if rows.is_empty() {
            break;
        }
        for mut n in rows {
            n.normalize()?;
            anyhow::ensure!(n.updated_at > cursor);
            for p in n.image_path.iter().chain(n.thumb_path.iter()) {
                if !dir.join(p).exists() {
                    let bytes = c
                        .get(format!("{url}/assets/{p}"))
                        .bearer_auth(&cfg.token)
                        .send()?
                        .error_for_status()?
                        .bytes()?;
                    let tmp = dir.join(id());
                    fs::write(&tmp, bytes)?;
                    fs::rename(tmp, dir.join(p))?;
                }
            }
            if let Some(p) = &n.image_path {
                db.0.execute(
                    "INSERT OR REPLACE INTO cursors VALUES(?,?)",
                    [
                        format!("{key}/{p}"),
                        serde_json::json!({"image_path":p,"thumb_path":n.thumb_path}).to_string(),
                    ],
                )?;
            }
            cursor = n.updated_at;
            let _lock = WRITE.lock().unwrap();
            if db.0.query_row(
                "SELECT count(*) FROM notes WHERE id=? AND dirty=1",
                [&n.id],
                |r| r.get::<_, i32>(0),
            )? == 0
            {
                db.save(n.clone(), false, false)?;
                changed = true;
            }
            db.0.execute(
                "INSERT OR REPLACE INTO cursors VALUES(?,?)",
                params![key, cursor],
            )?;
        }
    }
    if changed {
        w.upgrade_in_event_loop(|ui| ui.invoke_refresh())?;
        if !cfg.path.is_empty() {
            for n in db.list(Some(0), "", "", false)? {
                n.export(&dir, Path::new(&cfg.path))?
            }
        }
    }
    Ok("已同步".into())
}
