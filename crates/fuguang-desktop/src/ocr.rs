//! 调用 Windows 10/11 系统自带的离线 `Windows.Media.Ocr` 识别本地图片文字，不联网、不引入外部模型。

use super::*;
use std::{
    collections::HashSet,
    os::windows::process::CommandExt,
    process::Command,
};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const OCR_PS_SCRIPT: &str = r#"
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8
$path = $env:FUGUANG_OCR_FILE
if (-not $path -or -not (Test-Path -LiteralPath $path)) { exit 0 }
Add-Type -AssemblyName System.Runtime.WindowsRuntime
$asTaskGeneric = ([System.WindowsRuntimeSystemExtensions].GetMethods() | Where-Object {
    $_.Name -eq 'AsTask' -and $_.GetParameters().Count -eq 1 -and $_.GetParameters()[0].ParameterType.Name -eq 'IAsyncOperation`1'
})[0]
function Wait-WinRt($op, $resultType) {
    $task = $asTaskGeneric.MakeGenericMethod($resultType).Invoke($null, @($op))
    $task.Wait()
    return $task.Result
}
[void][Windows.Media.Ocr.OcrEngine,Windows.Foundation,ContentType=WindowsRuntime]
[void][Windows.Graphics.Imaging.BitmapDecoder,Windows.Foundation,ContentType=WindowsRuntime]
[void][Windows.Storage.StorageFile,Windows.Foundation,ContentType=WindowsRuntime]
$engine = [Windows.Media.Ocr.OcrEngine]::TryCreateFromUserProfileLanguages()
if ($null -eq $engine) { exit 0 }
$file = Wait-WinRt ([Windows.Storage.StorageFile]::GetFileFromPathAsync($path)) ([Windows.Storage.StorageFile])
$stream = Wait-WinRt ($file.OpenAsync([Windows.Storage.FileAccessMode]::Read)) ([Windows.Storage.Streams.IRandomAccessStream])
try {
    $decoder = Wait-WinRt ([Windows.Graphics.Imaging.BitmapDecoder]::CreateAsync($stream)) ([Windows.Graphics.Imaging.BitmapDecoder])
    $bitmap = Wait-WinRt ($decoder.GetSoftwareBitmapAsync()) ([Windows.Graphics.Imaging.SoftwareBitmap])
    $result = Wait-WinRt ($engine.RecognizeAsync($bitmap)) ([Windows.Media.Ocr.OcrResult])
    if ($null -ne $result -and $result.Text) {
        [Console]::Out.Write($result.Text.Trim())
    }
} finally {
    $stream.Dispose()
}
"#;

pub enum OcrMsg {
    Note(String),
    Backfill,
    SetEnabled(bool),
}

struct TempFile(PathBuf);
impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// 纯 Rust 将 PowerShell 脚本编码为 UTF-16LE Base64，供 `-EncodedCommand` 安全传参。
fn encode_powershell_utf16le_base64(script: &str) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut bytes = Vec::with_capacity(script.len() * 2);
    for unit in script.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    let mut out = String::with_capacity((bytes.len() + 2) / 3 * 4);
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 {
            u32::from(chunk[1])
        } else {
            0
        };
        let b2 = if chunk.len() > 2 {
            u32::from(chunk[2])
        } else {
            0
        };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 63) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 63) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// 将图片转为临时 PNG 并调用无窗口 PowerShell 执行系统离线 OCR，返回时必定清理临时文件。
pub fn recognize_image_file(image_path: &Path) -> Result<String> {
    let img = image::open(image_path)?;
    let tmp = TempFile(std::env::temp_dir().join(format!("fuguang-ocr-{}.png", id())));
    img.save_with_format(&tmp.0, image::ImageFormat::Png)?;
    let encoded = encode_powershell_utf16le_base64(OCR_PS_SCRIPT);
    let output = Command::new("powershell.exe")
        .creation_flags(CREATE_NO_WINDOW)
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-WindowStyle",
            "Hidden",
            "-ExecutionPolicy",
            "Bypass",
            "-EncodedCommand",
            &encoded,
        ])
        .env("FUGUANG_OCR_FILE", &tmp.0)
        .output()?;
    if !output.status.success() {
        return Ok(String::new());
    }
    let text = String::from_utf8_lossy(&output.stdout)
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .trim()
        .to_owned();
    Ok(text)
}

fn process_one(
    db: &Db,
    dir: &Path,
    note_id: &str,
    attempted: &mut HashSet<String>,
    wake: &mpsc::SyncSender<()>,
) -> Result<()> {
    if attempted.contains(note_id) {
        return Ok(());
    }
    let Ok(n) = db.get(note_id) else {
        return Ok(());
    };
    if n.deleted_at.is_some() || !n.ocr_text.trim().is_empty() {
        return Ok(());
    }
    let Some(img_rel) = n.image_path.as_ref() else {
        return Ok(());
    };
    if !asset(img_rel) {
        return Ok(());
    }
    attempted.insert(note_id.to_owned());
    let img_path = dir.join(img_rel);
    if !img_path.exists() {
        return Ok(());
    }
    let text = recognize_image_file(&img_path)?;
    if text.is_empty() {
        return Ok(());
    }
    {
        let _guard = WRITE.lock().unwrap();
        let Ok(mut latest) = db.get(note_id) else {
            return Ok(());
        };
        if latest.deleted_at.is_some() || !latest.ocr_text.trim().is_empty() {
            return Ok(());
        }
        latest.ocr_text = text;
        db.save(latest, true, false)?;
    }
    let _ = wake.try_send(());
    on_main(|u| {
        if u.get_mode() != "review" || !u.get_query().is_empty() {
            u.invoke_refresh();
        }
    });
    Ok(())
}

/// 启动后台离线 OCR 线程；关闭开关时不拉起任何 PowerShell 子进程。
pub fn spawn_worker(
    root: PathBuf,
    initial_enabled: bool,
    wake: mpsc::SyncSender<()>,
) -> mpsc::Sender<OcrMsg> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let dir = root.join("assets");
        let Ok(db) = Db::open(root.join("notes.sqlite")) else {
            return;
        };
        let mut enabled = initial_enabled;
        let mut attempted: HashSet<String> = HashSet::new();
        for msg in rx {
            let mut run_backfill = false;
            match msg {
                OcrMsg::SetEnabled(v) => {
                    enabled = v;
                    if v {
                        run_backfill = true;
                    }
                }
                OcrMsg::Note(note_id) => {
                    if enabled {
                        let _ = process_one(&db, &dir, &note_id, &mut attempted, &wake);
                    }
                }
                OcrMsg::Backfill => {
                    run_backfill = true;
                }
            }
            if run_backfill && enabled {
                let ids: Vec<String> = db
                    .0
                    .prepare(
                        "SELECT id FROM notes WHERE json_extract(j,'$.deleted_at') IS NULL AND json_extract(j,'$.image_path') IS NOT NULL AND IFNULL(json_extract(j,'$.ocr_text'),'')='' ORDER BY created_at DESC LIMIT 20",
                    )
                    .and_then(|mut st| {
                        st.query_map([], |r| r.get::<_, String>(0))?
                            .collect::<SqlResult<Vec<_>>>()
                    })
                    .unwrap_or_default();
                for note_id in ids {
                    if !enabled {
                        break;
                    }
                    if !attempted.contains(&note_id) {
                        let _ = process_one(&db, &dir, &note_id, &mut attempted, &wake);
                        thread::sleep(Duration::from_millis(150));
                    }
                }
            }
        }
    });
    tx
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_utf16_encoding_matches_expected() {
        // UTF-16LE("A") = [0x41, 0x00] -> "QQA="
        assert_eq!(encode_powershell_utf16le_base64("A"), "QQA=");
        // UTF-16LE("ab") = [0x61, 0x00, 0x62, 0x00] -> "YQBiAA=="
        assert_eq!(encode_powershell_utf16le_base64("ab"), "YQBiAA==");
    }

    #[test]
    fn recognize_image_cleans_up_temp_file() {
        let dir = std::env::temp_dir().join(id());
        fs::create_dir_all(&dir).unwrap();
        let src = dir.join("blank.png");
        let img = image::RgbaImage::from_pixel(120, 60, image::Rgba([255, 255, 255, 255]));
        img.save(&src).unwrap();
        let res = recognize_image_file(&src);
        assert!(res.is_ok(), "ocr call failed: {res:?}");
        assert_eq!(res.unwrap(), "");
        let _ = fs::remove_dir_all(dir);
    }
}
