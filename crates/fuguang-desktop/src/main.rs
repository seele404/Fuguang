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
    Save(Note),
    Discard(Note),
    Settings(sync::Config, String),
    Capture(bool, usize, String, String),
}
fn notify(s: &str) {
    let t = s.to_owned();
    let _ = slint::invoke_from_event_loop(move || native::toast(&t));
}
fn store(db: &Db, mut n: Note) -> Result<()> {
    let _guard = WRITE.lock().unwrap();
    // 命中隐私规则时在落盘前清除来源标题，避免敏感标题进入索引、导出与同步。
    if db.is_title_hidden(&n.source_app).unwrap_or(false) {
        n.source_title.clear();
    }
    db.save(n, true, false)?;
    Ok(())
}

fn quick(n: Note, p: Option<Pixels>, s: Sender) -> Result<()> {
    let u = Quick::new()?;
    CONFIG.with(|cfg| u.global::<Ink>().set_light(cfg.borrow().light));
    u.set_body(n.content.clone().into());
    u.set_source(format!("{}    {}", n.source_app, n.source_title).into());
    u.set_pic(picture(p));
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
            u.invoke_ready()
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
    let _ = wake.try_send(());
    for job in rx {
        let is_edit = matches!(job, Job::Capture(false, ..));
        let result = (|| -> Result<()> {
            match job {
                Job::Settings(c, hidden_apps) => {
                    let tmp = root.join("settings.tmp");
                    fs::write(&tmp, serde_json::to_vec(&c)?)?;
                    fs::rename(tmp, root.join("settings.json"))?;
                    let apps: Vec<String> = hidden_apps
                        .split_whitespace()
                        .map(str::to_owned)
                        .collect();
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
                    if a == "复制" {
                        native::copy(&db.get(&k)?, &dir)?;
                        notify("已复制");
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
                        match a.as_str() {
                            "d" | "删除" => n.deleted_at = Some(now()),
                            "save" => {
                                n.reflection = c;
                                n.tags = t
                                    .split_whitespace()
                                    .map(|x| x.trim_start_matches('#').to_owned())
                                    .collect()
                            }
                            "恢复" => n.status = "inbox".into(),
                            "归档" | "e" => n.status = "archived".into(),
                            _ => return Ok(()),
                        }
                        db.save(n, true, false)?;
                    }
                }
            }
            let _ = wake.try_send(());
            on_main(|u| u.invoke_refresh());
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
        main.set_light(c.light);
        main.set_url(c.url.as_str().into());
        main.set_token(c.token.as_str().into());
        main.set_folder(c.path.as_str().into());
    });
    STATUS.with(|s| main.set_state(s.borrow().as_str().into()));
    let w = main.as_weak();
    let r = reads.clone();
    main.on_refresh(move || {
        if let Some(u) = w.upgrade() {
            if u.window().is_visible() {
                let _ = r.send(Read::List(Query::from(&u)));
            }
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
    let r = reads.clone();
    main.on_action(move |a, k, c, t| {
        if a == "image" {
            let _ = r.send(Read::Full(k.into()));
        } else if a == "nearby" {
            let _ = r.send(Read::Nearby(k.into()));
        } else {
            let _ = s.send(Job::Action(a.into(), k.into(), c.into(), t.into()));
        }
    });
    let w = main.as_weak();
    main.on_persist(move || {
        if let Some(u) = w.upgrade() {
            let cfg = sync::Config {
                url: u.get_url().trim().into(),
                token: u.get_token().trim().into(),
                path: u.get_folder().trim().into(),
                light: u.get_light(),
            };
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
                "max" => win.set_maximized(!win.is_maximized()),
                _ => {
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
    let _ = reads.send(Read::PrivacyRules);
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
    std::env::set_var("SLINT_DESTROY_WINDOW_ON_HIDE", "1");
    slint::BackendSelector::new()
        .backend_name("winit".into())
        .renderer_name("femtovg".into())
        .select()?;
    let root = PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap_or_else(|| ".".into()))
        .join("Fuguang");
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
