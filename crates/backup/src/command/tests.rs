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
    verified.file.set_len(0)?;
    verified.file.write_all(&different)?;
    verified.file.rewind()?;
    fs::write(&asset, b"live")?;
    assert!(verified.restore().is_err());
    assert_eq!(fs::read(asset)?, b"live");
    require_clean(&root)
}
