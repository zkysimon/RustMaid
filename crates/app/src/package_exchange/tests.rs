use std::{fs, io::Write};

use flate2::{write::GzEncoder, Compression};
use tar::{Builder, EntryType, Header};

use super::*;

fn tar_document(entries: &[(&str, EntryType, &[u8])]) -> Result<Vec<u8>> {
    let mut builder = Builder::new(GzEncoder::new(vec![], Compression::fast()));
    for &(name, kind, body) in entries {
        let mut header = Header::new_ustar();
        header.as_mut_bytes()[..name.len()].copy_from_slice(name.as_bytes());
        header.set_entry_type(kind);
        header.set_mode(0o644);
        header.set_mtime(123);
        header.set_size(body.len() as u64);
        if kind.is_symlink() || kind.is_hard_link() {
            header.set_link_name("other")?;
        }
        header.set_cksum();
        builder.append(&header, body)?;
    }
    Ok(builder.into_inner()?.finish()?)
}

#[test]
fn archive_matches_file_contents_and_empty_directories_independently_of_tar_headers() -> Result<()>
{
    let original = Members::from([
        (
            "__init__.py".into(),
            Some(b"from .module import cmd\n".to_vec()),
        ),
        ("empty".into(), None),
        ("lib".into(), None),
        ("lib/empty".into(), Some(vec![])),
    ]);
    let package = archive::pack(&original)?;
    assert_eq!(package, archive::pack(&original)?);
    assert_eq!(archive::unpack(&package)?, original);
    let other = tar_document(&[
        ("lib/empty", EntryType::Regular, &[]),
        ("empty/", EntryType::Directory, &[]),
        (
            "__init__.py",
            EntryType::Regular,
            b"from .module import cmd\n",
        ),
    ])?;
    assert_ne!(package, other);
    assert_eq!(archive::unpack(&other)?, original);
    Ok(())
}

#[test]
fn archive_supports_long_member_names_and_posix_timestamps() -> Result<()> {
    let name = format!("assets/{}.txt", "a".repeat(110));
    let members = Members::from([("assets".to_owned(), None), (name, Some(vec![]))]);
    assert_eq!(archive::unpack(&archive::pack(&members)?)?, members);

    let mut builder = Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
    builder.append_pax_extensions([("mtime", b"123.45".as_slice())])?;
    let mut header = Header::new_ustar();
    header.set_size(0);
    builder.append_data(&mut header, "__init__.py", &[][..])?;
    let bytes = builder.into_inner()?.finish()?;
    assert_eq!(
        archive::unpack(&bytes)?,
        Members::from([("__init__.py".into(), Some(vec![]))])
    );
    Ok(())
}

#[test]
fn archive_rejects_extra_streams_links_traversal_aliases_and_truncation() -> Result<()> {
    for name in [
        "../other.py",
        "./other.py",
        "/other.py",
        "a\\other.py",
        "a:other.py",
        "NUL/data",
        "dir//file",
    ] {
        assert!(archive::unpack(&tar_document(&[(name, EntryType::Regular, b"x")])?).is_err());
    }
    for kind in [EntryType::Symlink, EntryType::Link] {
        assert!(archive::unpack(&tar_document(&[("alias", kind, &[])])?).is_err());
    }
    for alias in ["file.py", "FILE.py", "file.py/data"] {
        let input = tar_document(&[
            ("file.py", EntryType::Regular, b"x"),
            (alias, EntryType::Regular, b"y"),
        ])?;
        assert!(archive::unpack(&input).is_err());
    }
    assert!(archive::pack(&Members::from([
        ("caf\u{e9}.py".into(), Some(vec![])),
        ("cafe\u{301}.py".into(), Some(vec![])),
    ]))
    .is_err());
    let package = tar_document(&[("plugin.toml", EntryType::Regular, b"x")])?;
    assert!(archive::unpack(&package[..package.len() - 1]).is_err());
    assert!(archive::unpack(&[package.as_slice(), package.as_slice()].concat()).is_err());
    let mut gzip = GzEncoder::new(Vec::new(), Compression::fast());
    // Padding with a hidden member after a valid tar terminator is invalid.
    gzip.write_all(&[0; 1024])?;
    gzip.write_all(&[1; 512])?;
    assert!(archive::unpack(&gzip.finish()?).is_err());
    Ok(())
}

#[test]
fn local_source_snapshot_is_bounded_and_refuses_linked_files() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let src = tmp.path().join("library");
    fs::create_dir(&src)?;
    fs::write(src.join("__init__.py"), b"# distribution\n")?;
    fs::create_dir(src.join("data"))?;
    fs::write(src.join("data/empty"), [])?;
    fs::create_dir(src.join("__pycache__"))?;
    fs::write(src.join("__pycache__/ignored"), b"ignored")?;
    fs::create_dir(src.join(".git"))?;
    let PythonArtifact::Directory(snapshot) = read_python_source(&src)? else {
        panic!("not a package")
    };
    assert_eq!(snapshot.len(), 3);
    assert_eq!(snapshot["data/empty"], Some(vec![]));
    fs::write(tmp.path().join("private"), b"outside the package")?;
    fs::hard_link(tmp.path().join("private"), src.join("alias"))?;
    assert!(read_python_source(&src).is_err());
    fs::remove_file(src.join("alias"))?;
    fs::File::create(src.join("oversized"))?.set_len(LIMIT as u64 + 1)?;
    assert!(read_python_source(&src).is_err());
    Ok(())
}

#[test]
fn explicit_archive_reads_a_bounded_regular_file_and_requires_one_package_kind() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("library.tar.gz");
    let valid = Members::from([("__init__.py".into(), Some(b"# local import\n".to_vec()))]);
    fs::write(&path, archive::pack(&valid)?)?;
    assert_eq!(read_local_archive(&path)?, valid);
    assert_eq!(
        read_python_source(&path)?,
        PythonArtifact::Directory(valid.clone())
    );
    assert!(matches!(explicit_archive(&path)?, ArchiveOffer::Python(p) if p.name == "library"));

    let alias = tmp.path().join("linked.tar.gz");
    fs::hard_link(&path, &alias)?;
    assert!(read_local_archive(&alias).is_err());
    fs::remove_file(alias)?;

    let mut mixed = valid;
    mixed.insert(MANIFEST_FILE.into(), Some(b"id = 'library'\n".to_vec()));
    fs::write(&path, archive::pack(&mixed)?)?;
    assert!(read_python_source(&path).is_err());
    assert!(explicit_archive(&path).is_err());
    let resources = Members::from([("assets.txt".into(), Some(vec![]))]);
    fs::write(&path, archive::pack(&resources)?)?;
    assert!(explicit_archive(&path).is_err());
    fs::File::create(&path)?.set_len(LIMIT as u64 + 1)?;
    assert!(read_local_archive(&path).is_err());
    Ok(())
}

#[tokio::test]
async fn local_documents_match_the_receiving_instances_approved_distribution() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let catalog = Catalog::new(root)?;
    let source = root.join("packages/library");
    fs::create_dir_all(source.join("resources"))?;
    fs::write(
        source.join("__init__.py"),
        b"from .commands import command\n",
    )?;
    fs::write(source.join("commands.py"), b"command = 'hello'\n")?;
    fs::write(source.join("resources/example.txt"), b"package resource")?;
    let PythonArtifact::Directory(mut members) = read_python_source(&source)? else {
        unreachable!()
    };
    let bytes = archive::pack(&members)?;
    let ArchiveOffer::Python(offer) =
        match_archive_document(root, &catalog, "library.tar.gz", &bytes).await?
    else {
        panic!("expected a Python directory offer");
    };
    fs::write(source.join("commands.py"), b"# changed after matching\n")?;
    assert!(local_apt::stage(root, &offer, false).is_err());
    assert!(!root.join("plugins/library").exists());
    fs::write(source.join("commands.py"), b"command = 'hello'\n")?;
    members.insert("resources/private.log".into(), Some(b"unapproved".to_vec()));
    assert!(
        match_archive_document(root, &catalog, "library.tar.gz", &archive::pack(&members)?)
            .await
            .is_err()
    );

    let file = b"# local single-file distribution\n";
    fs::write(root.join("packages/sample.py"), file)?;
    assert!(match_local_document(root, "sample.py", file)?.is_some());
    assert!(match_local_document(root, "sample.py", b"# private edit").is_err());

    let other = tempfile::tempdir()?;
    let other_catalog = Catalog::new(other.path())?;
    assert!(match_local_document(other.path(), "sample.py", file)?.is_none());
    assert!(
        match_archive_document(other.path(), &other_catalog, "library.tar.gz", &bytes)
            .await
            .is_err()
    );
    Ok(())
}

#[test]
fn sharing_recognizes_private_files_and_keeps_ordinary_resources() -> Result<()> {
    for path in [
        "debug.LOG",
        "nested/rotation.log.1.gz",
        "nested/PAGERMAID.LOG.TXT",
        "data/pagermaid.log.txt.1",
        "data/watchdog-restarts.jsonl",
        "state/alice.session",
        "state/alice.SESSION-WAL",
        "backup/alice.session.bak.gz",
        "alice.session-shm",
        "alice.session-journal",
        ".env",
        "config.env",
        "deploy/.env.production",
        "tls/server.key",
        ".ssh/id_ed25519",
        ".aws/credentials",
    ] {
        assert!(
            privacy::check_file(path, b"fixture")
                .unwrap_err()
                .is::<PrivatePackageFile>(),
            "{path}"
        );
    }
    for path in [
        "resources/messages.json",
        "default.sqlite",
        "logging.py",
        "session.py",
        "resources/tls.crt",
        "sample.env.example",
        ".env.example",
        ".ssh/id_ed25519.pub",
    ] {
        privacy::check_file(path, b"ordinary distribution resource")?;
    }
    privacy::check_file("roots.pem", b"-----BEGIN CERTIFICATE-----\nfixture\n")?;
    privacy::check_file("parser.py", br#"header = "-----BEGIN PRIVATE KEY-----\n""#)?;
    let fixture = b"-----BEGIN PRIVATE KEY-----\nZml4dHVyZQ==\n-----END PRIVATE KEY-----\n";
    assert!(privacy::check_file("asset.pem", fixture).is_err());
    let escaped = serde_json::to_vec(&serde_json::json!({"key": std::str::from_utf8(fixture)?}))?;
    assert!(privacy::check_file("asset.json", &escaped).is_err());
    Ok(())
}

#[tokio::test]
async fn installed_python_upload_excludes_runtime_files_and_reinstalls_from_the_receivers_source(
) -> Result<()> {
    let sender = tempfile::tempdir()?;
    let recipient = tempfile::tempdir()?;
    let sender_catalog = Catalog::new(sender.path())?;
    let recipient_catalog = Catalog::new(recipient.path())?;
    let original = sender.path().join("approved/library");
    let destination_source = recipient.path().join("packages/library");
    for source in [&original, &destination_source] {
        fs::create_dir_all(source.join("assets"))?;
        fs::write(source.join("__init__.py"), b"# approved distribution\n")?;
        fs::write(source.join("assets/default.txt"), b"default")?;
    }
    let offer = local_apt::Offer::from_path(&original)?;
    local_apt::stage(sender.path(), &offer, false)?.accept();
    fs::write(original.join("assets/default.txt"), b"next source revision")?;
    assert_eq!(
        local_apt::installed_version(sender.path(), "library")?,
        Some(offer.version)
    );
    assert_ne!(
        local_apt::lookup(sender.path(), "library")?
            .unwrap()
            .version,
        local_apt::installed_version(sender.path(), "library")?.unwrap()
    );
    fs::write(
        sender.path().join("plugins/library/assets/session.log"),
        b"private runtime data",
    )?;
    packages::set_enabled(&sender.path().join("plugins"), "library", false)?;
    let document = export(sender.path(), &sender_catalog, "library").await?;
    assert_eq!(document.filename, "library.tar.gz");
    let members = archive::unpack(&document.bytes)?;
    assert!(!members.contains_key("assets/session.log"));
    let ArchiveOffer::Python(offer) = match_archive_document(
        recipient.path(),
        &recipient_catalog,
        &document.filename,
        &document.bytes,
    )
    .await?
    else {
        panic!("expected a local Python offer");
    };
    local_apt::stage(recipient.path(), &offer, false)?.accept();
    assert_eq!(
        fs::read(recipient.path().join("plugins/library/assets/default.txt"))?,
        b"default"
    );
    assert!(!recipient
        .path()
        .join("plugins/library/assets/session.log")
        .exists());
    Ok(())
}

#[tokio::test]
async fn matched_native_offer_rejects_a_changed_component_with_the_same_identity() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let catalog = Catalog::new(root)?;
    let source = root.join("packages/ping");
    fs::create_dir_all(&source)?;
    let manifest = include_bytes!("../../../../examples/ping/plugin.toml").as_slice();
    let wasm = include_bytes!("../../../wasm/tests/fixtures/ping.wasm").as_slice();
    fs::write(source.join(MANIFEST_FILE), manifest)?;
    fs::write(source.join(COMPONENT_FILE), wasm)?;
    let document = tar_document(&[
        (MANIFEST_FILE, EntryType::Regular, manifest),
        (COMPONENT_FILE, EntryType::Regular, wasm),
    ])?;
    let matched = match_native_document(root, &catalog, "ping.tar.gz", &document).await?;

    // Append an empty custom section. The changed guest still passes the usual
    // validation and returns exactly the same plugin ID and version.
    let repacked = [wasm, b"\x00\x04\x03apt"].concat();
    fs::write(source.join(COMPONENT_FILE), &repacked)?;
    let fresh = approved_native(root, &catalog, "ping").await?;
    assert_eq!(fresh.files(&catalog).await?.1, repacked);
    assert!(native_apt::stage(root, &catalog, &matched, false)
        .await
        .is_err());
    assert!(!root.join("plugins/ping").exists());
    Ok(())
}

#[tokio::test]
async fn native_upload_and_matching_use_only_the_two_approved_files() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let catalog = Catalog::new(root)?;
    let source = root.join("packages/ping");
    fs::create_dir_all(&source)?;
    let manifest = include_bytes!("../../../../examples/ping/plugin.toml");
    let wasm = include_bytes!("../../../wasm/tests/fixtures/ping.wasm");
    fs::write(source.join(MANIFEST_FILE), manifest)?;
    fs::write(source.join(COMPONENT_FILE), wasm)?;
    let offer = approved_native(root, &catalog, "ping").await?;
    native_apt::stage(root, &catalog, &offer, false)
        .await?
        .accept();
    fs::write(
        root.join("plugins/ping/session.log"),
        b"private runtime data",
    )?;
    let document = export(root, &catalog, "pm:ping").await?;
    assert_eq!(document.filename, "ping.tar.gz");
    let members = archive::unpack(&document.bytes)?;
    assert_eq!(members.len(), 2);
    assert_eq!(members[MANIFEST_FILE].as_deref(), Some(manifest.as_slice()));
    assert_eq!(members[COMPONENT_FILE].as_deref(), Some(wasm.as_slice()));
    let equivalent = tar_document(&[
        (COMPONENT_FILE, EntryType::Regular, wasm),
        (MANIFEST_FILE, EntryType::Regular, manifest),
    ])?;
    assert_eq!(
        match_native_document(root, &catalog, "ping.tar.gz", &equivalent)
            .await?
            .name,
        "ping"
    );
    let mut edited = members.clone();
    edited.insert(COMPONENT_FILE.into(), Some(vec![1]));
    assert!(
        match_native_document(root, &catalog, "ping.tar.gz", &archive::pack(&edited)?)
            .await
            .is_err()
    );
    let mut extra = members;
    extra.insert("extra".into(), Some(vec![]));
    assert!(
        match_archive_document(root, &catalog, "ping.tar.gz", &archive::pack(&extra)?)
            .await
            .is_err()
    );
    assert!(
        match_native_document(root, &catalog, "../ping.tar.gz", &equivalent)
            .await
            .is_err()
    );
    packages::set_enabled(&root.join("plugins"), "pm:ping", false)?;
    let receipt = root.join("plugins/ping.disabled/.rustmaid-apt.json");
    let original = fs::read(&receipt)?;
    fs::write(&receipt, b"invalid receipt")?;
    assert!(export(root, &catalog, "ping").await.is_err());
    fs::write(receipt, original)?;
    fs::rename(source, root.join("unavailable-distribution"))?;
    assert_eq!(export(root, &catalog, "ping").await?.bytes, document.bytes);
    fs::write(
        root.join("plugins/ping.disabled/plugin.toml"),
        b"# private edit",
    )?;
    assert!(export(root, &catalog, "ping").await.is_err());
    Ok(())
}
