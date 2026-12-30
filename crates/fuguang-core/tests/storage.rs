use anyhow::Result;
use fuguang_core::*;
#[test]
fn paging_and_soft_delete() -> Result<()> {
    let db = Db::open(":memory:")?;
    let mut first = db.save(
        Note {
            content: "one".into(),
            ..Default::default()
        },
        false,
        true,
    )?;
    let second = db.save(
        Note {
            content: "two".into(),
            ..Default::default()
        },
        false,
        true,
    )?;
    assert!(second.updated_at > first.updated_at);
    assert_eq!(db.page(Some(0), "", "", false, 1)?[0].id, first.id);
    assert_eq!(db.page(None, "", "", false, 1)?[0].id, second.id);
    first.deleted_at = Some(now());
    db.save(first, false, true)?;
    assert_eq!(db.list(Some(second.updated_at), "", "", false)?.len(), 1);
    assert_eq!(db.list(None, "one", "", false)?.len(), 0);
    Ok(())
}
#[test]
fn export_image_and_reject_foreign_paths() -> Result<()> {
    let dir = std::env::temp_dir().join(id());
    let out = dir.join("backup");
    let (pic, thumb) = pictures(include_bytes!("../../fuguang-server/src/icon.png"), &dir)?;
    let mut note = Note {
        image_path: Some(pic.clone()),
        thumb_path: Some(thumb),
        source_title: "a: b\n---".into(),
        ..Default::default()
    };
    note.normalize()?;
    note.export(&dir, &out)?;
    let md = out.join(format!("{}.md", note.id));
    assert!(fs::read_to_string(&md)?.contains(&format!("![](assets/{pic})")));
    assert_eq!(
        fs::read(dir.join(&pic))?,
        fs::read(out.join("assets").join(&pic))?
    );
    note.deleted_at = Some(now());
    note.export(&dir, &out)?;
    assert!(!md.exists());
    note.image_path = Some("../private.webp".into());
    assert!(note.normalize().is_err());
    fs::remove_dir_all(dir)?;
    Ok(())
}
use std::fs;
