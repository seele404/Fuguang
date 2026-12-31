#![windows_subsystem = "windows"]
use anyhow::Result;
use fuguang_core::*;
use global_hotkey::{
    hotkey::{Code, HotKey, Modifiers},
    GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState,
};
use slint::{ComponentHandle, ModelRc, Rgba8Pixel, SharedPixelBuffer, VecModel};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{mpsc, Mutex},
    thread,
    time::Duration,
};
use tray_icon::{
    menu::{Menu, MenuEvent, MenuItem},
    TrayIconBuilder, TrayIconEvent,
};
slint::include_modules!();
mod mcp;
mod native;
mod ocr;
mod sync;
mod theme;
static WRITE: Mutex<()> = Mutex::new(());
// 后台离线 OCR 通道，开关关闭时不拉起外部进程。
static OCR_TX: Mutex<Option<mpsc::Sender<ocr::OcrMsg>>> = Mutex::new(None);
// 保存当前复盘快照中每条记录的 updated_at，用于并发修改保护。
static REVIEW_VERSIONS: std::sync::LazyLock<Mutex<std::collections::HashMap<String, i64>>> =
    std::sync::LazyLock::new(|| Mutex::new(std::collections::HashMap::new()));
// 保存用户明确多选的条目 ID，用于生成静态资料包或 MCP 授权范围。
static SELECTED_IDS: std::sync::LazyLock<Mutex<Vec<String>>> =
    std::sync::LazyLock::new(|| Mutex::new(Vec::new()));
type Pixels = SharedPixelBuffer<Rgba8Pixel>;
fn pixels(dir: &Path, p: Option<&String>) -> Option<Pixels> {
    let img = image::open(dir.join(p?)).ok()?.to_rgba8();
    Some(Pixels::clone_from_slice(
        img.as_raw(),
        img.width(),
        img.height(),
    ))
}
fn picture(p: Option<Pixels>) -> slint::Image {
    p.map(slint::Image::from_rgba8).unwrap_or_default()
}
mod library;
use library::{Query, Read};
use slint::Model;
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
type Sender = mpsc::Sender<Job>;
static EDITING: AtomicBool = AtomicBool::new(false);
thread_local! {
 // 仅从 Slint 事件循环访问。托盘启动无需创建窗口或 GPU 上下文。
 static WINDOW:RefCell<Option<Main>>=const{RefCell::new(None)};
 static DRAFT:RefCell<Option<Quick>>=const{RefCell::new(None)};
 static CONFIG:RefCell<sync::Config>=RefCell::new(sync::Config::default());
 static STATUS:RefCell<String>=const{RefCell::new(String::new())};
}
fn on_main(f: impl FnOnce(&Main) + Send + 'static) {
    let _ = slint::invoke_from_event_loop(move || {
        WINDOW.with(|w| {
            let ui = w.borrow().as_ref().map(ComponentHandle::clone_strong);
            if let Some(u) = ui {
                f(&u)
            }
        })
    });
}
enum Job {
    Action(String, String, String, String),
    SaveDetail {
        key: String,
        body: String,
        comment: String,
    },
    ListUndo,
    Save(Note),
    QuickPaste,
    Discard(Note),
    Appearance(sync::Config),
    Settings(sync::Config, String),
    Capture(bool, usize, String, String),
    ReviewShown(String),
    ReviewReset,
    ReviewAction {
        kind: String,
        note_id: String,
        pos: i32,
    },
    ReviewUndo,
    PackPreview(fuguang_core::pack::PackOptions),
    PackCopy,
    PackExport,
    McpCreate {
        allow_reflection: bool,
        allow_source: bool,
    },
    McpRevoke(String),
}
fn notify(s: &str) {
    let t = s.to_owned();
    let _ = slint::invoke_from_event_loop(move || native::toast(&t));
}
fn store(db: &Db, mut n: Note) -> Result<Note> {
    let _guard = WRITE.lock().unwrap();
    // 命中隐私规则时在落盘前清除来源标题，避免敏感标题进入索引、导出与同步。
    if db.is_title_hidden(&n.source_app).unwrap_or(false) {
        n.source_title.clear();
    }
    db.save(n, true, false)
}

fn enqueue_ocr(note: &Note) {
    if note.image_path.is_some() {
        if let Some(tx) = OCR_TX.lock().unwrap().as_ref() {
            let _ = tx.send(ocr::OcrMsg::Note(note.id.clone()));
        }
    }
}

fn quick(n: Note, p: Option<Pixels>, s: Sender) -> Result<()> {
    let u = Quick::new()?;
    CONFIG.with(|cfg| {
        u.global::<Ink>()
            .set_theme(theme::name(&cfg.borrow()).into())
    });
    u.set_body(n.content.clone().into());
    let header_detail = if !n.source_title.is_empty() {
        n.source_title.clone()
    } else {
        n.safe_display_url().unwrap_or_default()
    };
    let header = if header_detail.is_empty() {
        n.source_app.clone()
    } else if n.source_app.is_empty() {
        header_detail
    } else {
        format!("{}    {}", n.source_app, header_detail)
    };
    u.set_source(header.into());
    u.set_pic(picture(p));
    let focus_body = n.content.trim().is_empty() && n.image_path.is_none();
    let weak = u.as_weak();
    u.on_paste_clip(move || {
        if let Some(u) = weak.upgrade() {
            if let Some(text) = native::clipboard_text() {
                u.set_body(text.into());
            }
        }
    });
    let weak = u.as_weak();
    u.on_finish(move |save| {
        if let Some(u) = weak.upgrade() {
            let mut n = n.clone();
            if save {
                n.content = u.get_body().into();
                n.reflection = u.get_comment().into();
                if n.content.trim().is_empty() && n.image_path.is_none() {
                    n.content = std::mem::take(&mut n.reflection);
                    n.capture_method = "quick_input".into();
                } else if n.capture_method.is_empty() {
                    n.capture_method = "quick_input".into();
                }
                if n.content.trim().is_empty() && n.image_path.is_none() {
                    return;
                }
                let _ = s.send(Job::Save(n));
            } else {
                let _ = s.send(Job::Discard(n));
            }
            let _ = u.hide();
            DRAFT.with(|cell| cell.replace(None));
            EDITING.store(false, Ordering::Release);
        }
    });
    let weak = u.as_weak();
    u.window().on_close_requested(move || {
        if let Some(u) = weak.upgrade() {
            u.invoke_finish(false)
        }
        slint::CloseRequestResponse::HideWindow
    });
    u.show()?;
    let weak = u.as_weak();
    DRAFT.with(|cell| cell.replace(Some(u)));
    slint::Timer::single_shot(Duration::ZERO, move || {
        if let Some(u) = weak.upgrade() {
            native::show(u.window(), true);
            u.invoke_ready(focus_body)
        }
    });
    Ok(())
}
fn worker(
    root: PathBuf,
    rx: mpsc::Receiver<Job>,
    tx: Sender,
    wake: mpsc::SyncSender<()>,
) -> Result<()> {
    let dir = root.join("assets");
    fs::create_dir_all(&dir)?;
    let db = Db::open(root.join("notes.sqlite"))?;
    let mut undo_stack: Vec<fuguang_core::review::ReviewUndo> = Vec::new();
    let mut last_list_undo: Option<(String, String, Option<i64>)> = None;
    let mut frozen_pack: Option<(
        fuguang_core::pack::FrozenPack,
        fuguang_core::pack::PackOptions,
    )> = None;
    let _ = wake.try_send(());
    for job in rx {
        let is_edit = matches!(job, Job::Capture(false, ..));
        let result = (|| -> Result<()> {
            match job {
                Job::PackPreview(opts) => {
                    let ids = SELECTED_IDS.lock().unwrap().clone();
                    let pack = db.build_frozen_pack(&ids, &opts)?;
                    let stats = format!(
                        "共 {} 项 · 略去: {}{}{}{}",
                        pack.note_count,
                        if pack.omitted_fields.is_empty() {
                            "无".to_owned()
                        } else {
                            pack.omitted_fields.join("、")
                        },
                        if pack.truncated_count > 0 {
                            format!(" · 截断 {} 处", pack.truncated_count)
                        } else {
                            String::new()
                        },
                        if pack.image_omitted_count > 0 {
                            format!(" · 未附图片 {} 张", pack.image_omitted_count)
                        } else {
                            String::new()
                        },
                        if pack.skipped_local_only > 0 {
                            format!(" · 跳过仅本机 {} 项", pack.skipped_local_only)
                        } else {
                            String::new()
                        }
                    );
                    let preview = pack.markdown.clone();
                    frozen_pack = Some((pack, opts));
                    on_main(move |u| {
                        u.set_pack_stats(stats.into());
                        u.set_pack_preview(preview.into());
                    });
                    return Ok(());
                }
                Job::PackCopy => {
                    let Some((pack, opts)) = frozen_pack.clone() else {
                        notify("请先生成预览");
                        return Ok(());
                    };
                    if !db.verify_frozen_pack(&pack)? {
                        let ids = SELECTED_IDS.lock().unwrap().clone();
                        let refreshed = db.build_frozen_pack(&ids, &opts)?;
                        let preview = refreshed.markdown.clone();
                        frozen_pack = Some((refreshed, opts));
                        on_main(move |u| u.set_pack_preview(preview.into()));
                        notify("原件已变化，请重新核对预览");
                        return Ok(());
                    }
                    arboard::Clipboard::new()?.set_text(&pack.markdown)?;
                    notify(&format!("已复制资料包（{} 项）", pack.note_count));
                    return Ok(());
                }
                Job::PackExport => {
                    let Some((pack, opts)) = frozen_pack.clone() else {
                        notify("请先生成预览");
                        return Ok(());
                    };
                    if !db.verify_frozen_pack(&pack)? {
                        let ids = SELECTED_IDS.lock().unwrap().clone();
                        let refreshed = db.build_frozen_pack(&ids, &opts)?;
                        let preview = refreshed.markdown.clone();
                        frozen_pack = Some((refreshed, opts));
                        on_main(move |u| u.set_pack_preview(preview.into()));
                        notify("原件已变化，请重新核对预览");
                        return Ok(());
                    }
                    let cfg = sync::config(&root);
                    let base = if cfg.path.trim().is_empty() {
                        root.join("packs")
                    } else {
                        PathBuf::from(cfg.path.trim()).join("packs")
                    };
                    let out = fuguang_core::pack::export_frozen_pack(&pack, &base)?;
                    notify(&format!(
                        "已导出 {} 项到 {}",
                        pack.note_count,
                        out.file_name().and_then(|s| s.to_str()).unwrap_or("packs")
                    ));
                    return Ok(());
                }
                Job::McpCreate {
                    allow_reflection,
                    allow_source,
                } => {
                    let ids = SELECTED_IDS.lock().unwrap().clone();
                    let _guard = WRITE.lock().unwrap();
                    // 默认创建 24 小时有效的冻结范围，默认不开放图片/OCR。
                    let scope = db.create_mcp_scope(
                        "",
                        "本地只读客户端",
                        &ids,
                        allow_reflection,
                        allow_source,
                        false,
                        Some(24 * 3600 * 1000),
                    )?;
                    let cmd = format!(
                        "\"{}\" --mcp --scope {}",
                        std::env::current_exe()
                            .map(|p| p.display().to_string())
                            .unwrap_or_else(|_| "fuguang-desktop.exe".into()),
                        scope.scope_id
                    );
                    let _ = arboard::Clipboard::new().and_then(|mut c| c.set_text(cmd));
                    notify(&format!(
                        "已创建 {} 项授权（24h），命令已复制",
                        scope.note_count
                    ));
                    on_main(|u| u.invoke_mcp_action("reload".into(), "".into()));
                    return Ok(());
                }
                Job::McpRevoke(scope_id) => {
                    let _guard = WRITE.lock().unwrap();
                    db.revoke_mcp_scope(&scope_id)?;
                    notify("已撤销该授权范围");
                    on_main(|u| u.invoke_mcp_action("reload".into(), "".into()));
                    return Ok(());
                }
                Job::ReviewReset => {
                    undo_stack.clear();
                    on_main(|u| u.set_can_undo(false));
                    return Ok(());
                }
                Job::ReviewShown(note_id) => {
                    let _guard = WRITE.lock().unwrap();
                    let _ = db.mark_review_shown(&note_id, now());
                    return Ok(());
                }
                Job::ReviewAction { kind, note_id, pos } => {
                    let _guard = WRITE.lock().unwrap();
                    let expected = REVIEW_VERSIONS.lock().unwrap().get(&note_id).copied();
                    let current = db.get(&note_id)?;
                    if let Some(exp) = expected {
                        if current.updated_at != exp {
                            notify("该条已被其他设备更新，已跳过操作");
                            return Ok(());
                        }
                    }
                    let prev_status = current.status.clone();
                    let prev_deleted_at = current.deleted_at;
                    let undo = match kind.as_str() {
                        "snooze" => {
                            let prev_snooze = db
                                .snooze_note(&note_id, now() + fuguang_core::review::COOLDOWN_MS)?;
                            notify("7 天后再见");
                            fuguang_core::review::ReviewUndo {
                                note_id: note_id.clone(),
                                expected_updated_at: current.updated_at,
                                prev_status,
                                prev_deleted_at,
                                prev_snooze_until: prev_snooze,
                                note_changed: false,
                                prev_pos: pos.max(0) as usize,
                            }
                        }
                        "archive" | "e" => {
                            let prev_snooze = db.get_snooze_until(&note_id)?;
                            let mut n = current;
                            n.status = "archived".into();
                            let saved = db.save(n, true, false)?;
                            fuguang_core::review::ReviewUndo {
                                note_id: note_id.clone(),
                                expected_updated_at: saved.updated_at,
                                prev_status,
                                prev_deleted_at,
                                prev_snooze_until: prev_snooze,
                                note_changed: true,
                                prev_pos: pos.max(0) as usize,
                            }
                        }
                        "delete" | "d" => {
                            let prev_snooze = db.get_snooze_until(&note_id)?;
                            let mut n = current;
                            n.deleted_at = Some(now());
                            let saved = db.save(n, true, false)?;
                            fuguang_core::review::ReviewUndo {
                                note_id: note_id.clone(),
                                expected_updated_at: saved.updated_at,
                                prev_status,
                                prev_deleted_at,
                                prev_snooze_until: prev_snooze,
                                note_changed: true,
                                prev_pos: pos.max(0) as usize,
                            }
                        }
                        _ => return Ok(()),
                    };
                    REVIEW_VERSIONS.lock().unwrap().remove(&note_id);
                    undo_stack.push(undo);
                    let can_undo = !undo_stack.is_empty();
                    let _ = wake.try_send(());
                    on_main(move |u| {
                        u.set_can_undo(can_undo);
                        if u.get_mode() != "review" {
                            return;
                        }
                        let model = u.get_rows();
                        let mut kept = Vec::new();
                        for i in 0..model.row_count() {
                            if let Some(r) = model.row_data(i) {
                                if r.key != note_id.as_str() {
                                    kept.push(r);
                                }
                            }
                        }
                        let has_rows = !kept.is_empty();
                        u.set_rows(ModelRc::new(VecModel::from(kept)));
                        u.invoke_clamp_pos();
                        if has_rows {
                            u.invoke_preview(u.get_pos());
                        }
                    });
                    return Ok(());
                }
                Job::ReviewUndo => {
                    let Some(undo) = undo_stack.pop() else {
                        on_main(|u| u.set_can_undo(false));
                        return Ok(());
                    };
                    let can_undo = !undo_stack.is_empty();
                    let _guard = WRITE.lock().unwrap();
                    if db.undo_review_action(&undo)? {
                        let restored = db.get(&undo.note_id)?;
                        REVIEW_VERSIONS
                            .lock()
                            .unwrap()
                            .insert(restored.id.clone(), restored.updated_at);
                        let insert_pos = undo.prev_pos;
                        let _ = wake.try_send(());
                        on_main(move |u| {
                            u.set_can_undo(can_undo);
                            if u.get_mode() != "review" {
                                return;
                            }
                            let row = library::row_from_note(restored, None, String::new(), false);
                            let model = u.get_rows();
                            let mut items = Vec::new();
                            for i in 0..model.row_count() {
                                if let Some(r) = model.row_data(i) {
                                    if r.key != row.key {
                                        items.push(r);
                                    }
                                }
                            }
                            let idx = insert_pos.min(items.len());
                            items.insert(idx, row);
                            u.set_rows(ModelRc::new(VecModel::from(items)));
                            u.set_pos(idx as i32);
                            u.invoke_clamp_pos();
                            u.invoke_preview(idx as i32);
                        });
                    } else {
                        on_main(move |u| u.set_can_undo(can_undo));
                        notify("记录已在其他端更新，无法自动撤销");
                    }
                    return Ok(());
                }
                Job::Appearance(c) => {
                    // 仅写入已确认配置的副本，不触发同步或保存表单草稿。
                    theme::save(&root, &c)?;
                    return Ok(());
                }
                Job::Settings(c, hidden_apps) => {
                    theme::save(&root, &c)?;
                    let apps: Vec<String> =
                        hidden_apps.split_whitespace().map(str::to_owned).collect();
                    let _guard = WRITE.lock().unwrap();
                    db.set_hidden_title_apps(&apps)?;
                }
                Job::Discard(n) => {
                    for p in n.image_path.iter().chain(n.thumb_path.iter()) {
                        if asset(p) {
                            let _ = fs::remove_file(dir.join(p));
                        }
                    }
                    return Ok(());
                }
                Job::Capture(fast, h, app, title) => {
                    let mut n = native::capture(
                        h,
                        Note {
                            source_app: app,
                            source_title: title,
                            ..Default::default()
                        },
                        &dir,
                        fast,
                    )?;
                    if !fast {
                        let p = pixels(&dir, n.thumb_path.as_ref());
                        let s = tx.clone();
                        slint::invoke_from_event_loop(move || {
                            if let Err(e) = quick(n, p, s) {
                                EDITING.store(false, Ordering::Release);
                                notify(&e.to_string())
                            }
                        })?;
                        return Ok(());
                    }
                    let msg = match n.capture_method.as_str() {
                        "selection" => "已收录选区",
                        "selection_image" => "已收录图片",
                        "clipboard_image" => "已收录剪贴板图片",
                        "web_page" => "已收录当前网页",
                        _ => "已拾入浮光",
                    };
                    n.hashtags();
                    let saved = store(&db, n)?;
                    enqueue_ocr(&saved);
                    on_main(|u| {
                        if u.get_mode() == "stage" && u.get_query().is_empty() {
                            u.set_pos(0);
                        }
                    });
                    notify(msg)
                }
                Job::Save(mut n) => {
                    n.hashtags();
                    let saved = store(&db, n)?;
                    enqueue_ocr(&saved);
                    on_main(|u| {
                        if u.get_mode() == "stage" && u.get_query().is_empty() {
                            u.set_pos(0);
                        }
                    });
                    notify("已拾入浮光")
                }
                Job::QuickPaste => {
                    let mut n = native::paste_into_note(&dir)?;
                    let msg = if n.image_path.is_some() {
                        "已贴入图片"
                    } else {
                        "已贴入剪贴板文字"
                    };
                    n.hashtags();
                    let saved = store(&db, n)?;
                    enqueue_ocr(&saved);
                    on_main(|u| {
                        if u.get_mode() == "stage" && u.get_query().is_empty() {
                            u.set_pos(0);
                        }
                    });
                    notify(msg);
                }
                Job::SaveDetail { key, body, comment } => {
                    let _guard = WRITE.lock().unwrap();
                    let mut n = db.get(&key)?;
                    if body.trim().is_empty() && n.image_path.is_none() {
                        on_main(move |u| {
                            u.invoke_saved_draft(key.into(), body.into(), comment.into(), "未保存，正文不能为空".into());
                        });
                        notify("正文不能为空");
                        return Ok(());
                    }
                    n.content = body;
                    n.reflection = comment;
                    // 自动从正文和批注识别 #标签，不再要求独立标签输入框。
                    n.tags.clear();
                    n.hashtags();
                    let updated = db.save(n, true, false)?;
                    REVIEW_VERSIONS
                        .lock()
                        .unwrap()
                        .insert(updated.id.clone(), updated.updated_at);
                    let key_cmp = updated.id.clone();
                    on_main(move |u| {
                        u.invoke_saved_draft(
                            updated.id.as_str().into(),
                            updated.content.as_str().into(),
                            updated.reflection.as_str().into(),
                            "已自动保存".into(),
                        );
                        let row = library::row_from_note(updated, None, String::new(), false);
                        if u.get_detail_open() && u.get_detail_row().key == key_cmp.as_str() {
                            // 自动保存返回时不覆盖输入框文本，避免冲掉保存期间继续输入的内容。
                            u.set_detail_row(row.clone());
                        }
                        let model = u.get_rows();
                        for i in 0..model.row_count() {
                            if let Some(existing) = model.row_data(i) {
                                if existing.key == key_cmp.as_str() {
                                    let mut next = row.clone();
                                    next.pic = existing.pic;
                                    model.set_row_data(i, next);
                                    break;
                                }
                            }
                        }
                    });
                }
                Job::ListUndo => {
                    let Some((id, prev_status, prev_deleted_at)) = last_list_undo.take() else {
                        on_main(|u| u.set_list_undo_msg("".into()));
                        return Ok(());
                    };
                    let _guard = WRITE.lock().unwrap();
                    let mut n = db.get(&id)?;
                    n.status = prev_status;
                    n.deleted_at = prev_deleted_at;
                    db.save_with_options(n, true, false, true)?;
                    on_main(|u| u.set_list_undo_msg("".into()));
                    notify("已撤销");
                }
                Job::Action(a, k, c, t) => {
                    if a == "复制" {
                        native::copy(&db.get(&k)?, &dir)?;
                        notify("已复制");
                        return Ok(());
                    }
                    if a == "open_url" {
                        let n = db.get(&k)?;
                        match n.source_url.as_deref() {
                            Some(url) => native::open_url(url)?,
                            None => notify("该记录没有网页链接"),
                        }
                        return Ok(());
                    }
                    let _guard = WRITE.lock().unwrap();
                    if a == "clear_title" {
                        db.clear_source_title(&k)?;
                        notify("已清除来源标题");
                    } else if a == "local_only" {
                        let mut n = db.get(&k)?;
                        n.local_only = !n.local_only;
                        let dirty = !n.local_only;
                        db.save(n, dirty, false)?;
                    } else {
                        let mut n = db.get(&k)?;
                        let prev_status = n.status.clone();
                        let prev_deleted_at = n.deleted_at;
                        let undo_msg: Option<&str> = match a.as_str() {
                            "d" | "删除" => {
                                n.deleted_at = Some(now());
                                Some("已左滑删除卡片")
                            }
                            "save" => {
                                n.reflection = c;
                                n.tags = t
                                    .split_whitespace()
                                    .map(|x| x.trim_start_matches('#').to_owned())
                                    .collect();
                                None
                            }
                            "恢复" => {
                                n.status = "inbox".into();
                                Some("已恢复到待复盘")
                            }
                            "归档" | "e" => {
                                n.status = "archived".into();
                                Some("已归档卡片")
                            }
                            _ => return Ok(()),
                        };
                        db.save(n, true, false)?;
                        if let Some(msg) = undo_msg {
                            last_list_undo = Some((k.clone(), prev_status, prev_deleted_at));
                            let m = msg.to_owned();
                            on_main(move |u| u.set_list_undo_msg(m.into()));
                        }
                        if a == "save" {
                            notify("已保存");
                        }
                    }
                    if !matches!(a.as_str(), "d" | "删除") {
                        if let Ok(updated) = db.get(&k) {
                            if a == "save" {
                                REVIEW_VERSIONS
                                    .lock()
                                    .unwrap()
                                    .insert(updated.id.clone(), updated.updated_at);
                            }
                            let key_cmp = updated.id.clone();
                            let sync_fields = a == "save";
                            on_main(move |u| {
                                if u.get_detail_open()
                                    && u.get_detail_row().key == key_cmp.as_str()
                                {
                                    let row = library::row_from_note(
                                        updated,
                                        None,
                                        String::new(),
                                        false,
                                    );
                                    if sync_fields {
                                        u.set_detail_comment(row.comment.clone());
                                    }
                                    u.set_detail_row(row);
                                }
                            });
                        }
                    }
                }
            }
            let _ = wake.try_send(());
            on_main(|u| {
                // 旧光模式保持冻结快照；画册与列表均正常刷新。
                if u.get_mode() != "review" || !u.get_query().is_empty() {
                    u.invoke_refresh();
                }
            });
            Ok(())
        })();
        if let Err(e) = result {
            if is_edit {
                EDITING.store(false, Ordering::Release)
            }
            notify(&e.to_string())
        }
    }
    Ok(())
}
fn open_main(tx: Sender, reads: mpsc::Sender<Read>) -> Result<()> {
    let main = Main::new()?;
    CONFIG.with(|cfg| {
        let c = cfg.borrow();
        theme::apply(&main, theme::name(&c));
        main.set_include_old_review(c.include_old_review);
        main.set_local_ocr(c.local_ocr);
        main.set_zone_left_pct(c.zone_left_pct);
        main.set_zone_right_pct(c.zone_right_pct);
        main.set_zone_left_action(c.zone_left_action.as_str().into());
        main.set_zone_mid_action(c.zone_mid_action.as_str().into());
        main.set_zone_right_action(c.zone_right_action.as_str().into());
        main.set_card_base_height(c.card_base_height);
        main.set_url(c.url.as_str().into());
        main.set_token(c.token.as_str().into());
        main.set_folder(c.path.as_str().into());
    });
    STATUS.with(|s| main.set_state(s.borrow().as_str().into()));
    let w = main.as_weak();
    let r = reads.clone();
    main.on_refresh(move || {
        if let Some(u) = w.upgrade() {
            if !u.window().is_visible() {
                return;
            }
            if u.get_mode() == "stage" && u.get_query().is_empty() {
                let _ = r.send(Read::Stage);
            } else if u.get_mode() == "list" || !u.get_query().is_empty() {
                let _ = r.send(Read::List(Query::from(&u)));
            }
        }
    });
    let seen_review: std::rc::Rc<RefCell<Vec<String>>> = std::rc::Rc::new(RefCell::new(Vec::new()));
    let w = main.as_weak();
    let r = reads.clone();
    let s = tx.clone();
    main.on_review_action(move |kind, key| {
        let Some(u) = w.upgrade() else { return };
        match kind.as_str() {
            "open" => {
                seen_review.borrow_mut().clear();
                let _ = s.send(Job::ReviewReset);
                let _ = r.send(Read::ReviewDeck {
                    exclude_ids: vec![],
                    include_old: u.get_include_old_review(),
                });
            }
            "more" => {
                let exclude = seen_review.borrow().clone();
                let _ = r.send(Read::ReviewDeck {
                    exclude_ids: exclude,
                    include_old: u.get_include_old_review(),
                });
            }
            "shown" => {
                let id: String = key.into();
                if !id.is_empty() {
                    let mut seen = seen_review.borrow_mut();
                    if !seen.contains(&id) {
                        seen.push(id.clone());
                        let _ = s.send(Job::ReviewShown(id));
                    }
                }
            }
            "undo" => {
                let _ = s.send(Job::ReviewUndo);
            }
            "snooze" | "archive" | "delete" | "e" | "d" => {
                let id: String = key.into();
                if !id.is_empty() {
                    let _ = s.send(Job::ReviewAction {
                        kind: kind.into(),
                        note_id: id,
                        pos: u.get_pos(),
                    });
                }
            }
            _ => {}
        }
    });
    let w = main.as_weak();
    let r = reads.clone();
    main.on_preview(move |i| {
        if let Some(u) = w.upgrade() {
            u.set_review_pic(slint::Image::default());
            if let Some(row) = u.get_rows().row_data(i as usize).filter(|row| row.has) {
                let _ = r.send(Read::Preview(i, row.key.into()));
            }
        }
    });
    let s = tx.clone();
    main.on_quick_action(move |kind| match kind.as_str() {
        "new" => {
            if EDITING.swap(true, Ordering::AcqRel) {
                DRAFT.with(|c| {
                    if let Some(u) = c.borrow().as_ref() {
                        native::show(u.window(), true)
                    }
                });
                return;
            }
            if let Err(e) = quick(
                Note {
                    capture_method: "quick_input".into(),
                    ..Default::default()
                },
                None,
                s.clone(),
            ) {
                EDITING.store(false, Ordering::Release);
                notify(&e.to_string());
            }
        }
        "paste" => {
            let _ = s.send(Job::QuickPaste);
        }
        _ => {}
    });
    let s = tx.clone();
    main.on_save_detail(move |key, body, comment| {
        let _ = s.send(Job::SaveDetail {
            key: key.into(),
            body: body.into(),
            comment: comment.into(),
        });
    });
    let s = tx.clone();
    main.on_list_undo(move || {
        let _ = s.send(Job::ListUndo);
    });
    let s = tx.clone();
    let r = reads.clone();
    let w = main.as_weak();
    main.on_action(move |a, k, c, t| {
        if a == "image" {
            let _ = r.send(Read::Full(k.into()));
        } else if a == "detail" {
            let _ = r.send(Read::Detail(k.into()));
        } else if a == "nearby" {
            let _ = r.send(Read::Nearby(k.into()));
        } else if a == "select" {
            let id: String = k.into();
            let (count, now_selected) = {
                let mut sel = SELECTED_IDS.lock().unwrap();
                if let Some(pos) = sel.iter().position(|x| x == &id) {
                    sel.remove(pos);
                    (sel.len(), false)
                } else {
                    sel.push(id.clone());
                    (sel.len(), true)
                }
            };
            if let Some(u) = w.upgrade() {
                u.set_selected_count(count as i32);
                if u.get_detail_open() && u.get_detail_row().key == id.as_str() {
                    let mut dr = u.get_detail_row();
                    dr.selected = now_selected;
                    u.set_detail_row(dr);
                }
                let model = u.get_rows();
                for i in 0..model.row_count() {
                    if let Some(mut row) = model.row_data(i) {
                        if row.key == id.as_str() {
                            row.selected = now_selected;
                            model.set_row_data(i, row);
                        }
                    }
                }
            }
        } else {
            let _ = s.send(Job::Action(a.into(), k.into(), c.into(), t.into()));
        }
    });
    let s = tx.clone();
    let w = main.as_weak();
    main.on_pack_action(move |a| {
        let Some(u) = w.upgrade() else { return };
        match a.as_str() {
            "preview" => {
                let mode = match u.get_pack_mode().as_str() {
                    "compare" => fuguang_core::pack::PackMode::Compare,
                    "evidence" => {
                        fuguang_core::pack::PackMode::Evidence(u.get_pack_question().into())
                    }
                    _ => fuguang_core::pack::PackMode::Catalog,
                };
                let opts = fuguang_core::pack::PackOptions {
                    mode,
                    include_reflection: u.get_pack_reflection(),
                    include_source: u.get_pack_source(),
                    include_time: u.get_pack_time(),
                    include_url: u.get_pack_url(),
                    include_images: u.get_pack_images(),
                    max_chars_per_note: 2000,
                };
                let _ = s.send(Job::PackPreview(opts));
            }
            "copy" => {
                let _ = s.send(Job::PackCopy);
            }
            "export" => {
                let _ = s.send(Job::PackExport);
            }
            "create_mcp" => {
                let _ = s.send(Job::McpCreate {
                    allow_reflection: u.get_pack_reflection(),
                    allow_source: u.get_pack_source(),
                });
            }
            "clear" => {
                SELECTED_IDS.lock().unwrap().clear();
                u.set_selected_count(0);
                u.set_pack_open(false);
                let model = u.get_rows();
                for i in 0..model.row_count() {
                    if let Some(mut row) = model.row_data(i) {
                        if row.selected {
                            row.selected = false;
                            model.set_row_data(i, row);
                        }
                    }
                }
            }
            _ => {}
        }
    });
    let s = tx.clone();
    let r = reads.clone();
    main.on_mcp_action(move |kind, id| match kind.as_str() {
        "reload" => {
            let _ = r.send(Read::Scopes);
        }
        "revoke" => {
            let _ = s.send(Job::McpRevoke(id.into()));
        }
        _ => {}
    });
    let w = main.as_weak();
    let theme_window = main.as_weak();
    let theme_tx = tx.clone();
    main.on_choose_theme(move |name| {
        let Some(ui) = theme_window.upgrade() else {
            return;
        };
        if !theme::valid(&name) {
            return;
        }
        theme::apply(&ui, &name);
        DRAFT.with(|d| {
            if let Some(q) = d.borrow().as_ref() {
                q.global::<Ink>().set_theme(name.clone())
            }
        });
        let snapshot = CONFIG.with(|c| {
            let mut cfg = c.borrow_mut();
            cfg.theme = name.into();
            cfg.light = ui.global::<Ink>().get_light();
            cfg.clone()
        });
        let _ = theme_tx.send(Job::Appearance(snapshot));
    });
    let layout_window = main.as_weak();
    let layout_tx = tx.clone();
    main.on_save_layout(move || {
        let Some(ui) = layout_window.upgrade() else {
            return;
        };
        let snapshot = CONFIG.with(|c| {
            let mut cfg = c.borrow_mut();
            cfg.zone_left_pct = ui.get_zone_left_pct();
            cfg.zone_right_pct = ui.get_zone_right_pct();
            cfg.zone_left_action = ui.get_zone_left_action().into();
            cfg.zone_mid_action = ui.get_zone_mid_action().into();
            cfg.zone_right_action = ui.get_zone_right_action().into();
            cfg.card_base_height = ui.get_card_base_height();
            cfg.sanitized_layout();
            cfg.clone()
        });
        let _ = layout_tx.send(Job::Appearance(snapshot));
    });
    let ocr_toggle_tx = tx.clone();
    main.on_toggle_ocr(move |enabled| {
        let snapshot = CONFIG.with(|c| {
            let mut cfg = c.borrow_mut();
            cfg.local_ocr = enabled;
            cfg.clone()
        });
        let _ = ocr_toggle_tx.send(Job::Appearance(snapshot));
        if let Some(otx) = OCR_TX.lock().unwrap().as_ref() {
            let _ = otx.send(ocr::OcrMsg::SetEnabled(enabled));
        }
    });
    main.on_persist(move || {
        if let Some(u) = w.upgrade() {
            let mut cfg = sync::Config {
                url: u.get_url().trim().into(),
                token: u.get_token().trim().into(),
                path: u.get_folder().trim().into(),
                light: u.global::<Ink>().get_light(),
                theme: u.get_theme().into(),
                include_old_review: u.get_include_old_review(),
                zone_left_pct: u.get_zone_left_pct(),
                zone_right_pct: u.get_zone_right_pct(),
                zone_left_action: u.get_zone_left_action().into(),
                zone_mid_action: u.get_zone_mid_action().into(),
                zone_right_action: u.get_zone_right_action().into(),
                card_base_height: u.get_card_base_height(),
                local_ocr: u.get_local_ocr(),
            };
            cfg.sanitized_layout();
            let hidden_apps: String = u.get_hidden_apps().into();
            CONFIG.with(|c| c.replace(cfg.clone()));
            u.set_state("正在保存".into());
            let _ = tx.send(Job::Settings(cfg, hidden_apps));
        }
    });
    let w = main.as_weak();
    main.on_system(move |a| {
        if let Some(u) = w.upgrade() {
            let win = u.window();
            match a.as_str() {
                "drag" => native::drag(win),
                "min" => win.set_minimized(true),
                "max" => {
                    let next = !win.is_maximized();
                    win.set_maximized(next);
                    u.set_maximized(next);
                }
                _ => {
                    u.invoke_flush_editors();
                    let _ = u.hide();
                    WINDOW.with(|cell| cell.replace(None));
                }
            }
        }
    });
    let w = main.as_weak();
    main.window().on_close_requested(move || {
        if let Some(u) = w.upgrade() {
            u.invoke_system("hide".into())
        }
        slint::CloseRequestResponse::HideWindow
    });
    main.show()?;
    main.set_selected_count(SELECTED_IDS.lock().unwrap().len() as i32);
    let _ = reads.send(Read::PrivacyRules);
    let _ = reads.send(Read::Scopes);
    main.invoke_refresh();
    WINDOW.with(|cell| cell.replace(Some(main)));
    Ok(())
}
fn foreground(tx: Sender, r: mpsc::Sender<Read>) {
    if WINDOW.with(|cell| cell.borrow().is_none()) {
        if let Err(e) = open_main(tx, r) {
            notify(&e.to_string());
            return;
        }
    }
    on_main(|u| native::show(u.window(), false))
}

fn main() -> Result<()> {
    // 本地只读 MCP stdio 模式：不创建 GPU 窗口、托盘或全局热键。
    if std::env::args().any(|a| a == "--mcp") {
        return mcp::run();
    }
    std::env::set_var("SLINT_DESTROY_WINDOW_ON_HIDE", "1");
    slint::BackendSelector::new()
        .backend_name("winit".into())
        .renderer_name("femtovg".into())
        .select()?;
    let root = PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap_or_else(|| ".".into()))
        .join("Fuguang");
    // 同一数据目录仅允许一个实例驻留，防止双实例抢占 Alt+Q / Alt+W 热键。
    let Some(_instance_lock) = native::single_instance(&root) else {
        return Ok(());
    };
    let (tx, rx) = mpsc::channel();
    let (reads, requests) = mpsc::channel();
    let (wake, pulse) = mpsc::sync_channel(1);
    let base = root.clone();
    thread::spawn(move || loop {
        if let Err(mpsc::RecvTimeoutError::Disconnected) =
            pulse.recv_timeout(Duration::from_secs(45))
        {
            break;
        }
        let mut changed = false;
        let state =
            sync::sync(&base, &mut changed).unwrap_or_else(|e| format!("同步或备份失败 {e}"));
        if changed {
            if let Some(otx) = OCR_TX.lock().unwrap().as_ref() {
                let _ = otx.send(ocr::OcrMsg::Backfill);
            }
        }
        let _ = slint::invoke_from_event_loop(move || {
            STATUS.with(|s| s.replace(state.clone()));
            WINDOW.with(|cell| {
                if let Some(u) = cell.borrow().as_ref() {
                    u.set_state(state.into());
                    if changed {
                        u.invoke_refresh()
                    }
                }
            })
        });
    });
    let s = tx.clone();
    let r = reads.clone();
    let tray = std::env::args().any(|a| a == "--tray");
    thread::spawn(move || {
        // 完成首次建库及 WAL 初始化后再启动并发读取。
        if let Err(e) = fs::create_dir_all(root.join("assets"))
            .map_err(anyhow::Error::from)
            .and_then(|_| Db::open(root.join("notes.sqlite")))
        {
            notify(&e.to_string());
            return;
        }
        let base = root.clone();
        thread::spawn(move || {
            if let Err(e) = library::worker(base, requests) {
                notify(&e.to_string())
            }
        });
        let config = sync::config(&root);
        let ocr_sender = ocr::spawn_worker(root.clone(), config.local_ocr, wake.clone());
        let _ = ocr_sender.send(ocr::OcrMsg::Backfill);
        *OCR_TX.lock().unwrap() = Some(ocr_sender);
        let t = s.clone();
        let _ = slint::invoke_from_event_loop(move || {
            CONFIG.with(|c| c.replace(config));
            if !tray {
                foreground(t, r)
            }
        });
        if let Err(e) = worker(root, rx, s, wake) {
            notify(&e.to_string())
        }
    });
    let manager = GlobalHotKeyManager::new()?;
    let fast = HotKey::new(Some(Modifiers::ALT), Code::KeyQ);
    let edit = HotKey::new(Some(Modifiers::ALT), Code::KeyW);
    for key in [fast, edit] {
        if manager.register(key).is_err() {
            notify("快捷键被占用")
        }
    }
    let menu = Menu::new();
    let open = MenuItem::new("打开浮光", true, None);
    let exit = MenuItem::new("退出", true, None);
    menu.append_items(&[&open, &exit])?;
    let icon = tray_icon::Icon::from_rgba(
        (0..1024)
            .flat_map(|i| {
                let x = i % 32 - 16;
                let y = i / 32 - 16;
                if (96..156).contains(&(x * x + y * y)) {
                    [198, 227, 186, 255]
                } else {
                    [15, 17, 21, 255]
                }
            })
            .collect(),
        32,
        32,
    )?;
    let _tray = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_tooltip("浮光  Alt+Q / Alt+W")
        .with_icon(icon)
        .build()?;

    let quit = exit.id().clone();
    let show = open.id().clone();
    thread::spawn(move || loop {
        if let Ok(e) = GlobalHotKeyEvent::receiver().recv_timeout(Duration::from_millis(50)) {
            if e.state == HotKeyState::Pressed {
                native::mask_alt_menu();
                let silent = e.id == fast.id();
                if !silent && EDITING.swap(true, Ordering::AcqRel) {
                    let _ = slint::invoke_from_event_loop(|| {
                        DRAFT.with(|c| {
                            if let Some(u) = c.borrow().as_ref() {
                                native::show(u.window(), true)
                            }
                        })
                    });
                    continue;
                }
                let (h, a, t) = native::source();
                let _ = tx.send(Job::Capture(silent, h, a, t));
            }
        }
        let m = MenuEvent::receiver().try_recv().ok().map(|e| e.id);
        if m.as_ref() == Some(&quit) {
            let _ = slint::quit_event_loop();
            break;
        }
        if m.as_ref() == Some(&show)
            || matches!(
                TrayIconEvent::receiver().try_recv(),
                Ok(TrayIconEvent::DoubleClick { .. })
            )
        {
            let s = tx.clone();
            let r = reads.clone();
            let _ = slint::invoke_from_event_loop(move || foreground(s, r));
        }
    });
    slint::run_event_loop_until_quit()?;
    Ok(())
}
