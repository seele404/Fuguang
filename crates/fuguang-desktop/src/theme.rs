use super::*;
use crate::sync::Config;

fn artwork(name: &str) -> Option<&'static [u8]> {
    Some(match name {
        "夜墨白梅" => include_bytes!("../art/plum.png"),
        "晨纸海棠" => include_bytes!("../art/blossom.png"),
        "窗外树影" => include_bytes!("../art/shadow.png"),
        "秋夜银杏" => include_bytes!("../art/ginkgo.png"),
        _ => return None,
    })
}
pub fn valid(name: &str) -> bool {
    matches!(name, "纯净深色" | "纯净浅色") || artwork(name).is_some()
}
pub fn name(c: &Config) -> &str {
    // 旧设置只有明暗位。未知名称也回退到原来的纯色。
    if valid(&c.theme) {
        &c.theme
    } else if c.light {
        "纯净浅色"
    } else {
        "纯净深色"
    }
}
pub fn save(root: &Path, c: &Config) -> Result<()> {
    let tmp = root.join("settings.tmp");
    fs::write(&tmp, serde_json::to_vec(c)?)?;
    fs::rename(tmp, root.join("settings.json"))?;
    Ok(())
}
pub fn apply(u: &Main, name: &str) {
    u.set_theme(name.into());
    u.set_art(slint::Image::default());
    let Some(bytes) = artwork(name) else { return };
    let weak = u.as_weak();
    let expected = name.to_owned();
    // 旧窗口及过期主题的解码结果不能覆盖新的选择。
    thread::spawn(move || {
        let Ok(img) = image::load_from_memory(bytes) else {
            return;
        };
        let rgba = img.into_rgba8();
        let buf = Pixels::clone_from_slice(rgba.as_raw(), rgba.width(), rgba.height());
        let _ = weak.upgrade_in_event_loop(move |ui| {
            if ui.get_theme() == expected.as_str() {
                ui.set_art(picture(Some(buf)))
            }
        });
    });
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn old_settings_and_unknown_names() -> Result<()> {
        assert_eq!(Config::default().theme, "晨纸海棠");
        assert_eq!(name(&Config::default()), "晨纸海棠");
        for (json, want) in [
            (r#"{"light":true}"#, "纯净浅色"),
            (r#"{"light":false}"#, "纯净深色"),
            (r#"{"theme":"invalid","light":true}"#, "纯净浅色"),
        ] {
            let cfg: Config = serde_json::from_str(json)?;
            assert_eq!(name(&cfg), want);
        }
        Ok(())
    }
    #[test]
    fn packaged_art_and_saved_choices() -> Result<()> {
        let dir = std::env::temp_dir().join(id());
        fs::create_dir_all(&dir)?;
        for label in [
            "夜墨白梅",
            "晨纸海棠",
            "窗外树影",
            "秋夜银杏",
            "纯净深色",
            "纯净浅色",
        ] {
            if !label.starts_with("纯净") {
                let img = image::load_from_memory(artwork(label).unwrap())?;
                assert!(img.has_alpha());
                assert_eq!(img.width(), img.height() * 3);
            }
            let config = Config {
                theme: label.into(),
                ..Default::default()
            };
            save(&dir, &config)?;
            assert_eq!(name(&sync::config(&dir)), label);
        }
        fs::remove_dir_all(dir)?;
        Ok(())
    }
}
