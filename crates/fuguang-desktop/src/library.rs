use super::*;
use fuguang_core::search::{format_delta, parse_query, SearchParams};
use slint::Model;
const SIZE: i32 = 12;
// 桌面端默认按东八区切分“今天/上周”等自然日期，避免引入额外时间库依赖。
const DEFAULT_TZ_OFFSET_MS: i64 = 8 * 3600 * 1000;
static REV: AtomicUsize = AtomicUsize::new(0);
pub struct Query {
    rev: usize,
    page: i32,
    review: bool,
    filter: String,
    q: String,
    ignore_time: bool,
    ignore_device: bool,
    ignore_image: bool,
}
impl Query {
    pub fn from(u: &Main) -> Self {
        Self {
            rev: REV.fetch_add(1, Ordering::Relaxed) + 1,
            page: u.get_page().max(0),
            review: false,
            filter: u.get_filter().into(),
            q: u.get_query().into(),
            ignore_time: u.get_ignore_time(),
            ignore_device: u.get_ignore_device(),
            ignore_image: u.get_ignore_image(),
        }
    }
    fn stale(&self) -> bool {
        self.rev != REV.load(Ordering::Relaxed)
    }
    fn params(&self, now_ms: i64) -> (SearchParams, Option<String>, Option<String>, bool) {
        let (status, sidebar_device) = match self.filter.as_str() {
            "待复盘" => ("inbox", ""),
            "已归档" => ("archived", ""),
            "桌面软件" => ("", "desktop"),
            "手机拍照" => ("", "mobile_camera"),
            "手机截屏" => ("", "mobile_screenshot"),
            "手机图片" => ("", "mobile_image"),
            "手机文字" => ("", "mobile_text"),
            _ => ("", ""),
        };
        let tag = self.filter.strip_prefix('#').unwrap_or("");
        let parsed = if self.review {
            Default::default()
        } else {
            parse_query(&self.q, now_ms, DEFAULT_TZ_OFFSET_MS)
        };
        let time_chip = if !self.ignore_time {
            parsed.time_label.clone()
        } else {
            None
        };
        let device_chip = if !self.ignore_device && sidebar_device.is_empty() {
            parsed.device_label.clone()
        } else {
            None
        };
        let image_chip = !self.ignore_image && parsed.has_image;
        let device = if !sidebar_device.is_empty() {
            sidebar_device.to_owned()
        } else if !self.ignore_device {
            parsed.device.clone().unwrap_or_default()
        } else {
            String::new()
        };
        let sp = SearchParams {
            status: status.into(),
            device,
            tag: tag.into(),
            keywords: parsed.keywords,
            since_ms: if !self.ignore_time {
                parsed.since_ms
            } else {
                None
            },
            until_ms: if !self.ignore_time {
                parsed.until_ms
            } else {
                None
            },
            has_image: image_chip,
            scope_id: None,
            limit: if self.review { -1 } else { SIZE as i64 },
            offset: if self.review {
                0
            } else {
                (self.page * SIZE) as i64
            },
        };
        (sp, time_chip, device_chip, image_chip)
    }
    // 统一复用 core 检索语义。复盘仅保留文本和图片引用，切换条目后单独读图。
    fn update(self, db: &Db, dir: &Path) -> Result<()> {
        if self.stale() {
            return Ok(());
        }
        let (sp, time_chip, device_chip, image_chip) = self.params(now());
        let has_keywords = !sp.keywords.is_empty();
        let (found, more) = db.search(&sp)?;
        let more = !self.review && more;
        let labels=db.0.prepare_cached("SELECT DISTINCT value FROM notes,json_each(j,'$.tags') WHERE json_extract(j,'$.deleted_at') IS NULL ORDER BY value")?.query_map([],|r|r.get::<_,String>(0))?.collect::<Result<Vec<_>,_>>()?;
        let mut rows = vec![];
        for hit in found {
            if self.stale() {
                return Ok(());
            }
            let pic = if self.review {
                None
            } else {
                pixels(dir, hit.note.thumb_path.as_ref())
            };
            rows.push((hit, pic))
        }
        on_main(move |u| {
            let in_list = u.get_mode() == "list" || !u.get_query().is_empty();
            if self.stale() || !u.window().is_visible() || !in_list {
                return;
            }
            u.set_time_chip(time_chip.unwrap_or_default().into());
            u.set_device_chip(device_chip.unwrap_or_default().into());
            u.set_image_chip(image_chip);
            if rows.is_empty() && self.page > 0 && !self.review {
                u.set_page(self.page - 1);
                u.invoke_refresh();
                return;
            }
            let rows = rows
                .into_iter()
                .map(|(hit, p)| {
                    let no_ocr_hint =
                        hit.note.image_path.is_some() && hit.note.ocr_text.is_empty() && has_keywords;
                    let reason = if has_keywords {
                        hit.match_reason
                    } else {
                        String::new()
                    };
                    row_from_note(hit.note, p, reason, no_ocr_hint)
                })
                .collect::<Vec<_>>();
            // 列表刷新时同步更新当前打开详情弹层的元数据与状态。
            if u.get_detail_open() {
                let open_key = u.get_detail_row().key;
                if let Some(updated) = rows.iter().find(|r| r.key == open_key) {
                    u.set_detail_row(updated.clone());
                }
            }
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

/// 统一换行并折叠多余空行，避免 CRLF 在 FemtoVG 渲染卡片时产生异常行距。
fn normalize_display_text(s: &str) -> String {
    let normalized = s.replace("\r\n", "\n").replace('\r', "\n");
    let mut out = String::with_capacity(normalized.len());
    let mut blank_run = 0;
    for line in normalized.split('\n') {
        if line.trim().is_empty() {
            blank_run += 1;
            if blank_run <= 1 && !out.is_empty() {
                out.push('\n');
            }
        } else {
            blank_run = 0;
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(line.trim_end());
        }
    }
    out
}

pub fn row_from_note(n: Note, p: Option<Pixels>, reason: String, no_ocr_hint: bool) -> Row {
    let has_title = !n.source_title.is_empty();
    let selected = SELECTED_IDS.lock().unwrap().contains(&n.id);
    let safe_url = n.safe_display_url().unwrap_or_default();
    let meta = format_meta(&n);
    Row {
        key: n.id.into(),
        body: normalize_display_text(&n.content).into(),
        meta: meta.into(),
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
        has_title,
        local_only: n.local_only,
        reason: reason.into(),
        no_ocr_hint,
        selected,
        safe_url: safe_url.into(),
    }
}

/// 整数历法换算（Howard Hinnant 算法），避免引入额外时间库依赖。
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (y + i64::from(m <= 2), m as u32, d as u32)
}

/// 生成用户一眼能认出的本地时间线索。
pub fn format_time(created_at_ms: i64, now_ms: i64, tz_offset_ms: i64) -> String {
    if created_at_ms <= 0 {
        return String::new();
    }
    let diff_ms = now_ms - created_at_ms;
    if (0..60_000).contains(&diff_ms) {
        return "刚刚".into();
    }
    if (60_000..3_600_000).contains(&diff_ms) {
        return format!("{} 分钟前", diff_ms / 60_000);
    }
    let day_ms = 86_400_000i64;
    let local_created = created_at_ms + tz_offset_ms;
    let local_now = now_ms + tz_offset_ms;
    let c_day = local_created.div_euclid(day_ms);
    let n_day = local_now.div_euclid(day_ms);
    let tod_sec = local_created.rem_euclid(day_ms) / 1000;
    let hh = tod_sec / 3600;
    let mm = (tod_sec % 3600) / 60;
    let day_diff = n_day - c_day;
    if day_diff == 0 {
        return format!("今天 {hh:02}:{mm:02}");
    }
    if day_diff == 1 {
        return format!("昨天 {hh:02}:{mm:02}");
    }
    if (2..=6).contains(&day_diff) {
        return format!("{day_diff} 天前");
    }
    let (cy, cm, cd) = civil_from_days(c_day);
    let (ny, _, _) = civil_from_days(n_day);
    if cy == ny {
        format!("{cm:02}-{cd:02} {hh:02}:{mm:02}")
    } else {
        format!("{cy}-{cm:02}-{cd:02}")
    }
}

/// 诚实展示来源：剪贴板回退不把前台应用伪装为内容作者，网页卡片不重复展示标题。
pub fn format_meta(n: &Note) -> String {
    let base_device = match n.source_device.as_str() {
        "mobile_camera" => "手机拍照",
        "mobile_screenshot" => "手机截屏",
        "mobile_image" => "手机图片",
        "mobile_text" => "手机文字",
        _ => "桌面软件",
    };
    let source = match n.capture_method.as_str() {
        "web_page" => {
            if n.source_app.is_empty() {
                "网页".into()
            } else {
                format!("网页 · {}", n.source_app)
            }
        }
        "selection_image" => {
            if n.source_app.is_empty() {
                "图片".into()
            } else {
                format!("{} · 图片", n.source_app)
            }
        }
        "clipboard_image" => {
            if n.source_app.is_empty() {
                "剪贴板图片".into()
            } else {
                format!("剪贴板图片 · 收录时前台: {}", n.source_app)
            }
        }
        "clipboard_text" => {
            if n.source_app.is_empty() {
                "剪贴板文字".into()
            } else {
                format!("剪贴板文字 · 收录时前台: {}", n.source_app)
            }
        }
        _ if !n.source_app.is_empty() => n.source_app.clone(),
        _ => base_device.into(),
    };
    let mut parts = Vec::new();
    let when = format_time(n.created_at, now(), DEFAULT_TZ_OFFSET_MS);
    if !when.is_empty() {
        parts.push(when);
    }
    parts.push(source);
    let duplicate_web_title =
        n.capture_method == "web_page" && n.source_title.trim() == n.content.trim();
    if !n.source_title.is_empty() && !duplicate_web_title {
        parts.push(n.source_title.clone());
    }
    if n.local_only {
        parts.push("已断开同步".into());
    }
    parts.join("   ·   ")
}

pub enum Read {
    List(Query),
    Stage,
    Detail(String),
    ReviewDeck {
        exclude_ids: Vec<String>,
        include_old: bool,
    },
    Preview(i32, String),
    Full(String),
    Nearby(String),
    PrivacyRules,
    Scopes,
}
pub fn worker(root: PathBuf, rx: mpsc::Receiver<Read>) -> Result<()> {
    let dir = root.join("assets");
    fs::create_dir_all(&dir)?;
    let db = Db::open(root.join("notes.sqlite"))?;
    for request in rx {
        let res = (|| -> Result<()> {
            match request {
                Read::List(q) => q.update(&db, &dir)?,
                Read::Stage => {
                    let sp = SearchParams {
                        limit: 100,
                        offset: 0,
                        ..Default::default()
                    };
                    let (found, _) = db.search(&sp)?;
                    let labels = db
                        .0
                        .prepare_cached("SELECT DISTINCT value FROM notes,json_each(j,'$.tags') WHERE json_extract(j,'$.deleted_at') IS NULL ORDER BY value")?
                        .query_map([], |r| r.get::<_, String>(0))?
                        .collect::<Result<Vec<_>, _>>()?;
                    on_main(move |u| {
                        if !u.window().is_visible()
                            || u.get_mode() != "stage"
                            || !u.get_query().is_empty()
                        {
                            return;
                        }
                        let rows: Vec<Row> = found
                            .into_iter()
                            .map(|h| row_from_note(h.note, None, String::new(), false))
                            .collect();
                        let has_rows = !rows.is_empty();
                        u.set_rows(ModelRc::new(VecModel::from(rows)));
                        u.set_labels(ModelRc::new(VecModel::from(
                            labels.into_iter().map(Into::into).collect::<Vec<_>>(),
                        )));
                        u.invoke_clamp_pos();
                        if has_rows {
                            u.invoke_preview(u.get_pos());
                        } else {
                            u.set_review_pic(slint::Image::default());
                            u.set_stage_has_nearby(false);
                        }
                    });
                }
                Read::Detail(key) => {
                    let n = db.get(&key)?;
                    let has_nearby = !db
                        .nearby(&key, 20 * 60 * 1000, 1, None)
                        .unwrap_or_default()
                        .is_empty();
                    let p = pixels(&dir, n.image_path.as_ref().or(n.thumb_path.as_ref()));
                    on_main(move |u| {
                        if !u.window().is_visible() {
                            return;
                        }
                        let row = row_from_note(n, None, String::new(), false);
                        u.set_detail_body(row.body.clone());
                        u.set_detail_comment(row.comment.clone());
                        u.set_detail_has_nearby(has_nearby);
                        u.set_detail_save_state("自动保存已就绪".into());
                        u.set_detail_row(row);
                        u.set_detail_pic(picture(p));
                        u.set_detail_open(true);
                    });
                }
                Read::ReviewDeck {
                    exclude_ids,
                    include_old,
                } => {
                    let deck = db.build_review_deck(now(), include_old, 5, &exclude_ids)?;
                    // 记录当前轮次每个卡片的 updated_at 快照，供写入/撤销时检测并发修改。
                    {
                        let mut vers = REVIEW_VERSIONS.lock().unwrap();
                        vers.clear();
                        for n in &deck {
                            vers.insert(n.id.clone(), n.updated_at);
                        }
                    }
                    on_main(move |u| {
                        if !u.window().is_visible() || u.get_mode() != "review" {
                            return;
                        }
                        let rows: Vec<Row> = deck
                            .into_iter()
                            .map(|n| row_from_note(n, None, String::new(), false))
                            .collect();
                        let first_id = rows.first().map(|r| r.key.clone()).unwrap_or_default();
                        u.set_rows(ModelRc::new(VecModel::from(rows)));
                        u.set_pos(0);
                        u.invoke_clamp_pos();
                        if !first_id.is_empty() {
                            u.invoke_preview(0);
                        }
                    });
                }
                Read::Preview(i, key) => {
                    let n = db.get(&key)?;
                    let has_nearby = !db
                        .nearby(&key, 20 * 60 * 1000, 1, None)
                        .unwrap_or_default()
                        .is_empty();
                    let p = pixels(&dir, n.image_path.as_ref().or(n.thumb_path.as_ref()));
                    on_main(move |u| {
                        let m = u.get_mode();
                        let on_stage = (m == "stage" || m == "review") && u.get_query().is_empty();
                        if on_stage
                            && u.get_pos() == i
                            && u.get_rows()
                                .row_data(i as usize)
                                .is_some_and(|r| r.key == key.as_str())
                        {
                            u.set_review_pic(picture(p));
                            u.set_stage_has_nearby(has_nearby);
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
                Read::Nearby(key) => {
                    let anchor_meta = db.get(&key).map(|n| format_meta(&n)).unwrap_or_default();
                    let items = db.nearby(&key, 20 * 60 * 1000, 2, None)?;
                    on_main(move |u| {
                        if !u.window().is_visible() {
                            return;
                        }
                        let rows = items
                            .into_iter()
                            .map(|h| NearRow {
                                body: if h.note.content.trim().is_empty() && h.note.image_path.is_some() {
                                    "[图片记录]".into()
                                } else {
                                    h.note.content.clone().into()
                                },
                                meta: format_meta(&h.note).into(),
                                delta: format_delta(h.delta_ms).into(),
                                key: h.note.id.into(),
                            })
                            .collect::<Vec<_>>();
                        u.set_nearby_anchor_meta(anchor_meta.into());
                        u.set_nearby_rows(ModelRc::new(VecModel::from(rows)));
                        u.set_nearby_open(true);
                    })
                }
                Read::PrivacyRules => {
                    let apps = db.hidden_title_apps()?.join(" ");
                    on_main(move |u| u.set_hidden_apps(apps.into()));
                }
                Read::Scopes => {
                    let list = db.list_mcp_scopes()?;
                    let now_ms = now();
                    on_main(move |u| {
                        let rows = list
                            .into_iter()
                            .map(|s| {
                                let active = s.revoked_at.is_none()
                                    && s.expires_at.is_none_or(|e| e > now_ms);
                                let status = if s.revoked_at.is_some() {
                                    "已撤销"
                                } else if s.expires_at.is_some_and(|e| e <= now_ms) {
                                    "已过期"
                                } else {
                                    "有效"
                                };
                                let mut perms = vec!["正文"];
                                if s.allow_reflection {
                                    perms.push("批注");
                                }
                                if s.allow_source {
                                    perms.push("来源");
                                }
                                if s.allow_images {
                                    perms.push("OCR");
                                }
                                ScopeRow {
                                    id: s.scope_id.into(),
                                    label: s.label.into(),
                                    detail: format!(
                                        "{status} · {} 项 · 允许: {}",
                                        s.note_count,
                                        perms.join("/")
                                    )
                                    .into(),
                                    active,
                                }
                            })
                            .collect::<Vec<_>>();
                        u.set_scopes(ModelRc::new(VecModel::from(rows)));
                    });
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
        ignore_time: false,
        ignore_device: false,
        ignore_image: false,
    };
    let (sp, ..) = q.params(now());
    assert_eq!(db.search(&sp)?.0.len(), 4);
    q.review = true;
    let (sp, ..) = q.params(now());
    assert_eq!(db.search(&sp)?.0.len(), 16);
    Ok(())
}

#[test]
fn format_time_covers_recent_today_yesterday_and_dates() {
    // 2026-12-31 13:30:00 UTC+8
    let now_ms = 1_798_695_000_000i64;
    assert_eq!(format_time(now_ms - 10_000, now_ms, DEFAULT_TZ_OFFSET_MS), "刚刚");
    assert_eq!(
        format_time(now_ms - 5 * 60_000, now_ms, DEFAULT_TZ_OFFSET_MS),
        "5 分钟前"
    );
    assert!(format_time(now_ms - 2 * 3_600_000, now_ms, DEFAULT_TZ_OFFSET_MS).starts_with("今天 "));
    assert!(format_time(now_ms - 24 * 3_600_000, now_ms, DEFAULT_TZ_OFFSET_MS).starts_with("昨天 "));
    assert_eq!(
        format_time(now_ms - 3 * 86_400_000, now_ms, DEFAULT_TZ_OFFSET_MS),
        "3 天前"
    );
    assert!(format_time(now_ms - 400 * 86_400_000, now_ms, DEFAULT_TZ_OFFSET_MS).starts_with("2025-"));
}
