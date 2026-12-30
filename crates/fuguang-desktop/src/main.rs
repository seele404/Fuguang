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
mod native;
mod sync;
static WRITE: Mutex<()> = Mutex::new(());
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
enum Job {
    Refresh(String, String),
    Action(String, String, String, String),
    Save(Note),
    Settings(sync::Config),
    Capture(bool, usize, String, String),
}
fn notify(s: &str) {
    let t = s.to_owned();
    let _ = slint::invoke_from_event_loop(move || native::toast(&t));
}
fn store(db: &Db, n: Note) -> Result<()> {
    let _guard = WRITE.lock().unwrap();
    db.save(n, true, false)?;
    Ok(())
}
fn worker(
    root: PathBuf,
    rx: mpsc::Receiver<Job>,
    w: slint::Weak<Main>,
    quick: slint::Weak<Quick>,
    pending: std::sync::Arc<Mutex<Note>>,
    wake: mpsc::SyncSender<()>,
) -> Result<()> {
    let dir = root.join("assets");
    fs::create_dir_all(&dir)?;
    let db = Db::open(root.join("notes.sqlite"))?;
    let cfg = sync::config(&root);
    w.upgrade_in_event_loop(move |u| {
        u.set_url(cfg.url.into());
        u.set_token(cfg.token.into());
        u.set_folder(cfg.path.into());
        u.set_light(cfg.light);
        u.invoke_refresh()
    })?;
    let _ = wake.try_send(());
    for job in rx {
        let result = (|| -> Result<()> {
            match job {
                Job::Settings(c) => {
                    fs::write(root.join("settings.json"), serde_json::to_vec(&c)?)?;
                }
                Job::Refresh(q, f) => {
                    let mut labels = std::collections::BTreeSet::new();
                    for n in db.list(None, "", "", false)? {
                        labels.extend(n.tags)
                    }
                    let mut rows = vec![];
                    for n in db.list(None, &q, f.strip_prefix('#').unwrap_or(""), false)? {
                        if !match f.as_str() {
                            "待复盘" => n.status == "inbox",
                            "已归档" => n.status == "archived",
                            "桌面软件" => n.source_device == "desktop",
                            "手机拍照" => n.source_device == "mobile_camera",
                            "手机截屏" => n.source_device == "mobile_screenshot",
                            _ => true,
                        } {
                            continue;
                        }
                        let pic = pixels(&dir, n.thumb_path.as_ref());
                        rows.push((n, pic))
                    }
                    w.upgrade_in_event_loop(move |u| {
                        if u.get_query() != q.as_str() || u.get_filter() != f.as_str() {
                            return;
                        }
                        let rows = rows
                            .into_iter()
                            .map(|(n, p)| Row {
                                key: n.id.into(),
                                body: n.content.into(),
                                meta: format!(
                                    "{}   ·   {}",
                                    if n.source_app.is_empty() {
                                        &n.source_device
                                    } else {
                                        &n.source_app
                                    },
                                    n.source_title
                                )
                                .into(),
                                tags: n
                                    .tags
                                    .iter()
                                    .map(|t| format!("#{t}"))
                                    .collect::<Vec<_>>()
                                    .join(" ")
                                    .into(),
                                comment: n.reflection.into(),
                                has: p.is_some(),
                                pic: picture(p),
                                archived: n.status == "archived",
                            })
                            .collect::<Vec<_>>();
                        u.set_rows(ModelRc::new(VecModel::from(rows)));
                        u.set_labels(ModelRc::new(VecModel::from(
                            labels.into_iter().map(Into::into).collect::<Vec<_>>(),
                        )));
                        u.invoke_clamp_pos();
                    })?;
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
                    )?;
                    if !fast {
                        let p = pixels(&dir, n.thumb_path.as_ref());
                        *pending.lock().unwrap() = n.clone();
                        quick.upgrade_in_event_loop(move |u| {
                            u.set_body(n.content.into());
                            u.set_source(format!("{}    {}", n.source_app, n.source_title).into());
                            u.set_pic(picture(p));
                            u.set_comment("".into());
                            let _ = u.show();
                            native::show(u.window(), true);
                            u.invoke_ready()
                        })?;
                        return Ok(());
                    }
                    n.hashtags();
                    store(&db, n)?;
                    notify("已拾入浮光")
                }
                Job::Save(mut n) => {
                    n.hashtags();
                    store(&db, n)?;
                    notify("已拾入浮光")
                }
                Job::Action(a, k, c, t) => {
                    let mut n = db.get(&k)?;
                    match a.as_str() {
                        "复制" => {
                            native::copy(&n, &dir)?;
                            notify("已复制");
                            return Ok(());
                        }
                        "image" => {
                            let p = pixels(&dir, n.image_path.as_ref());
                            w.upgrade_in_event_loop(move |u| {
                                u.set_large(picture(p));
                                u.set_zoom(true)
                            })?;
                            return Ok(());
                        }
                        "d" | "删除" => n.deleted_at = Some(now()),
                        "save" => {
                            n.reflection = c;
                            n.tags = t
                                .split_whitespace()
                                .map(|x| x.trim_start_matches('#').to_owned())
                                .collect()
                        }
                        "恢复" => n.status = "inbox".into(),
                        _ => n.status = "archived".into(),
                    }
                    store(&db, n)?;
                }
            }
            let _ = wake.try_send(());
            w.upgrade_in_event_loop(|u| u.invoke_refresh())?;
            Ok(())
        })();
        if let Err(e) = result {
            notify(&e.to_string())
        }
    }
    Ok(())
}
fn main() -> Result<()> {
    let main = Main::new()?;
    let quick = Quick::new()?;
    let root = PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap_or_else(|| ".".into()))
        .join("Fuguang");
    let (tx, rx) = mpsc::channel();
    let (wake, pulse) = mpsc::sync_channel(1);
    let w = main.as_weak();
    let base = root.clone();
    thread::spawn(move || loop {
        if let Err(mpsc::RecvTimeoutError::Disconnected) =
            pulse.recv_timeout(Duration::from_secs(45))
        {
            break;
        }
        let state = sync::sync(&base, &w).unwrap_or_else(|e| format!("同步或备份失败 {e}"));
        let _ = w.upgrade_in_event_loop(move |u| u.set_state(state.into()));
    });
    let pending = std::sync::Arc::new(Mutex::new(Note::default()));
    let (w, q, d) = (main.as_weak(), quick.as_weak(), pending.clone());
    thread::spawn(move || {
        if let Err(e) = worker(root, rx, w, q, d, wake) {
            notify(&e.to_string())
        }
    });
    let s = tx.clone();
    let w = main.as_weak();
    main.on_refresh(move || {
        if let Some(u) = w.upgrade() {
            let _ = s.send(Job::Refresh(u.get_query().into(), u.get_filter().into()));
        }
    });
    let s = tx.clone();
    main.on_action(move |a, k, c, t| {
        let _ = s.send(Job::Action(a.into(), k.into(), c.into(), t.into()));
    });
    let s = tx.clone();
    let w = main.as_weak();
    main.on_persist(move || {
        if let Some(u) = w.upgrade() {
            let _ = s.send(Job::Settings(sync::Config {
                url: u.get_url().trim().into(),
                token: u.get_token().trim().into(),
                path: u.get_folder().into(),
                light: u.get_light(),
            }));
        }
    });
    let w = main.as_weak();
    main.on_system(move |a| {
        if let Some(u) = w.upgrade() {
            let win = u.window();
            match a.as_str() {
                "drag" => native::drag(win),
                "min" => win.set_minimized(true),
                "max" => win.set_maximized(!win.is_maximized()),
                _ => {
                    let _ = u.hide();
                }
            }
        }
    });
    let q = quick.as_weak();
    let s = tx.clone();
    quick.on_finish(move |save| {
        if let Some(u) = q.upgrade() {
            if save {
                let mut n = pending.lock().unwrap().clone();
                n.content = u.get_body().into();
                n.reflection = u.get_comment().into();
                if n.content.trim().is_empty() && n.image_path.is_none() {
                    n.content = std::mem::take(&mut n.reflection)
                }
                let _ = s.send(Job::Save(n));
            }
            let _ = u.hide();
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
    let w = main.as_weak();
    let quit = exit.id().clone();
    let show = open.id().clone();
    thread::spawn(move || loop {
        if let Ok(e) = GlobalHotKeyEvent::receiver().recv_timeout(Duration::from_millis(60)) {
            if e.state == HotKeyState::Pressed {
                let (h, a, t) = native::source();
                let _ = tx.send(Job::Capture(e.id == fast.id(), h, a, t));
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
            let _ = w.upgrade_in_event_loop(|u| {
                let _ = u.show();
                native::show(u.window(), false);
            });
        }
    });
    main.show()?;
    slint::run_event_loop_until_quit()?;
    Ok(())
}
