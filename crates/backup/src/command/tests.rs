use super::*;
use std::fs;

#[test]
fn changed_staging_stream_cannot_publish_a_restore_plan() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir(root.join("data"))?;
    fs::create_dir(root.join("plugins"))?;
    let asset = root.join("data/asset");
    fs::write(&asset, b"prior")?;
    let mut approved = vec![];
    write_snapshot(&root, &mut approved)?;
    let contents = copy(approved.as_slice(), &mut File::create(root.join(FILENAME))?)?;
    let mut verified = Receipt {
        root: root.clone(),
        contents,
    }
    .verify()?;
    fs::write(&asset, b"other")?;
    let mut different = vec![];
    write_snapshot(&root, &mut different)?;
    let Input::Local(file, _) = &mut verified.input else {
        unreachable!()
    };
    file.set_len(0)?;
    file.write_all(&different)?;
    file.rewind()?;
    fs::write(&asset, b"live")?;
    assert!(verified.restore().is_err());
    assert_eq!(fs::read(asset)?, b"live");
    require_clean(&root)
}

#[test]
fn downloaded_backup_is_validated_before_publication() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    fs::create_dir(root.join("data"))?;
    fs::create_dir(root.join("plugins"))?;
    let file = root.join("data/value");
    fs::write(&file, "old")?;
    let mut bytes = vec![];
    write_snapshot(root, &mut bytes)?;
    fs::write(&file, "current")?;
    assert!(Verified::from_document(root, b"invalid").is_err());
    let staged = Verified::from_document(root, &bytes)?;
    assert_eq!(fs::read_to_string(&file)?, "current");
    staged.restore()?;
    assert_eq!(fs::read_to_string(file)?, "old");
    Ok(())
}
