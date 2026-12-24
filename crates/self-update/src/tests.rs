use std::{collections::BTreeMap, fs as stdfs, io, sync::Arc};

use flate2::{write::GzEncoder, Compression};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tar::{Builder, EntryType, Header};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use super::*;

const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
const OTHER: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const TAG: &str = "build-0123456789ab";
const VERSION: &str = pagermaid_model::VERSION;
const API: &str = "/repos/zkysimon/RustMaid";
const DOWNLOAD: &str = "/zkysimon/RustMaid/releases/download";
type Files = BTreeMap<String, Vec<u8>>;
type Routes = BTreeMap<String, Vec<u8>>;

fn sha(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn info(t: Target, legacy: bool, commit: &str) -> Vec<u8> {
    serde_json::to_vec(
        &json!({"schema":1,"repository":release::REPOSITORY,"commit":commit,
        "version": VERSION,"target":t.0, "flavor":if legacy {"legacy"} else {"core"}}),
    )
    .unwrap()
}

fn wheel_zip(package: &str, version: &str, metadata: &[u8]) -> Vec<u8> {
    use std::io::Write;
    let mut builder = zip::ZipWriter::new(io::Cursor::new(Vec::new()));
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    builder
        .start_file(format!("{package}/__init__.py"), options)
        .unwrap();
    builder.write_all(b"# offline fixture\n").unwrap();
    builder
        .start_file(format!("{package}-{version}.dist-info/METADATA"), options)
        .unwrap();
    builder.write_all(metadata).unwrap();
    builder.finish().unwrap().into_inner()
}

fn files(target: Target, legacy: bool) -> Files {
    let mut files = BTreeMap::new();
    let dir = if legacy { "legacy/" } else { "" };
    for name in [
        "BUILD-INFO.txt",
        "LICENSE",
        "NOTICE.md",
        "LICENSES/PagerMaid-Modify.txt",
        "LICENSES/PagerMaid-Pyro.txt",
        "LICENSES/Rust-dependencies.txt",
        "LICENSES/COPYRIGHT-library.html",
    ] {
        files.insert(format!("{dir}{name}"), name.as_bytes().to_vec());
    }
    files.insert(
        format!("{dir}RELEASE-INFO.json"),
        info(target, legacy, COMMIT),
    );
    if legacy {
        files.insert(target.binary(true).into(), b"worker fixture".to_vec());
        files.insert(
            "legacy/PYTHON-ABI.txt".into(),
            format!("{}\n", target.abi()).into_bytes(),
        );
        files.insert("legacy/SDK-NOTICES.md".into(), b"notices".to_vec());
        files.insert("legacy/sources.txt".into(), b"sources".to_vec());
        let mut lock = String::new();
        for pkg in ["pyrogram", "telethon"] {
            let metadata = format!("Metadata-Version: 2.1\nName: {pkg}\nVersion: 1.0\n");
            let bytes = wheel_zip(pkg, "1.0", metadata.as_bytes());
            lock.push_str(&format!("{pkg}==1.0 --hash=sha256:{}\n", sha(&bytes)));
            files.insert(format!("legacy/wheels/{pkg}-1.0-py3-none-any.whl"), bytes);
        }
        files.insert("legacy/requirements.txt".into(), lock.into_bytes());
    } else {
        for name in [
            "INSTALL.md",
            "utils/configure.sh",
            "utils/install.sh",
            "utils/install-common.sh",
            "utils/docker.md",
        ] {
            files.insert(name.into(), name.as_bytes().to_vec());
        }
        files.insert(target.binary(false).into(), b"core fixture".to_vec());
    }
    files
}

fn packed(files: &Files) -> Vec<u8> {
    let mut tar = Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
    for (name, bytes) in files {
        let mut h = Header::new_gnu();
        h.set_size(bytes.len() as u64);
        h.set_mode(0o755);
        tar.append_data(&mut h, name, &**bytes).unwrap();
    }
    tar.into_inner().unwrap().finish().unwrap()
}

fn routes(tag: &str, assets: Files, digests: bool) -> Routes {
    let mut assets = assets;
    let sums: String = assets
        .iter()
        .map(|(n, b)| format!("{}  {n}\n", sha(b)))
        .collect();
    assets.insert("SHA256SUMS".into(), sums.into_bytes());
    let list: Vec<_> = assets.iter().map(|(name,bytes)|json!({"name":name,"size":bytes.len(),"state":"uploaded",
        "digest":digests.then(||format!("sha256:{}",sha(bytes))),"browser_download_url":"https://untrusted.invalid/ignored"})).collect();
    let mut routes: Routes = assets
        .into_iter()
        .map(|(n, b)| (format!("{DOWNLOAD}/{tag}/{n}"), b))
        .collect();
    let versions = json!([
        {"tag_name":"v-draft","draft":true,"assets":[],"target_commitish":"main"},
        {"tag_name":"unrelated","draft":false,"assets":[],"target_commitish":"main"},
        {"tag_name":tag,"draft":false,"prerelease":true,"published_at":"2026-12-23T11:05:00Z","target_commitish":"main","assets":list}
    ]);
    routes.insert(
        format!("{API}/releases?per_page=30&page=1"),
        serde_json::to_vec(&versions).unwrap(),
    );
    routes.insert(
        format!("{API}/git/ref/tags/{tag}"),
        serde_json::to_vec(&json!({
            "ref":format!("refs/tags/{tag}"),"object":{"type":"commit","sha":COMMIT}
        }))
        .unwrap(),
    );
    routes
}

struct Server {
    github: Github,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Server {
    async fn new(routes: Routes) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let github = Github::loopback(listener.local_addr().unwrap());
        let routes = Arc::new(routes);
        let task = tokio::spawn(async move {
            loop {
                let (socket, _) = listener.accept().await.unwrap();
                let routes = Arc::clone(&routes);
                tokio::spawn(async move {
                    let mut socket = BufReader::new(socket);
                    let mut line = String::new();
                    socket.read_line(&mut line).await.unwrap();
                    let path = line.split_ascii_whitespace().nth(1).unwrap().to_owned();
                    loop {
                        line.clear();
                        let n = socket.read_line(&mut line).await.unwrap();
                        if n == 0 || line == "\r\n" {
                            break;
                        }
                        for header in ["authorization:", "cookie:", "referer:"] {
                            assert!(!line.to_ascii_lowercase().starts_with(header));
                        }
                    }
                    let (status, body) = routes
                        .get(&path)
                        .map_or(("404 Not Found", &[][..]), |b| ("200 OK", &b[..]));
                    socket.write_all(format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",body.len()).as_bytes()).await.unwrap();
                    let _ = socket.write_all(body).await;
                });
            }
        });
        Self { github, task }
    }
}

fn install() -> (tempfile::TempDir, PathBuf) {
    let work = tempfile::tempdir().unwrap();
    let base = work.path().join("installation");
    fs::private_dir(&base).unwrap();
    (work, base)
}

#[tokio::test]
async fn unified_cached_release_rechecks_every_packaged_byte() -> Result<()> {
    let t = Target("x86_64-unknown-linux-gnu");
    let mut full = files(t, false);
    full.extend(files(t, true));
    let bytes = packed(&full);
    let server = Server::new(routes(
        TAG,
        Files::from([(t.package_name()?.into(), bytes.clone())]),
        true,
    ))
    .await;
    let (work, base) = install();
    let directory = fs::store(&base, "versions")?.join(COMMIT);
    fs::private_dir(&directory)?;
    let archive = work.path().join("release.tar.gz");
    stdfs::write(&archive, bytes)?;
    let mut inventory = Inventory::default();
    archive::extract(&archive, &directory, t, &mut inventory)?;
    inventory.verify(&directory, true)?;
    let instance = base.join("data");
    fs::private_dir(&instance)?;
    stdfs::write(instance.join("account.session"), b"untouched")?;

    // An identity-only check needs no release assets. force must, however,
    // validate even an already-selected cache against a fresh unified asset.
    let offline = Server::new(routes(TAG, Files::new(), true)).await;
    assert_eq!(
        prepare_from(&offline.github, &base, &directory, t, false).await?,
        Prepared::Current { tag: TAG.into() }
    );
    for member in ["utils/docker.md", "legacy/SDK-NOTICES.md"] {
        let path = directory.join(member);
        let original = stdfs::read(&path)?;
        stdfs::write(&path, vec![b'X'; original.len()])?;
        let error = prepare_from(&server.github, &base, &directory, t, true)
            .await
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("SHA-256 mismatch"),
            "{error:#}"
        );
        stdfs::write(&path, original)?;
    }
    fs::private_dir(&directory.join("plugins"))?;
    let error = prepare_from(&server.github, &base, &directory, t, true)
        .await
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("unexpected member"),
        "{error:#}"
    );
    assert_eq!(stdfs::read(instance.join("account.session"))?, b"untouched");
    assert_eq!(stdfs::read_dir(directory.parent().unwrap())?.count(), 1);
    Ok(())
}

#[tokio::test]
async fn missing_unified_asset_does_not_fall_back_to_split_release() -> Result<()> {
    let t = Target("x86_64-unknown-linux-gnu");
    let base = tempfile::tempdir()?;
    let old = Files::from([
        (format!("rustmaid-core-{}.tar.gz", t.0), b"old app".to_vec()),
        (
            format!("rustmaid-legacy-{}-py3.10.tar.gz", t.0),
            b"old worker".to_vec(),
        ),
    ]);
    let server = Server::new(routes(TAG, old, true)).await;
    let error = prepare_from(&server.github, base.path(), base.path(), t, false)
        .await
        .unwrap_err();
    assert!(
        format!("{error:#}").contains(&format!(
            "missing SHA256SUMS entry for {}",
            t.package_name()?
        )),
        "{error:#}"
    );
    assert!(!base
        .path()
        .join(".rustmaid-updates/versions")
        .join(COMMIT)
        .exists());
    assert!(!base
        .path()
        .join(".rustmaid-updates/selection.json")
        .exists());
    Ok(())
}

fn release_row(tag: &str, stamp: &str, pre: bool) -> Value {
    json!({"tag_name":tag,"draft":false,"prerelease":pre,
        "target_commitish":"main","published_at":stamp,"assets":[]})
}

#[tokio::test]
async fn publication_order_beats_api_order_and_reaches_next_page() -> Result<()> {
    let first = format!("{API}/releases?per_page=30&page=1");
    let second = format!("{API}/releases?per_page=30&page=2");
    let mut page = vec![
        release_row("build-cccccccccccc", "2026-12-23T01:22:00Z", true),
        release_row("build-c19f4f3fc377", "2026-12-23T11:05:00Z", true),
        release_row("build-b1181dd46daa", "2026-12-23T02:05:00Z", true),
        release_row("v9.0.0", "2026-12-22T00:00:00Z", false),
    ];
    // A full page must not be mistaken for the end of the feed.
    for i in 0..26 {
        page.push(release_row(
            &format!("unrelated-{i}"),
            "2026-12-31T00:00:00Z",
            false,
        ));
    }
    let newer = release_row("v2.0.0", "2026-12-23T12:00:00Z", false);
    let tie = release_row("build-eeeeeeeeeeee", "2026-12-23T12:00:00Z", true);
    for tail in [
        vec![tie.clone(), newer.clone()],
        vec![newer.clone(), tie.clone()],
    ] {
        let routes = Routes::from([
            (first.clone(), serde_json::to_vec(&page)?),
            (second.clone(), serde_json::to_vec(&tail)?),
        ]);
        let server = Server::new(routes).await;
        assert_eq!(server.github.latest().await?.tag, "v2.0.0");
    }
    page.truncate(4);
    let server = Server::new(Routes::from([(first, serde_json::to_vec(&page)?)])).await;
    assert_eq!(server.github.latest().await?.tag, "build-c19f4f3fc377");
    Ok(())
}

#[tokio::test]
async fn ambiguous_or_truncated_release_feed_refuses_to_guess() -> Result<()> {
    let first = format!("{API}/releases?per_page=30&page=1");
    let good = release_row(TAG, "2026-12-23T11:05:00Z", true);
    for malformed in [Value::Null, json!("2026-02-30T11:05:00Z"), json!("invalid")] {
        let bad = json!({"tag_name":"v2.0.0","draft":false,"published_at":malformed,
            "target_commitish":"main","assets":[]});
        let server = Server::new(Routes::from([(
            first.clone(),
            serde_json::to_vec(&[good.clone(), bad])?,
        )]))
        .await;
        assert!(server
            .github
            .latest()
            .await
            .err()
            .unwrap()
            .to_string()
            .contains("publication"));
    }
    let server = Server::new(Routes::from([(
        first.clone(),
        serde_json::to_vec(&[good.clone(), good.clone()])?,
    )]))
    .await;
    assert!(server
        .github
        .latest()
        .await
        .err()
        .unwrap()
        .to_string()
        .contains("duplicate"));
    let mut routes = Routes::new();
    for page in 1..=20 {
        let rows = (0..30)
            .map(|n| release_row(&format!("v{page}.{n}"), "2026-12-23T11:05:00Z", false))
            .collect::<Vec<_>>();
        routes.insert(
            format!("{API}/releases?per_page=30&page={page}"),
            serde_json::to_vec(&rows)?,
        );
    }
    let server = Server::new(routes).await;
    assert!(server
        .github
        .latest()
        .await
        .err()
        .unwrap()
        .to_string()
        .contains("bounded scan"));
    Ok(())
}

#[tokio::test]
async fn verified_release_ancestry_prevents_downgrade_even_with_force() -> Result<()> {
    let target = Target("x86_64-unknown-linux-gnu");
    let (_work, base) = install();
    stdfs::write(base.join("RELEASE-INFO.json"), info(target, false, OTHER))?;
    let cmp = format!("{API}/compare/{OTHER}...{COMMIT}?per_page=1&page=1");
    let path = format!("{API}/releases?per_page=30&page=1");
    let tagref = format!("{API}/git/ref/tags/{TAG}");
    let mut responses = Routes::from([
        (
            path,
            serde_json::to_vec(&[release_row(TAG, "2026-12-23T11:05:00Z", true)])?,
        ),
        (
            tagref,
            serde_json::to_vec(
                &json!({"ref":format!("refs/tags/{TAG}"),"object":{"type":"commit","sha":COMMIT}}),
            )?,
        ),
    ]);
    for (status, ahead, behind, merge) in [
        ("behind", 0, 1, COMMIT),
        ("diverged", 1, 1, COMMIT),
        ("ahead", 1, 0, COMMIT),
    ] {
        responses.insert(
            cmp.clone(),
            serde_json::to_vec(&json!({"status":status,"ahead_by":ahead,"behind_by":behind,
            "base_commit":{"sha":OTHER},"merge_base_commit":{"sha":merge}}))?,
        );
        let server = Server::new(responses.clone()).await;
        for force in [false, true] {
            let error = prepare_from(&server.github, &base, &base, target, force)
                .await
                .unwrap_err();
            assert!(
                format!("{error:#}").contains("refusing automatic downgrade"),
                "{error:#}"
            );
        }
    }
    responses.insert(
        cmp,
        serde_json::to_vec(&json!({"status":"ahead","ahead_by":1,"behind_by":0,
        "base_commit":{"sha":OTHER},"merge_base_commit":{"sha":OTHER}}))?,
    );
    let server = Server::new(responses).await;
    server.github.ensure_forward(OTHER, COMMIT).await?;
    server.github.ensure_forward(OTHER, OTHER).await?;
    // The correct future release reaches manifest integrity validation, not
    // an earlier release or an archive supplied by an unverified feed row.
    let error = prepare_from(&server.github, &base, &base, target, false)
        .await
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("missing SHA256SUMS"),
        "{error:#}"
    );
    Ok(())
}

#[tokio::test]
async fn release_refs_and_asset_integrity() {
    let t = Target("x86_64-unknown-linux-gnu");
    let tag = "v2.0.0-rc.1";
    let mut data = routes(
        tag,
        Files::from([(t.package_name().unwrap().into(), b"asset".to_vec())]),
        false,
    );
    data.insert(
        format!("{API}/git/ref/tags/{tag}"),
        serde_json::to_vec(&json!({
        "ref":format!("refs/tags/{tag}"),"object":{"type":"tag","sha":OTHER}}))
        .unwrap(),
    );
    data.insert(
        format!("{API}/git/tags/{OTHER}"),
        serde_json::to_vec(&json!({"object":{"type":"commit","sha":COMMIT}})).unwrap(),
    );
    let server = Server::new(data).await;
    let release = server.github.latest().await.unwrap();
    assert_eq!(release.tag, tag);
    assert_eq!(server.github.commit(&release).await.unwrap(), COMMIT);
    let sums = server.github.manifest(&release).await.unwrap();
    let (work, _) = install();
    server
        .github
        .archive(
            &release,
            &sums,
            t.package_name().unwrap(),
            &work.path().join("asset"),
        )
        .await
        .unwrap();

    let path = format!("{API}/releases?per_page=30&page=1");
    let data = routes(
        TAG,
        Files::from([(t.package_name().unwrap().into(), b"asset".to_vec())]),
        true,
    );
    let mut wrong_ref = data.clone();
    wrong_ref.insert(
        format!("{API}/git/ref/tags/{TAG}"),
        serde_json::to_vec(&json!({
        "ref":format!("refs/tags/{TAG}"),"object":{"type":"commit","sha":OTHER}}))
        .unwrap(),
    );
    let server = Server::new(wrong_ref).await;
    let release = server.github.latest().await.unwrap();
    assert!(server.github.commit(&release).await.is_err());

    for which in [
        "manifest",
        "GitHub archive digest",
        "download bytes",
        "duplicate filename",
        "missing archive",
    ] {
        let mut bad = data.clone();
        let mut list: Value = serde_json::from_slice(&bad[&path]).unwrap();
        let entries = list[2]["assets"].as_array_mut().unwrap();
        let entry = entries
            .iter_mut()
            .find(|a| a["name"] == t.package_name().unwrap())
            .unwrap();
        match which {
            "manifest" => {
                bad.get_mut(&format!("{DOWNLOAD}/{TAG}/SHA256SUMS"))
                    .unwrap()[0] ^= 1;
            }
            "GitHub archive digest" => {
                entry["digest"] = json!(format!("sha256:{}", "0".repeat(64)));
            }
            "download bytes" => {
                bad.get_mut(&format!("{DOWNLOAD}/{TAG}/{}", t.package_name().unwrap()))
                    .unwrap()[0] ^= 1;
            }
            "duplicate filename" => {
                let duplicate = entry.clone();
                entries.push(duplicate);
            }
            "missing archive" => {
                entries.retain(|a| a["name"] != t.package_name().unwrap());
            }
            _ => unreachable!(),
        }
        bad.insert(path.clone(), serde_json::to_vec(&list).unwrap());
        let server = Server::new(bad).await;
        let release = server.github.latest().await.unwrap();
        let result = server.github.manifest(&release).await;
        if which == "manifest" {
            assert!(result.is_err());
            continue;
        }
        assert!(
            server
                .github
                .archive(
                    &release,
                    &result.unwrap(),
                    t.package_name().unwrap(),
                    &work.path().join(which)
                )
                .await
                .is_err(),
            "{which}"
        );
    }
}

#[tokio::test]
async fn mismatched_release_or_preflight_never_publishes() {
    let t = Target("x86_64-unknown-linux-gnu");
    let (_work, base) = install();
    for problem in [
        "commit",
        "target",
        "binary",
        "missing file",
        "empty remote commit",
        "legacy commit",
        "release with only the old app contents",
        "release with only the old worker contents",
    ] {
        let mut core = files(t, false);
        let mut legacy = files(t, true);
        match problem {
            "commit" => {
                core.insert("RELEASE-INFO.json".into(), info(t, false, OTHER));
            }
            "target" => {
                core.insert(
                    "RELEASE-INFO.json".into(),
                    info(Target("different"), false, COMMIT),
                );
            }
            "binary" => {}
            "missing file" => {
                core.remove("utils/install.sh");
            }
            "empty remote commit" => {
                core.insert("RELEASE-INFO.json".into(), info(t, false, ""));
            }
            "release with only the old app contents" => legacy.clear(),
            "release with only the old worker contents" => core.clear(),
            "legacy commit" => {
                legacy.insert("legacy/RELEASE-INFO.json".into(), info(t, true, OTHER));
            }
            _ => unreachable!(),
        }
        core.extend(legacy);
        let extras = Files::from([(t.package_name().unwrap().into(), packed(&core))]);
        let server = Server::new(routes(TAG, extras, true)).await;
        let error = prepare_from(&server.github, &base, &base, t, false)
            .await
            .unwrap_err();
        let detail = format!("{error:#}");
        if problem.starts_with("release with only") || problem == "missing file" {
            assert!(
                detail.contains("missing release file"),
                "{problem}: {detail}"
            );
        } else if problem == "legacy commit" {
            assert!(
                detail.contains("worker metadata does not match"),
                "{detail}"
            );
        }
        assert_eq!(
            stdfs::read_dir(base.join(".rustmaid-updates/versions"))
                .unwrap()
                .count(),
            0,
            "{problem}"
        );
    }
}

fn single(name: &[u8], kind: EntryType, declared: u64) -> Vec<u8> {
    let mut tar = Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
    let mut h = Header::new_gnu();
    h.as_old_mut().name[..name.len()].copy_from_slice(name);
    h.set_size(declared);
    h.set_mode(0o755);
    h.set_entry_type(kind);
    h.set_cksum();
    tar.append(&h, io::empty()).unwrap();
    tar.into_inner().unwrap().finish().unwrap()
}

#[test]
fn extraction_rejects_nonrelease_paths_types_and_size() {
    let t = Target::host().unwrap();
    let (work, base) = install();
    let binary = t.binary(false).as_bytes();
    let mut fixtures = vec![
        single(binary, EntryType::Symlink, 0),
        single(binary, EntryType::Link, 0),
        single(binary, EntryType::Char, 0),
        single(binary, EntryType::Block, 0),
        single(binary, EntryType::Fifo, 0),
        single(binary, EntryType::Regular, 1 << 32),
        single(b"././@LongLink", EntryType::GNULongName, 8192),
    ];
    for raw in [
        "../outside",
        "bin/../../outside",
        "/absolute",
        "data/account.session",
        "plugins/demo",
        "examples/ping/plugin.wasm",
        "C:/dir/file",
        "bin\\other",
        "utils/install.sh:stream",
        "legacy/wheels/NUL.txt-1-py3-none-any.whl",
    ] {
        fixtures.push(single(raw.as_bytes(), EntryType::Regular, 1));
    }
    let archive = work.path().join("fixture.tar.gz");
    for fixture in fixtures {
        stdfs::write(&archive, fixture).unwrap();
        assert!(archive::extract(&archive, &base, t, &mut Inventory::default()).is_err());
    }
    assert_eq!(stdfs::read_dir(base).unwrap().count(), 0);
}

#[test]
fn verifies_legacy_lock_wheel_hashes_and_abi() {
    let t = Target::host().unwrap();
    let (work, base) = install();
    let old = base.join("old");
    let new = base.join("new");
    fs::private_dir(&old).unwrap();
    fs::private_dir(&new).unwrap();
    let mut legacy = files(t, true);
    let wheel = "legacy/wheels/telethon-1.0-py3-none-any.whl";
    let data = legacy.remove(wheel).unwrap();
    let long_name = format!(
        "legacy/wheels/telethon-1.0-py3-none-{}.whl",
        std::iter::repeat_n("any", 25).collect::<Vec<_>>().join(".")
    );
    legacy.insert(long_name, data);
    let archive = work.path().join("legacy.tar.gz");
    legacy.extend(files(t, false));
    stdfs::write(&archive, packed(&legacy)).unwrap();
    let mut inv = Inventory::default();
    archive::extract(&archive, &new, t, &mut inv).unwrap();
    fs::private_dir(&old.join("legacy")).unwrap();
    stdfs::write(
        old.join("legacy/requirements.txt"),
        "different old wheel lock",
    )
    .unwrap();
    probe::legacy(&new, &inv, t).unwrap();
    let abi = new.join("legacy/PYTHON-ABI.txt");
    stdfs::write(&abi, "cpython-39 win32").unwrap();
    assert!(probe::legacy(&new, &inv, t).is_err());
    stdfs::write(abi, t.abi()).unwrap();
    inv.files
        .get_mut("legacy/wheels/pyrogram-1.0-py3-none-any.whl")
        .unwrap()
        .hash = "0".repeat(64);
    assert!(probe::legacy(&new, &inv, t).is_err());
}

#[test]
fn installed_metadata_preserves_verified_pep440_post_release_spelling() -> Result<()> {
    let t = Target::host()?;
    let (work, base) = install();
    // The audited amis-python wheel has this filename and this exact Version header.
    let doc = "Metadata-Version: 2.1\nName: amis-python\nVersion: 1.0.8post4\n";
    let wheel = wheel_zip("amis_python", "1.0.8.post4", doc.as_bytes());
    let mut legacy = files(t, true);
    legacy
        .get_mut("legacy/requirements.txt")
        .unwrap()
        .extend_from_slice(
            format!("amis_python==1.0.8.post4 --hash=sha256:{}\n", sha(&wheel)).as_bytes(),
        );
    legacy.insert(
        "legacy/wheels/amis_python-1.0.8.post4-py3-none-any.whl".into(),
        wheel,
    );
    let archive = work.path().join("legacy.tar.gz");
    legacy.extend(files(t, false));
    stdfs::write(&archive, packed(&legacy))?;
    let mut inventory = Inventory::default();
    archive::extract(&archive, &base, t, &mut inventory)?;
    let expected = probe::legacy(&base, &inventory, t)?;
    let site = base.join("site-packages");
    fs::private_dir(&site)?;
    for (name, bytes) in &legacy {
        if name.starts_with("legacy/wheels/") {
            zip::ZipArchive::new(io::Cursor::new(bytes))?.extract(&site)?;
        }
    }
    probe::verify_installed_metadata(&site, &expected)?;
    let installed = site.join("amis_python-1.0.8.post4.dist-info/METADATA");
    for altered in [
        doc.replace("1.0.8post4", "99.0"),
        doc.replace("amis-python", "different-package"),
    ] {
        stdfs::write(&installed, altered)?;
        let err = probe::verify_installed_metadata(&site, &expected).unwrap_err();
        assert!(err.to_string().contains("METADATA differs"), "{err:#}");
    }
    Ok(())
}

#[test]
fn windows_linux_architecture_and_wheel_selection() {
    for (triple, python, platform) in [
        (
            "x86_64-unknown-linux-gnu",
            "310",
            "manylinux2014_x86_64.manylinux_2_17_x86_64",
        ),
        ("aarch64-unknown-linux-gnu", "310", "manylinux_2_28_aarch64"),
        ("x86_64-pc-windows-msvc", "313", "win_amd64"),
        ("aarch64-pc-windows-msvc", "313", "win_arm64"),
    ] {
        let target = Target(triple);
        match triple {
            "x86_64-unknown-linux-gnu" => assert_eq!(
                target.package_name().unwrap(),
                "rustmaid-linux-amd64.tar.gz"
            ),
            "aarch64-unknown-linux-gnu" => assert_eq!(
                target.package_name().unwrap(),
                "rustmaid-linux-arm64.tar.gz"
            ),
            _ => assert!(target.package_name().is_err()),
        }
        assert!(target.supports_wheel(&format!("pkg-1-cp{python}-cp{python}-{platform}.whl")));
        assert!(target.supports_wheel("pkg-1-py2.py3-none-any.whl"));
        assert!(!target.supports_wheel(&format!("pkg-1-cp39-cp39-{platform}.whl")));
        assert!(!target.supports_wheel(&format!("pkg-1-cp{python}-cp{python}-win32.whl")));
    }
}

#[test]
fn publish_cannot_replace_even_an_empty_directory() {
    let (_temp, base) = install();
    let from = base.join("from");
    let to = base.join("to");
    fs::private_dir(&from).unwrap();
    fs::private_dir(&to).unwrap();
    assert!(publish(&from, &to).is_err());
    assert!(from.is_dir() && to.is_dir());
}

#[cfg(any(target_os = "linux", windows))]
#[test]
fn concurrent_publication_selects_one_whole_verified_tree() -> Result<()> {
    let (_tmp, root) = install();
    let slot = root.join(COMMIT);
    let first = root.join("first");
    let second = root.join("second");
    for (path, marker) in [(&first, b'A'), (&second, b'B')] {
        fs::private_dir(path)?;
        stdfs::write(path.join("app"), [marker])?;
        stdfs::write(path.join("worker"), [marker])?;
    }
    let barrier = std::sync::Barrier::new(2);
    let race = |path: &Path| {
        barrier.wait();
        publish(path, &slot).is_ok()
    };
    let (a, b) = std::thread::scope(|threads| {
        let a = threads.spawn(|| race(&first));
        (race(&second), a.join().unwrap())
    });
    assert_ne!(a, b);
    assert_eq!(
        stdfs::read(slot.join("app"))?,
        stdfs::read(slot.join("worker"))?
    );
    assert_ne!(first.exists(), second.exists());
    Ok(())
}

#[cfg(unix)]
#[test]
fn untrusted_parent_links_and_cached_hardlinks_are_rejected() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let (work, base) = install();
    let bin = base.join("bin");
    fs::private_dir(&bin).unwrap();
    stdfs::write(bin.join("rustmaid"), "fixture").unwrap();
    assert!(fs::roots_from_exe(&bin.join("rustmaid"), Target::host().unwrap()).is_ok());
    stdfs::set_permissions(&bin, stdfs::Permissions::from_mode(0o777)).unwrap();
    assert!(fs::roots_from_exe(&bin.join("rustmaid"), Target::host().unwrap()).is_err());
    stdfs::set_permissions(&bin, stdfs::Permissions::from_mode(0o700)).unwrap();
    stdfs::hard_link(bin.join("rustmaid"), work.path().join("alias")).unwrap();
    assert!(fs::check_node(&bin.join("rustmaid"), false).is_err());
    symlink(work.path(), base.join(".rustmaid-updates")).unwrap();
    assert!(fs::store(&base, "versions").is_err());
}

#[tokio::test]
async fn public_entrypoint_refuses_instance_as_install_root() {
    let (_tmp, base) = install();
    assert!(prepare(&base, &base, false, false).await.is_err());
    assert!(!base.join(".rustmaid-updates").exists());
}

#[test]
fn bad_staging_parent_and_external_worker_fail_closed() {
    let (work, base) = install();
    stdfs::write(base.join(".rustmaid-updates"), "occupied").unwrap();
    assert!(fs::store(&base, "versions").is_err());
    let target = Target::host().unwrap();
    assert!(fs::check_worker_override(&base, true, target, None).is_err());
    fs::private_dir(&base.join("bin")).unwrap();
    let paired = base.join(target.binary(true));
    stdfs::write(&paired, b"paired worker fixture").unwrap();
    assert!(fs::check_worker_override(&base, true, target, Some(&paired)).is_ok());
    assert!(fs::check_worker_override(&base, true, target, Some(work.path())).is_err());
}

async fn packaged_server(
    t: Target,
    tag: &str,
    commit: &str,
    core: &mut Files,
    legacy: &mut Files,
) -> Server {
    core.insert("RELEASE-INFO.json".into(), info(t, false, commit));
    legacy.insert("legacy/RELEASE-INFO.json".into(), info(t, true, commit));
    let mut unified = core.clone();
    unified.extend(legacy.clone());
    let assets = Files::from([(t.package_name().unwrap().into(), packed(&unified))]);
    let mut responses = routes(tag, assets, true);
    responses.insert(
        format!("{API}/git/ref/tags/{tag}"),
        serde_json::to_vec(
            &json!({"ref":format!("refs/tags/{tag}"),"object":{"type":"commit","sha":commit}}),
        )
        .unwrap(),
    );
    for previous in [COMMIT, OTHER].into_iter().filter(|p| *p != commit) {
        responses.insert(
            format!("{API}/compare/{previous}...{commit}?per_page=1&page=1"),
            serde_json::to_vec(&json!({"status":"ahead","ahead_by":1,"behind_by":0,
                "base_commit":{"sha":previous},"merge_base_commit":{"sha":previous}}))
            .unwrap(),
        );
    }
    Server::new(responses).await
}

// Independent CPython reader for PEP 552 source hashes. No SDK imports,
// marshalled payload execution or pip/site startup are needed to check them.
fn verify_sdk_bytecode(site: &Path) -> Result<PathBuf> {
    let python = std::env::var_os("PYO3_PYTHON")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("VIRTUAL_ENV").map(|root| {
                PathBuf::from(root).join(if cfg!(windows) {
                    "Scripts/python.exe"
                } else {
                    "bin/python"
                })
            })
        })
        .or_else(|| {
            std::env::var_os("PYTHONHOME").map(|root| {
                PathBuf::from(root).join(if cfg!(windows) {
                    "python.exe"
                } else {
                    "bin/python3.10"
                })
            })
        })
        .unwrap_or_else(|| {
            PathBuf::from(if cfg!(windows) {
                "python.exe"
            } else {
                "python3.10"
            })
        });
    let output = std::process::Command::new(python)
        .args([
            "-I",
            "-S",
            "-B",
            "-c",
            r#"
import importlib.util, pathlib, struct, sys
root = pathlib.Path(sys.argv[1])
for project in ('pyrogram', 'telethon'):
    sources = sorted((root / project).rglob('*.py'))
    assert sources, project
    expected = {pathlib.Path(importlib.util.cache_from_source(str(p))) for p in sources}
    actual = set((root / project).rglob('*.pyc'))
    assert actual == expected, (project, len(actual), len(expected))
    for source in sources:
        cache = pathlib.Path(importlib.util.cache_from_source(str(source)))
        data = cache.read_bytes()
        assert len(data) > 16 and data[:4] == importlib.util.MAGIC_NUMBER, cache
        assert struct.unpack('<I', data[4:8])[0] == 3, cache
        assert data[8:16] == importlib.util.source_hash(source.read_bytes()), cache
print(next((root / 'pyrogram').rglob('*.pyc')))
"#,
        ])
        .arg(site)
        .output()?;
    ensure!(
        output.status.success(),
        "check packaged bytecode: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(PathBuf::from(std::str::from_utf8(&output.stdout)?.trim()))
}

/// Exercise the production extractor on the *actual* release tarball, not
/// just the fixtures that repack selected members for update failure injection.
#[test]
#[ignore = "requires the unified archive produced by utils/package.sh"]
fn emitted_unified_release_is_accepted_by_updater() -> Result<()> {
    let archive = PathBuf::from(
        std::env::var_os("RUSTMAID_TEST_RELEASE_ARCHIVE")
            .context("set RUSTMAID_TEST_RELEASE_ARCHIVE to the newly packaged archive")?,
    );
    let target = Target::host()?;
    assert_eq!(
        archive.file_name().and_then(|n| n.to_str()),
        Some(target.package_name()?),
    );
    let (_work, root) = install();
    let mut inventory = Inventory::default();
    archive::extract(&archive, &root, target, &mut inventory)?;
    inventory.verify(&root, true)?;
    let app = Info::read(&root, target, false)?;
    let worker = Info::read(&root, target, true)?;
    ensure!(
        app.commit == worker.commit && app.version == worker.version,
        "different RustMaid and Python worker identities",
    );
    // CI verifies the same identity used by prepare_from(). Dirty source
    // previews intentionally have no Git identity and cannot be published.
    if let Some(expected) = std::env::var_os("RUSTMAID_TEST_EXPECTED_COMMIT") {
        ensure!(
            release::hex(&app.commit, 40) && expected.to_str() == Some(&app.commit),
            "release does not match the expected commit",
        );
    } else if app.commit.is_empty() {
        eprintln!("Checking local source preview; not an updatable published release.");
    }
    probe::legacy(&root, &inventory, target)?;
    Ok(())
}

/// Offline integration with actual host binaries and the matching wheelhouse.
/// These inputs exist only in the test executable, never in the update API.
#[tokio::test]
#[ignore = "requires RUSTMAID_TEST_RELEASE_BIN, RUSTMAID_TEST_RELEASE_WHEELS and their CPython environment"]
async fn real_packaged_legacy_release() -> Result<()> {
    let target = Target::host()?;
    let bin = PathBuf::from(std::env::var_os("RUSTMAID_TEST_RELEASE_BIN")
        .context("set RUSTMAID_TEST_RELEASE_BIN to the directory with rustmaid and the matching overlay-aware worker")?);
    let wheelhouse = PathBuf::from(std::env::var_os("RUSTMAID_TEST_RELEASE_WHEELS")
        .context("set RUSTMAID_TEST_RELEASE_WHEELS to the released wheelhouse for this target and CPython ABI")?);
    let mut core = files(target, false);
    let mut legacy = files(target, true);
    for (is_legacy, files) in [(false, &mut core), (true, &mut legacy)] {
        let name = target.binary(is_legacy);
        let path = bin.join(name.strip_prefix("bin/").unwrap());
        files.insert(name.into(), stdfs::read(path).unwrap());
    }
    legacy.retain(|name, _| !name.starts_with("legacy/wheels/"));
    let mut lock = String::new();
    let mut companion = None;
    for entry in stdfs::read_dir(wheelhouse).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().into_string().unwrap();
        let Some((package, version)) = archive::wheel(&name) else {
            continue;
        };
        let bytes = stdfs::read(entry.path()).unwrap();
        let pin = format!("{package}=={version} --hash=sha256:{}\n", sha(&bytes));
        let path = format!("legacy/wheels/{name}");
        if package == "rustmaid_sdk_bytecode" || package == "rustmaid-sdk-bytecode" {
            ensure!(
                companion.replace((path, bytes, pin)).is_none(),
                "duplicate bytecode companion"
            );
        } else {
            lock.push_str(&pin);
            legacy.insert(path, bytes);
        }
    }
    let (_work, base) = install();
    // Production derives a canonical root from current_exe (verbatim disk path on Windows).
    let base = base.canonicalize()?;
    fs::private_dir(&base.join("legacy")).unwrap();
    stdfs::write(
        base.join("legacy/requirements.txt"),
        "original lock with different pins and wheel hashes",
    )
    .unwrap();
    stdfs::write(base.join("legacy/PYTHON-ABI.txt"), target.abi()).unwrap();
    legacy.insert("legacy/requirements.txt".into(), lock.into_bytes());
    let server = packaged_server(target, TAG, COMMIT, &mut core, &mut legacy).await;
    let result = prepare_from(&server.github, &base, &base, target, false)
        .await
        .unwrap();
    let Prepared::Ready { directory, .. } = result else {
        panic!("expected a prepared release");
    };
    assert!(directory.join(target.binary(true)).is_file());
    let layer = base.join(".rustmaid-updates/python").join(COMMIT);
    let receipt = stdfs::read(layer.join("layer.json")).unwrap();
    assert!(layer.join("site-packages/pyrogram").is_dir());
    assert!(layer.join("site-packages/telethon").is_dir());
    if companion.is_some() {
        for module in ["pyrogram", "telethon"] {
            assert!(
                !layer
                    .join("site-packages")
                    .join(module)
                    .join("__pycache__")
                    .exists(),
                "old managed release gained unexpected bytecode"
            );
        }
    }
    let worker = directory.join(target.binary(true));
    assert_eq!(
        legacy_site_packages(&worker, target.abi())?,
        Some(layer.join("site-packages"))
    );
    assert!(legacy_site_packages(&base.join(target.binary(true)), target.abi())?.is_none());
    let receipt_time = stdfs::metadata(layer.join("layer.json"))?.modified()?;
    assert_eq!(
        prepare_from(&server.github, &base, &directory, target, true).await?,
        Prepared::Ready {
            tag: TAG.into(),
            commit: COMMIT.into(),
            directory: directory.clone()
        },
    );
    assert_eq!(
        stdfs::metadata(layer.join("layer.json"))?.modified()?,
        receipt_time
    );
    drop(server);
    assert_eq!(
        stdfs::read_to_string(base.join("legacy/requirements.txt")).unwrap(),
        "original lock with different pins and wheel hashes"
    );

    // A repack of the same SDK version has a different wheel SHA-256. Both
    // releases remain selectable with their own verified lock and site tree.
    let (name, wheel) = legacy
        .iter_mut()
        .find(|(name, _)| name.starts_with("legacy/wheels/pyrogram-"))
        .context("missing packaged Pyrogram wheel")?;
    let sdk_path = name.clone();
    let old_hash = sha(wheel);
    let mut zip = zip::ZipWriter::new_append(io::Cursor::new(std::mem::take(wheel)))
        .with_context(|| format!("repack fixture {name}"))?;
    zip.set_comment("second offline release")?;
    *wheel = zip.finish()?.into_inner();
    let new_hash = sha(wheel);
    assert_ne!(old_hash, new_hash);
    let lock = legacy.get_mut("legacy/requirements.txt").unwrap();
    *lock = std::str::from_utf8(lock)?
        .replace(&old_hash, &new_hash)
        .into_bytes();
    let has_companion = companion.is_some();
    if let Some((path, bytes, pin)) = companion {
        legacy.insert(path, bytes);
        legacy
            .get_mut("legacy/requirements.txt")
            .unwrap()
            .extend_from_slice(pin.as_bytes());
    }
    let next_server = packaged_server(target, "v2", OTHER, &mut core, &mut legacy).await;
    let Prepared::Ready {
        directory: next, ..
    } = prepare_from(&next_server.github, &base, &directory, target, false).await?
    else {
        anyhow::bail!("expected to prepare the next managed release");
    };
    let next_site = base
        .join(".rustmaid-updates/python")
        .join(OTHER)
        .join("site-packages");
    assert_eq!(
        legacy_site_packages(&next.join(target.binary(true)), target.abi())?,
        Some(next_site.clone())
    );
    let cache = if has_companion {
        let cache = verify_sdk_bytecode(&next_site)?;
        let receipt_path = next_site.parent().unwrap().join("layer.json");
        let second_receipt = stdfs::read(&receipt_path)?;
        let second_time = stdfs::metadata(&receipt_path)?.modified()?;
        assert_eq!(
            prepare_from(&next_server.github, &base, &next, target, true).await?,
            Prepared::Ready {
                tag: "v2".into(),
                commit: OTHER.into(),
                directory: next.clone()
            }
        );
        assert_eq!(stdfs::read(&receipt_path)?, second_receipt);
        assert_eq!(stdfs::metadata(&receipt_path)?.modified()?, second_time);
        Some(cache)
    } else {
        None
    };
    assert_eq!(stdfs::read(layer.join("layer.json"))?, receipt);
    assert_eq!(
        legacy_site_packages(&worker, target.abi())?,
        Some(layer.join("site-packages"))
    );
    drop(next_server);

    // The old release remains selectable after activating the new revision;
    // bytecode tampering is covered by the existing complete receipt.
    if let Some(cache) = cache {
        let genuine = stdfs::read(&cache)?;
        let mut changed = genuine.clone();
        *changed.last_mut().unwrap() ^= 1;
        stdfs::write(&cache, changed)?;
        assert!(legacy_site_packages(&next.join(target.binary(true)), target.abi()).is_err());
        assert!(legacy_site_packages(&worker, target.abi())?.is_some());
        stdfs::write(&cache, genuine)?;
        assert!(legacy_site_packages(&next.join(target.binary(true)), target.abi())?.is_some());
    }
    // Publish a real wheel under a false version with a matching filename, pin
    // and archive hash. pip must reject its incompatible internal Version.
    let sdk_version = archive::wheel(sdk_path.rsplit('/').next().unwrap())
        .unwrap()
        .1;
    let misleading = sdk_path.replacen(&format!("-{sdk_version}-"), "-999.0-", 1);
    let bytes = legacy.remove(&sdk_path).unwrap();
    legacy.insert(misleading, bytes);
    let lock = legacy.get_mut("legacy/requirements.txt").unwrap();
    *lock = std::str::from_utf8(lock)?
        .replace(&format!("pyrogram=={sdk_version} "), "pyrogram==999.0 ")
        .into_bytes();
    legacy.insert(target.binary(true).into(), b"must not execute".to_vec());
    let broken_commit = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let bad_server = packaged_server(
        target,
        "v9",
        broken_commit,
        &mut files(target, false),
        &mut legacy,
    )
    .await;
    let err = prepare_from(&bad_server.github, &base, &next, target, false)
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("offline install"), "{err:#}");
    assert_eq!(stdfs::read(layer.join("layer.json")).unwrap(), receipt);
    assert!(!base
        .join(".rustmaid-updates/python")
        .join(broken_commit)
        .exists());
    assert!(!base
        .join(".rustmaid-updates/versions")
        .join(broken_commit)
        .exists());
    assert!(!directory.join("data").exists());
    assert!(!directory.join("plugins").exists());

    // A rollback or worker launch checks the selected commit's tree again.
    stdfs::write(layer.join("site-packages/pyrogram/__init__.py"), b"changed")?;
    assert!(legacy_site_packages(&worker, target.abi()).is_err());
    assert!(legacy_site_packages(&next.join(target.binary(true)), target.abi())?.is_some());
    Ok(())
}

#[cfg(windows)]
#[test]
fn writable_windows_dacl_and_hardlink_are_rejected() {
    use pagermaid_backup::legacy::windows_security::{create_directory, Local};

    let (_temp, base) = install();
    fs::check_node(&base, true).unwrap();
    let shared = base.join("shared");
    let writable_by_everyone = Local::descriptor("D:P(A;OICI;FA;;;WD)").unwrap();
    create_directory(&shared, &writable_by_everyone).unwrap();
    assert!(fs::check_node(&shared, true).is_err());
    let file = base.join("member");
    stdfs::write(&file, "fixture").unwrap();
    stdfs::hard_link(&file, base.join("alias")).unwrap();
    assert!(fs::check_node(&file, false).is_err());
}
