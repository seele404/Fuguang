use super::*;
use slint::Model;
const SIZE: i32 = 12;
static REV: AtomicUsize = AtomicUsize::new(0);
pub struct Query {
    rev: usize,
    page: i32,
    review: bool,
    filter: String,
    q: String,
}
impl Query {
    pub fn from(u: &Main) -> Self {
        Self {
            rev: REV.fetch_add(1, Ordering::Relaxed) + 1,
            page: u.get_page().max(0),
            review: u.get_review(),
            filter: u.get_filter().into(),
            q: u.get_query().into(),
        }
    }
    fn stale(&self) -> bool {
        self.rev != REV.load(Ordering::Relaxed)
    }
    // 先在数据库内过滤再分页。复盘仅保留文本和图片引用，切换条目后单独读图。
    fn select(&self, db: &Db) -> Result<Vec<Note>> {
        let (status, device) = match self.filter.as_str() {
            "待复盘" => ("inbox", ""),
            "已归档" => ("archived", ""),
            "桌面软件" => ("", "desktop"),
            "手机拍照" => ("", "mobile_camera"),
            "手机截屏" => ("", "mobile_screenshot"),
            _ => ("", ""),
        };
        let tag = self.filter.strip_prefix('#').unwrap_or("");
        let mut sql=db.0.prepare_cached("SELECT j FROM notes WHERE json_extract(j,'$.deleted_at') IS NULL
AND (?1='' OR json_extract(j,'$.status')=?1)
AND (?2='' OR json_extract(j,'$.source_device')=?2)
AND (?3='' OR EXISTS(SELECT 1 FROM json_each(j,'$.tags') WHERE value=?3))
AND (?4='' OR id IN (SELECT id FROM search WHERE search MATCH ?5 UNION SELECT id FROM search WHERE instr(lower(body),lower(?4))>0))
ORDER BY t DESC,id LIMIT ?6 OFFSET ?7")?;
        let rows = sql.query_map(
            params![
                status,
                device,
                tag,
                self.q,
                format!("\"{}\"", self.q.replace('"', "\"\"")),
                if self.review { -1 } else { SIZE + 1 },
                if self.review { 0 } else { self.page * SIZE }
            ],
            |r| r.get::<_, String>(0),
        )?;
        rows.map(|row| Ok(serde_json::from_str(&row?)?)).collect()
    }
    fn update(self, db: &Db, dir: &Path) -> Result<()> {
        if self.stale() {
            return Ok(());
        }
        let mut found = self.select(db)?;
        let more = !self.review && found.len() > SIZE as usize;
        if more {
            found.truncate(SIZE as usize)
        }
        let labels=db.0.prepare_cached("SELECT DISTINCT value FROM notes,json_each(j,'$.tags') WHERE json_extract(j,'$.deleted_at') IS NULL ORDER BY value")?.query_map([],|r|r.get::<_,String>(0))?.collect::<Result<Vec<_>,_>>()?;
        let mut rows = vec![];
        for n in found {
            if self.stale() {
                return Ok(());
            }
            let pic = if self.review {
                None
            } else {
                pixels(dir, n.thumb_path.as_ref())
            };
            rows.push((n, pic))
        }
        on_main(move |u| {
            if self.stale() || !u.window().is_visible() || self.review != u.get_review() {
                return;
            }
            if rows.is_empty() && self.page > 0 && !self.review {
                u.set_page(self.page - 1);
                u.invoke_refresh();
                return;
            }
            let rows = rows
                .into_iter()
                .map(|(n, p)| {
                    let source = if !n.source_app.is_empty() {
                        n.source_app
                    } else {
                        match n.source_device.as_str() {
                            "mobile_camera" => "手机拍照",
                            "mobile_screenshot" => "手机截屏",
                            _ => "桌面软件",
                        }
                        .into()
                    };
                    Row {
                        key: n.id.into(),
                        body: n.content.into(),
                        meta: if n.source_title.is_empty() {
                            source.into()
                        } else {
                            format!("{source}   ·   {}", n.source_title).into()
                        },
                        tags: n
                            .tags
                            .iter()
                            .map(|t| format!("#{t}"))
                            .collect::<Vec<_>>()
                            .join(" ")
                            .into(),
                        comment: n.reflection.into(),
                        has: n.image_path.is_some(),
                        pic: picture(p),
                        archived: n.status == "archived",
                    }
                })
                .collect::<Vec<_>>();
            u.set_rows(ModelRc::new(VecModel::from(rows)));
            u.set_more(more);
            u.set_labels(ModelRc::new(VecModel::from(
                labels.into_iter().map(Into::into).collect::<Vec<_>>(),
            )));
            u.invoke_clamp_pos();
            if self.review {
                u.invoke_preview(u.get_pos())
            }
        });
        Ok(())
    }
}
pub enum Read {
    List(Query),
    Preview(i32, String),
    Full(String),
}
pub fn worker(root: PathBuf, rx: mpsc::Receiver<Read>) -> Result<()> {
    let dir = root.join("assets");
    fs::create_dir_all(&dir)?;
    let db = Db::open(root.join("notes.sqlite"))?;
    for request in rx {
        let res = (|| -> Result<()> {
            match request {
                Read::List(q) => q.update(&db, &dir)?,
                Read::Preview(i, key) => {
                    let n = db.get(&key)?;
                    let p = pixels(&dir, n.thumb_path.as_ref());
                    on_main(move |u| {
                        if u.get_review()
                            && u.get_pos() == i
                            && u.get_rows()
                                .row_data(i as usize)
                                .is_some_and(|r| r.key == key.as_str())
                        {
                            u.set_review_pic(picture(p))
                        }
                    })
                }
                Read::Full(key) => {
                    let p = pixels(&dir, db.get(&key)?.image_path.as_ref());
                    on_main(move |u| {
                        if u.window().is_visible() && p.is_some() {
                            u.set_large(picture(p));
                            u.set_zoom(true)
                        }
                    })
                }
            }
            Ok(())
        })();
        if let Err(e) = res {
            notify(&e.to_string())
        }
    }
    Ok(())
}
#[test]
fn filter_then_page() -> Result<()> {
    let db = Db::open(":memory:")?;
    for i in 0..20 {
        db.save(
            Note {
                content: format!("闪念 {i}"),
                status: if i % 5 == 0 { "archived" } else { "inbox" }.into(),
                ..Default::default()
            },
            true,
            false,
        )?;
    }
    let mut q = Query {
        rev: 0,
        page: 1,
        review: false,
        filter: "待复盘".into(),
        q: "闪念".into(),
    };
    assert_eq!(q.select(&db)?.len(), 4);
    q.review = true;
    assert_eq!(q.select(&db)?.len(), 16);
    Ok(())
}
