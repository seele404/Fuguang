use super::*;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::ptr::null_mut;
use windows_sys::Win32::{
    Foundation::*,
    System::{DataExchange::*, Memory::*, Threading::*},
    UI::{Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
};

// windows-sys 将 CreateMutexW 挂在 Win32_Security 下；此处直接声明空安全属性调用，避免修改 Cargo.lock。
extern "system" {
    fn CreateMutexW(
        lp_mutex_attributes: *const core::ffi::c_void,
        b_initial_owner: BOOL,
        lp_name: *const u16,
    ) -> HANDLE;
}

#[link(name = "shell32")]
extern "system" {
    fn ShellExecuteW(
        hwnd: HWND,
        lp_operation: *const u16,
        lp_file: *const u16,
        lp_parameters: *const u16,
        lp_directory: *const u16,
        n_show_cmd: i32,
    ) -> isize;
}

/// 严格校验 http/https 后交给系统默认浏览器打开，拒绝控制字符与空白。
pub fn open_url(url: &str) -> Result<()> {
    let trimmed = url.trim();
    anyhow::ensure!(
        (trimmed.starts_with("http://") || trimmed.starts_with("https://"))
            && !trimmed.chars().any(|c| c.is_control() || c.is_whitespace()),
        "无效的网页链接"
    );
    let rc = unsafe {
        ShellExecuteW(
            null_mut(),
            wide("open").as_ptr(),
            wide(trimmed).as_ptr(),
            null_mut(),
            null_mut(),
            SW_SHOWNORMAL,
        )
    };
    anyhow::ensure!(rc > 32, "无法打开默认浏览器");
    Ok(())
}

/// 按数据目录隔离的单实例互斥锁，防止双进程抢占 Alt+Q / Alt+W 全局热键。
pub struct InstanceLock(HANDLE);
impl Drop for InstanceLock {
    fn drop(&mut self) {
        unsafe {
            if !self.0.is_null() {
                CloseHandle(self.0);
            }
        }
    }
}

pub fn single_instance(root: &Path) -> Option<InstanceLock> {
    let hash = fuguang_core::sha256_hex(root.to_string_lossy().to_ascii_lowercase().as_bytes());
    let name = format!("Local\\Fuguang-{}", &hash[..16]);
    unsafe {
        let h = CreateMutexW(null_mut(), 0, wide(&name).as_ptr());
        if h.is_null() {
            return None;
        }
        if GetLastError() == ERROR_ALREADY_EXISTS {
            CloseHandle(h);
            let win = FindWindowW(null_mut(), wide("浮光").as_ptr());
            if !win.is_null() {
                ShowWindow(win, SW_RESTORE);
                SetForegroundWindow(win);
            }
            return None;
        }
        Some(InstanceLock(h))
    }
}

unsafe fn send_key(vk: u16, key_up: bool) {
    let input = INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: MapVirtualKeyW(vk as u32, 0) as u16,
                dwFlags: if key_up { KEYEVENTF_KEYUP } else { 0 },
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    SendInput(1, &input, std::mem::size_of::<INPUT>() as i32);
}

/// 注入未分配的掩码键，取消 Chrome/Edge/Win32 把单独 Alt 抬起识别为激活菜单栏。
pub fn mask_alt_menu() {
    unsafe {
        send_key(0xE8, false);
        send_key(0xE8, true);
    }
}

pub fn clipboard_text() -> Option<String> {
    arboard::Clipboard::new()
        .ok()
        .and_then(|mut c| c.get_text().ok())
        .filter(|s| !s.is_empty())
}
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}
fn hwnd(w: &slint::Window) -> HWND {
    let h = w.window_handle();
    if let Ok(v) = h.window_handle() {
        if let RawWindowHandle::Win32(x) = v.as_raw() {
            return x.hwnd.get() as HWND;
        }
    }
    null_mut()
}
#[derive(Clone, Copy)]
struct DragHook {
    prev: isize,
    pending: bool,
}

thread_local! {
    // 仅在 UI 线程访问，记录已挂载拖拽收尾钩子的窗口及其原窗口过程。
    static DRAG_HOOKS: RefCell<std::collections::HashMap<isize, DragHook>> =
        RefCell::new(std::collections::HashMap::new());
}

fn pack_point(pt: POINT) -> LPARAM {
    // 按有符号 16 位二补码打包，兼容多屏负坐标。
    ((pt.y as i16 as u16 as usize) << 16 | (pt.x as i16 as u16 as usize)) as LPARAM
}

unsafe fn primary_button_down() -> bool {
    let vk = if GetSystemMetrics(SM_SWAPBUTTON) != 0 {
        VK_RBUTTON
    } else {
        VK_LBUTTON
    };
    GetAsyncKeyState(vk as i32) < 0
}

unsafe fn post_left_up(h: HWND) {
    let mut pt = std::mem::zeroed::<POINT>();
    if GetCursorPos(&mut pt) != 0 {
        windows_sys::Win32::Graphics::Gdi::ScreenToClient(h, &mut pt);
    }
    PostMessageW(h, WM_LBUTTONUP, 0, pack_point(pt));
}

unsafe fn call_prev(prev: isize, h: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if prev != 0 {
        let proc: WNDPROC = std::mem::transmute(prev);
        CallWindowProcW(proc, h, msg, w, l)
    } else {
        DefWindowProcW(h, msg, w, l)
    }
}

// 绕过 winit::drag_window 直接投递 WM_NCLBUTTONDOWN 会导致 Windows 吞掉 WM_LBUTTONUP，
// 必须在模态拖动循环返回后补发左键抬起，避免 Slint 的鼠标抓捕永久卡在标题栏。
unsafe extern "system" fn drag_proc(h: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let key = h as isize;
    let (prev, was_pending) = DRAG_HOOKS.with(|hooks| {
        let mut map = hooks.borrow_mut();
        if msg == WM_NCDESTROY {
            let prev = map.remove(&key).map(|e| e.prev).unwrap_or(0);
            return (prev, false);
        }
        if msg == WM_NCLBUTTONDOWN && w == HTCAPTION as WPARAM {
            if let Some(entry) = map.get_mut(&key) {
                let pending = entry.pending;
                entry.pending = false;
                return (entry.prev, pending);
            }
        }
        let prev = map.get(&key).map(|e| e.prev).unwrap_or(0);
        (prev, false)
    });
    // 已释放 DRAG_HOOKS 借用，防止模态移动循环期间重入触发 borrow_mut panic。
    if was_pending {
        let res = if primary_button_down() {
            call_prev(prev, h, msg, w, l)
        } else {
            0
        };
        post_left_up(h);
        return res;
    }
    call_prev(prev, h, msg, w, l)
}

pub fn drag(w: &slint::Window) {
    let h = hwnd(w);
    if h.is_null() {
        return;
    }
    unsafe {
        let key = h as isize;
        let proc_addr = drag_proc as *const () as isize;
        DRAG_HOOKS.with(|hooks| {
            let mut map = hooks.borrow_mut();
            let entry = map.entry(key).or_insert_with(|| {
                let prev = SetWindowLongPtrW(h, GWLP_WNDPROC, proc_addr);
                DragHook {
                    prev: if prev == proc_addr { 0 } else { prev },
                    pending: false,
                }
            });
            entry.pending = true;
        });
        ReleaseCapture();
        if primary_button_down() {
            let mut pt = std::mem::zeroed::<POINT>();
            GetCursorPos(&mut pt);
            PostMessageW(h, WM_NCLBUTTONDOWN, HTCAPTION as WPARAM, pack_point(pt));
        } else {
            // 调用 drag 时左键已松开，直接补发抬起以解除 Slint 鼠标抓捕。
            DRAG_HOOKS.with(|hooks| {
                if let Some(entry) = hooks.borrow_mut().get_mut(&key) {
                    entry.pending = false;
                }
            });
            post_left_up(h);
        }
    }
}
fn area() -> RECT {
    unsafe {
        let mut r = std::mem::zeroed::<RECT>();
        SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut r as *mut _ as _, 0);
        r
    }
}
pub fn show(w: &slint::Window, center: bool) {
    unsafe {
        if center {
            let r = area();
            let s = w.size();
            w.set_position(slint::PhysicalPosition::new(
                (r.left + r.right - s.width as i32) / 2,
                (r.top + r.bottom - s.height as i32) / 2,
            ));
        }
        w.set_minimized(false);
        SetForegroundWindow(hwnd(w));
    }
}
unsafe extern "system" fn paint(h: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if msg == WM_PAINT {
        use windows_sys::Win32::Graphics::Gdi::*;
        let mut ps = std::mem::zeroed::<PAINTSTRUCT>();
        let dc = BeginPaint(h, &mut ps);
        let mut r = std::mem::zeroed::<RECT>();
        GetClientRect(h, &mut r);
        let brush = CreateSolidBrush(0x201916);
        FillRect(dc, &r, brush);
        DeleteObject(brush);
        let font = CreateFontW(
            -16,
            0,
            0,
            0,
            500,
            0,
            0,
            0,
            1,
            0,
            0,
            5,
            0,
            wide("Microsoft YaHei UI").as_ptr(),
        );
        let prev = SelectObject(dc, font);
        SetTextColor(dc, 0xbae3c6);
        SetBkMode(dc, 1);
        let mut buf = [0u16; 256];
        let count = GetWindowTextW(h, buf.as_mut_ptr(), 256);
        DrawTextW(
            dc,
            buf.as_ptr(),
            count,
            &mut r,
            DT_CENTER | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX,
        );
        SelectObject(dc, prev);
        DeleteObject(font);
        EndPaint(h, &ps);
        return 0;
    }
    DefWindowProcW(h, msg, w, l)
}
pub fn toast(msg: &str) {
    unsafe {
        // WS_EX_NOACTIVATE 从创建起即禁止抢焦点。
        let r = area();
        let h = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST,
            wide("STATIC").as_ptr(),
            wide(msg).as_ptr(),
            WS_POPUP | 1 | 0x200,
            r.right - 250,
            r.bottom - 92,
            222,
            52,
            null_mut(),
            null_mut(),
            null_mut(),
            null_mut(),
        );
        if !h.is_null() {
            SetWindowLongPtrW(h, GWLP_WNDPROC, paint as *const () as isize);
            let region =
                windows_sys::Win32::Graphics::Gdi::CreateRoundRectRgn(0, 0, 223, 53, 26, 26);
            if windows_sys::Win32::Graphics::Gdi::SetWindowRgn(h, region, 1) == 0 {
                windows_sys::Win32::Graphics::Gdi::DeleteObject(region);
            }
            SetLayeredWindowAttributes(h, 0, 40, LWA_ALPHA);
            ShowWindow(h, SW_SHOWNOACTIVATE);
            let a = h as usize;
            for step in 1..=8 {
                slint::Timer::single_shot(Duration::from_millis(step * 18), move || {
                    SetLayeredWindowAttributes(a as HWND, 0, 40 + step as u8 * 26, LWA_ALPHA);
                });
            }
            slint::Timer::single_shot(Duration::from_millis(1200), move || {
                DestroyWindow(a as HWND);
            });
        }
    }
}
pub fn source() -> (usize, String, String) {
    unsafe {
        let h = GetForegroundWindow();
        let mut buf = [0u16; 2048];
        let mut pid = 0;
        let n = GetWindowTextW(h, buf.as_mut_ptr(), 2048);
        let title = String::from_utf16_lossy(&buf[..n as usize]);
        GetWindowThreadProcessId(h, &mut pid);
        let p = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        let mut app = String::new();
        if !p.is_null() {
            let mut len = 2048;
            if QueryFullProcessImageNameW(p, 0, buf.as_mut_ptr(), &mut len) != 0 {
                app = String::from_utf16_lossy(&buf[..len as usize])
                    .rsplit('\\')
                    .next()
                    .unwrap_or("")
                    .into()
            }
            CloseHandle(p);
        }
        (h as usize, app, title)
    }
}
fn pause(ms: u64) {
    thread::sleep(Duration::from_millis(ms))
}
unsafe fn open(h: HWND) -> bool {
    for _ in 0..10 {
        if OpenClipboard(h) != 0 {
            return true;
        }
        pause(5)
    }
    false
}
// 终端里没有选区时 Ctrl+C 会中断当前命令。仅取用户已复制的文字或截图。
fn terminal(app: &str, class: &str) -> bool {
    matches!(
        class.to_ascii_lowercase().as_str(),
        "consolewindowclass" | "cascadia_hosting_window_class" | "mintty" | "putty"
    ) || matches!(
        app.to_ascii_lowercase().as_str(),
        "windowsterminal.exe"
            | "windowsterminalpreview.exe"
            | "conhost.exe"
            | "openconsole.exe"
            | "cmd.exe"
            | "powershell.exe"
            | "pwsh.exe"
            | "mintty.exe"
            | "putty.exe"
            | "conemu.exe"
            | "conemu64.exe"
            | "wezterm-gui.exe"
            | "alacritty.exe"
            | "xshell.exe"
            | "mobaxterm.exe"
            | "tabby.exe"
    )
}

fn window_class(target: usize) -> String {
    let mut name = [0u16; 256];
    let len = unsafe { GetClassNameW(target as HWND, name.as_mut_ptr(), name.len() as i32) };
    String::from_utf16_lossy(&name[..len as usize])
}

// 纯 Kernel32 复制标准 HGLOBAL 格式，避免 OleDuplicateData 在未初始化 COM 时失败。
unsafe fn dup_hglobal(src: *mut core::ffi::c_void) -> *mut core::ffi::c_void {
    let size = GlobalSize(src);
    if size == 0 {
        return null_mut();
    }
    let src_ptr = GlobalLock(src);
    if src_ptr.is_null() {
        return null_mut();
    }
    let dst = GlobalAlloc(GMEM_MOVEABLE, size);
    if dst.is_null() {
        GlobalUnlock(src);
        return null_mut();
    }
    let dst_ptr = GlobalLock(dst);
    if dst_ptr.is_null() {
        GlobalFree(dst);
        GlobalUnlock(src);
        return null_mut();
    }
    std::ptr::copy_nonoverlapping(src_ptr as *const u8, dst_ptr as *mut u8, size);
    GlobalUnlock(dst);
    GlobalUnlock(src);
    dst
}

unsafe fn selection(target: usize, clip: &mut arboard::Clipboard) -> Option<String> {
    // 等待热键触发键 Q/W 松开，避免与模拟的 Ctrl+C 冲突。
    for _ in 0..20 {
        if GetAsyncKeyState(VK_Q as i32) >= 0 && GetAsyncKeyState(VK_W as i32) >= 0 {
            break;
        }
        pause(6);
    }
    if GetForegroundWindow() as usize != target {
        return None;
    }
    let owner = CreateWindowExW(
        0,
        wide("STATIC").as_ptr(),
        null_mut(),
        WS_POPUP,
        0,
        0,
        0,
        0,
        null_mut(),
        null_mut(),
        null_mut(),
        null_mut(),
    );
    if owner.is_null() {
        return None;
    }
    if !open(owner) {
        DestroyWindow(owner);
        return None;
    }
    // 仅备份标准 HGLOBAL 格式，跳过应用私有与延迟渲染格式以免阻塞或失败。
    let mut saved = vec![];
    for f in [1u32, 7, 8, 13, 15, 17] {
        if IsClipboardFormatAvailable(f) != 0 {
            let src = GetClipboardData(f);
            if !src.is_null() {
                let ptr = dup_hglobal(src);
                if !ptr.is_null() {
                    saved.push((f, ptr));
                }
            }
        }
    }
    let before = GetClipboardSequenceNumber();
    CloseClipboard();
    let mut text = None;
    // 备份期间如果剪贴板或前台已经变化，就不再发出组合键。
    if GetForegroundWindow() as usize == target && GetClipboardSequenceNumber() == before {
        // 先按下 Ctrl 再抬起残余 Alt 并发送掩码键，防止浏览器把 Alt 识别为打开菜单栏。
        send_key(VK_CONTROL, false);
        if GetAsyncKeyState(VK_LMENU as i32) < 0 {
            send_key(VK_LMENU, true);
        }
        if GetAsyncKeyState(VK_RMENU as i32) < 0 {
            send_key(VK_RMENU, true);
        }
        if GetAsyncKeyState(VK_MENU as i32) < 0 {
            send_key(VK_MENU, true);
        }
        pause(15);
        send_key(VK_C, false);
        pause(15);
        send_key(VK_C, true);
        send_key(VK_CONTROL, true);
        // 放宽等待至 450ms，一旦剪贴板序号变化立即读取并退出。
        for _ in 0..90 {
            pause(5);
            if GetClipboardSequenceNumber() != before {
                let current = GetClipboardSequenceNumber();
                for _ in 0..3 {
                    if let Ok(v) = clip.get_text() {
                        if !v.trim().is_empty() {
                            text = Some(v);
                        }
                        break;
                    }
                    pause(10);
                }
                if open(owner) {
                    // 用户在等待期间再次复制时保留新剪贴板。
                    if current == GetClipboardSequenceNumber() && EmptyClipboard() != 0 {
                        for (fmt, p) in &mut saved {
                            if !SetClipboardData(*fmt, *p).is_null() {
                                *p = null_mut()
                            }
                        }
                    }
                    CloseClipboard();
                }
                break;
            }
        }
    }
    for (_, p) in saved {
        if !p.is_null() {
            GlobalFree(p);
        }
    }
    DestroyWindow(owner);
    text
}
pub fn capture(target: usize, mut n: Note, dir: &Path, fast: bool) -> Result<Note> {
    let mut clip = arboard::Clipboard::new()?;
    // 排队时切换窗口不能将新窗口的内容错误归入原来的来源。
    anyhow::ensure!(
        target != 0 && unsafe { GetForegroundWindow() as usize } == target,
        "前台窗口已切换，请重新收录"
    );
    let selected = if terminal(&n.source_app, &window_class(target)) {
        None
    } else {
        unsafe { selection(target, &mut clip) }
    };
    if selected.is_none() && unsafe { GetForegroundWindow() as usize } != target {
        anyhow::bail!("前台窗口已切换，请重新收录");
    }
    if let Some(t) = selected {
        n.capture_method = "selection".into();
        n.content = t
    } else if let Ok(im) = clip.get_image() {
        let img =
            image::RgbaImage::from_raw(im.width as u32, im.height as u32, im.bytes.into_owned())
                .ok_or_else(|| anyhow::anyhow!("图片错误"))?;
        let a = id();
        let p = format!("{a}.webp");
        let t = format!("{a}-sm.webp");
        let img = image::DynamicImage::ImageRgba8(img);
        img.thumbnail(360, 360).save(dir.join(&t))?;
        img.save(dir.join(&p))?;
        n.capture_method = "clipboard_image".into();
        n.image_path = Some(p);
        n.thumb_path = Some(t);
    } else if fast {
        let text = clip.get_text().unwrap_or_default();
        anyhow::ensure!(!text.trim().is_empty(), "未检测到选区或剪贴板内容");
        n.capture_method = "clipboard_text".into();
        n.content = text;
    } else {
        // Alt+W 未抓到选区时不把旧剪贴板灌入正文框，保持空框供用户直接输入。
        n.capture_method = "quick_input".into();
    }
    Ok(n)
}
pub fn copy(n: &Note, dir: &Path) -> Result<()> {
    let mut c = arboard::Clipboard::new()?;
    if let Some(p) = &n.image_path {
        let img = image::open(dir.join(p))?.into_rgba8();
        c.set_image(arboard::ImageData {
            width: img.width() as usize,
            height: img.height() as usize,
            bytes: img.into_raw().into(),
        })?
    } else {
        c.set_text(&n.content)?
    }
    Ok(())
}

#[test]
fn single_instance_lock_blocks_duplicate_until_dropped() {
    let dir = std::env::temp_dir().join(id());
    let first = single_instance(&dir);
    assert!(first.is_some());
    assert!(single_instance(&dir).is_none());
    drop(first);
    assert!(single_instance(&dir).is_some());
}

#[test]
fn terminal_windows_do_not_receive_copy_shortcuts() {
    assert!(terminal("WindowsTerminal.exe", ""));
    assert!(terminal("unknown.exe", "ConsoleWindowClass"));
    assert!(terminal("", "CASCADIA_HOSTING_WINDOW_CLASS"));
    assert!(terminal("pwsh.exe", ""));
    assert!(!terminal("msedge.exe", "Chrome_WidgetWin_1"));
}

#[test]
fn pack_point_round_trips_signed_coordinates() {
    for (x, y) in [(0, 0), (1234, 567), (-120, 340), (-1920, -1080)] {
        let packed = pack_point(POINT { x, y });
        let out_x = (packed as usize & 0xffff) as u16 as i16 as i32;
        let out_y = ((packed as usize >> 16) & 0xffff) as u16 as i16 as i32;
        assert_eq!((out_x, out_y), (x, y));
    }
}

#[test]
fn drag_hook_synthesizes_left_up_and_cleans_up_on_destroy() {
    unsafe {
        let h = CreateWindowExW(
            0,
            wide("STATIC").as_ptr(),
            null_mut(),
            WS_POPUP,
            0,
            0,
            100,
            100,
            null_mut(),
            null_mut(),
            null_mut(),
            null_mut(),
        );
        assert!(!h.is_null());
        let key = h as isize;
        let proc_addr = drag_proc as *const () as isize;
        let prev = SetWindowLongPtrW(h, GWLP_WNDPROC, proc_addr);
        DRAG_HOOKS.with(|hooks| {
            hooks.borrow_mut().insert(
                key,
                DragHook {
                    prev: if prev == proc_addr { 0 } else { prev },
                    pending: true,
                },
            );
        });

        SendMessageW(h, WM_NCLBUTTONDOWN, HTCAPTION as WPARAM, 0);

        let still_pending = DRAG_HOOKS.with(|hooks| hooks.borrow().get(&key).map(|e| e.pending));
        assert_eq!(still_pending, Some(false));

        let mut msg = std::mem::zeroed::<MSG>();
        let got_up = PeekMessageW(&mut msg, h, WM_LBUTTONUP, WM_LBUTTONUP, PM_REMOVE) != 0;
        assert!(got_up, "expected synthetic WM_LBUTTONUP after drag");

        DestroyWindow(h);
        let still_hooked = DRAG_HOOKS.with(|hooks| hooks.borrow().contains_key(&key));
        assert!(!still_hooked, "expected hook entry removed on WM_NCDESTROY");
    }
}
