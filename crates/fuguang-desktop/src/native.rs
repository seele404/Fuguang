use super::*;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::ptr::null_mut;
use windows_sys::Win32::{
    Foundation::*,
    System::{DataExchange::*, Memory::GMEM_MOVEABLE, Ole::OleDuplicateData, Threading::*},
    UI::{Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
};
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
pub fn drag(w: &slint::Window) {
    unsafe {
        ReleaseCapture();
        PostMessageW(hwnd(w), WM_NCLBUTTONDOWN, HTCAPTION as usize, 0);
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

unsafe fn selection(target: usize, clip: &mut arboard::Clipboard) -> Option<String> {
    for _ in 0..50 {
        if GetAsyncKeyState(VK_MENU as i32) >= 0 {
            break;
        }
        pause(6)
    }
    if GetAsyncKeyState(VK_MENU as i32) < 0 || GetForegroundWindow() as usize != target {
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
    // 复制可转移的全局内存格式，跳过 GDI 句柄及应用私有格式。
    let mut saved = vec![];
    let mut f = 0;
    loop {
        f = EnumClipboardFormats(f);
        if f == 0 {
            break;
        }
        if matches!(f, 1 | 7 | 8 | 13 | 15 | 16 | 17 | 49152..=65535) {
            let src = GetClipboardData(f);
            if !src.is_null() {
                let ptr = OleDuplicateData(src, f as u16, GMEM_MOVEABLE);
                if !ptr.is_null() {
                    saved.push((f, ptr))
                }
            }
        }
    }
    let before = GetClipboardSequenceNumber();
    let safe = CountClipboardFormats() == 0 || !saved.is_empty();
    CloseClipboard();
    let mut text = None;
    // 备份期间如果剪贴板或前台已经变化，就不再发出组合键。
    if safe
        && GetForegroundWindow() as usize == target
        && GetClipboardSequenceNumber() == before
        && GetAsyncKeyState(VK_MENU as i32) >= 0
    {
        for (key, flags) in [
            (VK_CONTROL, 0),
            (VK_C, 0),
            (VK_C, KEYEVENTF_KEYUP),
            (VK_CONTROL, KEYEVENTF_KEYUP),
        ] {
            keybd_event(key as u8, 0, flags, 0)
        }
        for _ in 0..28 {
            pause(5);
            if GetClipboardSequenceNumber() != before {
                let current = GetClipboardSequenceNumber();
                if let Ok(v) = clip.get_text() {
                    if !v.trim().is_empty() {
                        text = Some(v)
                    }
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
pub fn capture(target: usize, mut n: Note, dir: &Path) -> Result<Note> {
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
        n.image_path = Some(p);
        n.thumb_path = Some(t);
    } else {
        n.content = clip.get_text().unwrap_or_default()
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
fn terminal_windows_do_not_receive_copy_shortcuts() {
    assert!(terminal("WindowsTerminal.exe", ""));
    assert!(terminal("unknown.exe", "ConsoleWindowClass"));
    assert!(terminal("", "CASCADIA_HOSTING_WINDOW_CLASS"));
    assert!(terminal("pwsh.exe", ""));
    assert!(!terminal("msedge.exe", "Chrome_WidgetWin_1"));
}
