//! Keep all packaged Python adapters in one directory outside the native core.

use std::{
    fs, io,
    path::{Path, PathBuf},
};

fn sources(directory: &Path, output: &mut Vec<PathBuf>) -> io::Result<()> {
    for item in fs::read_dir(directory)? {
        let entry = item?;
        if entry.file_type()?.is_dir() {
            sources(&entry.path(), output)?;
        } else if entry.path().extension().is_some_and(|ext| ext == "py") {
            output.push(entry.path());
        }
    }
    Ok(())
}

#[test]
fn first_party_runtime_python_stays_within_the_legacy_adapter() -> io::Result<()> {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let root = crates.parent().unwrap();
    let mut files = Vec::new();
    for item in fs::read_dir(crates)? {
        let src = item?.path().join("src");
        if src.is_dir() {
            sources(&src, &mut files)?;
        }
    }
    assert!(
        files.is_empty(),
        "Python outside the shared compatibility directory: {files:?}"
    );
    sources(&root.join("compat/python"), &mut files)?;
    files.sort();
    let mut total = 0;
    for path in &files {
        let lines = fs::read_to_string(path)?
            .lines()
            .filter(|s| {
                let line = s.trim();
                !line.is_empty() && !line.starts_with('#')
            })
            .count();
        total += lines;
        println!("{}: {lines}", path.strip_prefix(root).unwrap().display());
    }
    println!(
        "first-party runtime Python: {} files, {total} nonblank, noncomment lines",
        files.len()
    );
    // Same-process reload adds adapter-only bookkeeping for the SDK's Python
    // objects: asyncio task ownership, actual executor futures, shared module
    // bindings and APScheduler job snapshots. The transaction, validation,
    // routing, admission and process supervision remain in Rust. Keep a tight
    // explicit budget (519 lines at the time of this change) and retain the
    // prohibition on Python sources in crates above.
    const MAX_RUNTIME_ADAPTER_LINES: usize = 530;
    assert!(
        total <= MAX_RUNTIME_ADAPTER_LINES,
        "budget exceeded; move implementation into Rust"
    );
    Ok(())
}
