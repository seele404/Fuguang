//! 统一检索、自然语言条件解析与「看看当时」邻近查询。
//! 列表、桌面复盘与未来只读 MCP 共用同一套 SQL 过滤语义，避免范围与排序分叉。

use crate::{params, Db, Note, SqlResult, SqlValue};
use anyhow::Result;
use rusqlite::params_from_iter;

const DAY_MS: i64 = 86_400_000;

/// 自然语言搜索词解析后的结构化条件，保留未识别的原文词项。
#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub struct ParsedQuery {
    pub keywords: Vec<String>,
    pub since_ms: Option<i64>,
    pub until_ms: Option<i64>,
    pub time_label: Option<String>,
    pub device: Option<String>,
    pub device_label: Option<String>,
    pub has_image: bool,
}

/// 统一检索参数；scope_id 非空时在 SQL 层强制限定可见集合。
#[derive(Clone, Default, Debug)]
pub struct SearchParams {
    pub status: String,
    pub device: String,
    pub tag: String,
    pub keywords: Vec<String>,
    pub since_ms: Option<i64>,
    pub until_ms: Option<i64>,
    pub has_image: bool,
    pub scope_id: Option<String>,
    pub limit: i64,
    pub offset: i64,
}

#[derive(Clone, Debug)]
pub struct SearchHit {
    pub note: Note,
    pub match_reason: String,
}

#[derive(Clone, Debug)]
pub struct NearbyHit {
    pub note: Note,
    pub delta_ms: i64,
}

/// Howard Hinnant 算法：公历年月日 -> 自 1970-01-01 起的天数。
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let m = m as i64;
    let d = d as i64;
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Howard Hinnant 算法：自 1970-01-01 起的天数 -> (年, 月, 日)。
pub fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m as u32, d as u32)
}

/// 格式化粗粒度日期（YYYY-MM-DD），不暴露精确秒级时间戳。
pub fn format_date_utc(ms: i64, tz_offset_ms: i64) -> String {
    let day = (ms + tz_offset_ms).div_euclid(DAY_MS);
    let (y, m, d) = civil_from_days(day);
    format!("{y:04}-{m:02}-{d:02}")
}

fn day_start_utc(day_index: i64, tz_offset_ms: i64) -> i64 {
    day_index * DAY_MS - tz_offset_ms
}

fn parse_time_token(token: &str, now_ms: i64, tz_offset_ms: i64) -> Option<(i64, i64, &'static str)> {
    let today = (now_ms + tz_offset_ms).div_euclid(DAY_MS);
    // 1970-01-01 是星期四 (3)；计算周一=0..周日=6。
    let weekday = (today + 3).rem_euclid(7);
    let (y, m, _d) = civil_from_days(today);
    match token {
        "今天" => Some((
            day_start_utc(today, tz_offset_ms),
            day_start_utc(today + 1, tz_offset_ms) - 1,
            "今天",
        )),
        "昨天" => Some((
            day_start_utc(today - 1, tz_offset_ms),
            day_start_utc(today, tz_offset_ms) - 1,
            "昨天",
        )),
        "本周" | "这周" => Some((
            day_start_utc(today - weekday, tz_offset_ms),
            day_start_utc(today + 1, tz_offset_ms) - 1,
            "本周",
        )),
        "上周" => {
            let start = today - weekday - 7;
            Some((
                day_start_utc(start, tz_offset_ms),
                day_start_utc(start + 7, tz_offset_ms) - 1,
                "上周",
            ))
        }
        "近7天" => Some((
            day_start_utc(today - 6, tz_offset_ms),
            day_start_utc(today + 1, tz_offset_ms) - 1,
            "近7天",
        )),
        "近30天" => Some((
            day_start_utc(today - 29, tz_offset_ms),
            day_start_utc(today + 1, tz_offset_ms) - 1,
            "近30天",
        )),
        "本月" => {
            let start = days_from_civil(y, m, 1);
            Some((
                day_start_utc(start, tz_offset_ms),
                day_start_utc(today + 1, tz_offset_ms) - 1,
                "本月",
            ))
        }
        "上月" => {
            let (py, pm) = if m == 1 { (y - 1, 12) } else { (y, m - 1) };
            let start = days_from_civil(py, pm, 1);
            let end = days_from_civil(y, m, 1);
            Some((
                day_start_utc(start, tz_offset_ms),
                day_start_utc(end, tz_offset_ms) - 1,
                "上月",
            ))
        }
        _ => None,
    }
}

fn parse_device_token(token: &str) -> Option<(&'static str, &'static str)> {
    match token {
        "手机拍的" | "拍照" => Some(("mobile_camera", "手机拍照")),
        "手机截屏" | "截屏" => Some(("mobile_screenshot", "手机截屏")),
        "手机图片" => Some(("mobile_image", "手机图片")),
        "手机文字" => Some(("mobile_text", "手机文字")),
        "手机" => Some(("mobile_all", "手机")),
        "桌面" | "桌面软件" => Some(("desktop", "桌面软件")),
        _ => None,
    }
}

/// 将用户输入的碎片词解析为可移除的显式筛选条件，未识别部分原样保留为关键词。
pub fn parse_query(raw: &str, now_ms: i64, tz_offset_ms: i64) -> ParsedQuery {
    let mut parsed = ParsedQuery::default();
    const TIME_PREFIXES: &[&str] = &["上周", "本周", "这周", "昨天", "今天", "近7天", "近30天", "本月", "上月"];
    const DEVICE_PREFIXES: &[&str] = &["手机拍的", "手机截屏", "手机图片", "手机文字"];

    for orig in raw.split_whitespace() {
        let mut rest = orig;
        let mut matched_any = false;
        loop {
            if parsed.time_label.is_none() {
                if let Some((s, e, lbl)) = parse_time_token(rest, now_ms, tz_offset_ms) {
                    parsed.since_ms = Some(s);
                    parsed.until_ms = Some(e);
                    parsed.time_label = Some(lbl.into());
                    rest = "";
                    matched_any = true;
                    break;
                }
                if let Some(p) = TIME_PREFIXES.iter().find(|p| rest.starts_with(*p)) {
                    if let Some((s, e, lbl)) = parse_time_token(p, now_ms, tz_offset_ms) {
                        parsed.since_ms = Some(s);
                        parsed.until_ms = Some(e);
                        parsed.time_label = Some(lbl.into());
                        rest = &rest[p.len()..];
                        matched_any = true;
                        continue;
                    }
                }
            }
            if parsed.device.is_none() {
                if let Some((dev, lbl)) = parse_device_token(rest) {
                    parsed.device = Some(dev.into());
                    parsed.device_label = Some(lbl.into());
                    rest = "";
                    matched_any = true;
                    break;
                }
                if let Some(p) = DEVICE_PREFIXES.iter().find(|p| rest.starts_with(*p)) {
                    if let Some((dev, lbl)) = parse_device_token(p) {
                        parsed.device = Some(dev.into());
                        parsed.device_label = Some(lbl.into());
                        rest = &rest[p.len()..];
                        matched_any = true;
                        continue;
                    }
                }
            }
            if !parsed.has_image && matches!(rest, "有图" | "图片") {
                parsed.has_image = true;
                rest = "";
                matched_any = true;
                break;
            }
            break;
        }
        if !rest.is_empty() {
            parsed.keywords.push(rest.to_owned());
        } else if !matched_any {
            parsed.keywords.push(orig.to_owned());
        }
    }
    parsed
}

fn match_reason(n: &Note, keywords: &[String]) -> String {
    if keywords.is_empty() {
        return "按筛选条件".into();
    }
    let content = n.content.to_lowercase();
    let reflection = n.reflection.to_lowercase();
    let tags = n.tags.iter().map(|t| t.to_lowercase()).collect::<Vec<_>>();
    let source = format!("{} {}", n.source_app, n.source_title).to_lowercase();
    let ocr = n.ocr_text.to_lowercase();

    let mut reasons = Vec::new();
    for kw in keywords {
        let k = kw.to_lowercase();
        if content.contains(&k) && !reasons.contains(&"命中正文") {
            reasons.push("命中正文");
        } else if reflection.contains(&k) && !reasons.contains(&"命中批注") {
            reasons.push("命中批注");
        } else if tags.iter().any(|t| t.contains(&k)) && !reasons.contains(&"命中标签") {
            reasons.push("命中标签");
        } else if source.contains(&k) && !reasons.contains(&"命中来源") {
            reasons.push("命中来源");
        } else if !ocr.is_empty() && ocr.contains(&k) && !reasons.contains(&"命中OCR") {
            reasons.push("命中OCR");
        }
    }
    if reasons.is_empty() {
        "按筛选条件".into()
    } else {
        reasons.join(" · ")
    }
}

/// 格式化相对时间差（用于「看看当时」卡片）。
pub fn format_delta(delta_ms: i64) -> String {
    let abs_sec = delta_ms.abs() / 1000;
    let sign = if delta_ms < 0 { "早 " } else { "晚 " };
    if abs_sec < 60 {
        if abs_sec == 0 {
            "同一时刻".into()
        } else {
            format!("{sign}{abs_sec} 秒")
        }
    } else {
        let min = (abs_sec + 30) / 60;
        format!("{sign}{min} 分钟")
    }
}

impl Db {
    /// 统一数据库检索入口；若指定 scope_id，则在计数、排序和取回之前于 SQL 内隔离。
    pub fn search(&self, p: &SearchParams) -> Result<(Vec<SearchHit>, bool)> {
        let mut where_clauses = vec!["json_extract(n.j,'$.deleted_at') IS NULL".to_owned()];
        let mut args: Vec<SqlValue> = Vec::new();

        if let Some(ref sid) = p.scope_id {
            where_clauses.push(
                "EXISTS(SELECT 1 FROM mcp_scope_notes s WHERE s.scope_id=? AND s.note_id=n.id)"
                    .into(),
            );
            args.push(SqlValue::Text(sid.clone()));
            where_clauses.push("IFNULL(json_extract(n.j,'$.local_only'),0)=0".into());
        }
        if !p.status.is_empty() {
            where_clauses.push("json_extract(n.j,'$.status')=?".into());
            args.push(SqlValue::Text(p.status.clone()));
        }
        if p.device == "mobile_all" {
            where_clauses.push("json_extract(n.j,'$.source_device') LIKE 'mobile_%'".into());
        } else if !p.device.is_empty() {
            where_clauses.push("json_extract(n.j,'$.source_device')=?".into());
            args.push(SqlValue::Text(p.device.clone()));
        }
        if !p.tag.is_empty() {
            where_clauses
                .push("EXISTS(SELECT 1 FROM json_each(n.j,'$.tags') WHERE value=?)".into());
            args.push(SqlValue::Text(p.tag.clone()));
        }
        if let Some(s) = p.since_ms {
            where_clauses.push("n.created_at>=?".into());
            args.push(SqlValue::Integer(s));
        }
        if let Some(u) = p.until_ms {
            where_clauses.push("n.created_at<=?".into());
            args.push(SqlValue::Integer(u));
        }
        if p.has_image {
            where_clauses.push("json_extract(n.j,'$.image_path') IS NOT NULL".into());
        }
        for kw in &p.keywords {
            if kw.trim().is_empty() {
                continue;
            }
            let fts_query = format!("\"{}\"", kw.replace('"', "\"\""));
            where_clauses.push(
                "n.id IN (SELECT id FROM search WHERE search MATCH ? UNION SELECT id FROM search WHERE instr(lower(body),lower(?))>0)".into(),
            );
            args.push(SqlValue::Text(fts_query));
            args.push(SqlValue::Text(kw.clone()));
        }

        let fetch_limit = if p.limit >= 0 { p.limit + 1 } else { -1 };
        let sql = format!(
            "SELECT n.j FROM notes n WHERE {} ORDER BY n.created_at DESC, n.id DESC LIMIT ? OFFSET ?",
            where_clauses.join(" AND ")
        );
        args.push(SqlValue::Integer(fetch_limit));
        args.push(SqlValue::Integer(p.offset.max(0)));

        let mut st = self.0.prepare(&sql)?;
        let rows = st.query_map(params_from_iter(args.iter()), |r| r.get::<_, String>(0))?;
        let mut notes = Vec::new();
        for row in rows {
            notes.push(serde_json::from_str::<Note>(&row?)?);
        }
        let more = p.limit >= 0 && notes.len() > p.limit as usize;
        if more {
            notes.truncate(p.limit as usize);
        }
        let hits = notes
            .into_iter()
            .map(|note| {
                let reason = match_reason(&note, &p.keywords);
                SearchHit {
                    note,
                    match_reason: reason,
                }
            })
            .collect();
        Ok((hits, more))
    }

    /// 「看看当时」：查询同一设备、指定时间半径内前后各最多 limit_each 条主动收录。
    /// 若传入 scope_id，严格排除范围外及仅本机记录，不泄露邻项存在与总数。
    pub fn nearby(
        &self,
        anchor_id: &str,
        radius_ms: i64,
        limit_each: usize,
        scope_id: Option<&str>,
    ) -> Result<Vec<NearbyHit>> {
        let anchor: Note = match scope_id {
            Some(sid) => {
                let row: Option<String> = self
                    .0
                    .query_row(
                        "SELECT n.j FROM notes n WHERE n.id=? AND json_extract(n.j,'$.deleted_at') IS NULL
                         AND IFNULL(json_extract(n.j,'$.local_only'),0)=0
                         AND EXISTS(SELECT 1 FROM mcp_scope_notes s WHERE s.scope_id=? AND s.note_id=n.id)",
                        params![anchor_id, sid],
                        |r| r.get(0),
                    )
                    .ok();
                match row {
                    Some(j) => serde_json::from_str(&j)?,
                    None => return Ok(vec![]),
                }
            }
            None => match self.get(anchor_id) {
                Ok(n) if n.deleted_at.is_none() => n,
                _ => return Ok(vec![]),
            },
        };
        if anchor.source_device.is_empty() {
            return Ok(vec![]);
        }
        let min_t = anchor.created_at.saturating_sub(radius_ms.max(0));
        let max_t = anchor.created_at.saturating_add(radius_ms.max(0));
        let scope_sql = if scope_id.is_some() {
            " AND IFNULL(json_extract(n.j,'$.local_only'),0)=0 AND EXISTS(SELECT 1 FROM mcp_scope_notes s WHERE s.scope_id=? AND s.note_id=n.id)"
        } else {
            ""
        };

        let fetch_side = |before: bool| -> Result<Vec<Note>> {
            let (cmp_sql, order_sql, bound) = if before {
                (
                    "(n.created_at < ?1 OR (n.created_at = ?1 AND n.id < ?2)) AND n.created_at >= ?3",
                    "DESC",
                    min_t,
                )
            } else {
                (
                    "(n.created_at > ?1 OR (n.created_at = ?1 AND n.id > ?2)) AND n.created_at <= ?3",
                    "ASC",
                    max_t,
                )
            };
            let sql = format!(
                "SELECT n.j FROM notes n WHERE json_extract(n.j,'$.deleted_at') IS NULL
                 AND json_extract(n.j,'$.source_device')=?4 AND {cmp_sql}{scope_sql}
                 ORDER BY n.created_at {order_sql}, n.id {order_sql} LIMIT ?{}",
                if scope_id.is_some() { 6 } else { 5 }
            );
            let mut st = self.0.prepare(&sql)?;
            let mut values = vec![
                SqlValue::Integer(anchor.created_at),
                SqlValue::Text(anchor.id.clone()),
                SqlValue::Integer(bound),
                SqlValue::Text(anchor.source_device.clone()),
            ];
            if let Some(sid) = scope_id {
                values.push(SqlValue::Text(sid.to_owned()));
            }
            values.push(SqlValue::Integer(limit_each as i64));
            let rows = st.query_map(params_from_iter(values.iter()), |r| r.get::<_, String>(0))?;
            let out: SqlResult<Vec<String>> = rows.collect();
            let mut notes = Vec::new();
            for j in out? {
                notes.push(serde_json::from_str::<Note>(&j)?);
            }
            if before {
                notes.reverse();
            }
            Ok(notes)
        };

        let mut all = fetch_side(true)?;
        all.extend(fetch_side(false)?);
        Ok(all
            .into_iter()
            .map(|note| {
                let delta_ms = note.created_at - anchor.created_at;
                NearbyHit { note, delta_ms }
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_query_extracts_chips_and_keeps_keywords() {
        // 2026-12-31 10:00 +08:00 (周四)
        let tz = 8 * 3600 * 1000;
        let now_ms = days_from_civil(2026, 12, 31) * DAY_MS + 10 * 3600 * 1000 - tz;
        let p = parse_query("上周 手机拍的 电源板", now_ms, tz);
        assert_eq!(p.time_label.as_deref(), Some("上周"));
        assert_eq!(p.device.as_deref(), Some("mobile_camera"));
        assert_eq!(p.keywords, vec!["电源板"]);
        assert!(p.since_ms.unwrap() < p.until_ms.unwrap());

        let compact = parse_query("上周手机拍的电源板", now_ms, tz);
        assert_eq!(compact.time_label.as_deref(), Some("上周"));
        assert_eq!(compact.device.as_deref(), Some("mobile_camera"));
        assert_eq!(compact.keywords, vec!["电源板"]);

        let err = parse_query("今天 有图 Error 0x80070005", now_ms, tz);
        assert_eq!(err.time_label.as_deref(), Some("今天"));
        assert!(err.has_image);
        assert_eq!(err.keywords, vec!["Error", "0x80070005"]);
    }

    #[test]
    fn search_and_nearby_respect_device_window_and_ties() -> Result<()> {
        let db = Db::open(":memory:")?;
        let base_t = 1_700_000_000_000i64;
        let save = |content: &str, device: &str, created_at: i64| -> Result<Note> {
            db.save(
                Note {
                    content: content.into(),
                    source_device: device.into(),
                    created_at,
                    ..Default::default()
                },
                true,
                false,
            )
        };
        let a = save("错误码 0x80070005 启动失败", "desktop", base_t)?;
        let b = save("排查记录 B", "desktop", base_t + 60_000)?;
        let _c = save("手机无关记录", "mobile_camera", base_t + 30_000)?;
        let _far = save("三小时后", "desktop", base_t + 3 * 3600_000)?;
        let mut del = save("已删邻项", "desktop", base_t + 10_000)?;
        del.deleted_at = Some(base_t + 20_000);
        db.save(del, false, true)?;

        let (hits, more) = db.search(&SearchParams {
            keywords: vec!["0x80070005".into(), "启动失败".into()],
            limit: 12,
            ..Default::default()
        })?;
        assert!(!more);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].note.id, a.id);
        assert!(hits[0].match_reason.contains("命中正文"));

        let near = db.nearby(&a.id, 20 * 60_000, 2, None)?;
        assert_eq!(near.len(), 1);
        assert_eq!(near[0].note.id, b.id);
        assert_eq!(near[0].delta_ms, 60_000);

        // 验证排序利用了 notes_created 索引。
        let plan: String = db.0.query_row(
            "EXPLAIN QUERY PLAN SELECT n.j FROM notes n WHERE json_extract(n.j,'$.deleted_at') IS NULL ORDER BY n.created_at DESC, n.id DESC LIMIT 12 OFFSET 0",
            [],
            |r| r.get(3),
        )?;
        assert!(plan.contains("notes_created"), "unexpected plan: {plan}");
        Ok(())
    }
}
