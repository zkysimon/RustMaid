use std::{
    collections::BTreeMap,
    fs as stdfs, io,
    process::Command,
    sync::{Arc, OnceLock},
};

use flate2::{write::GzEncoder, Compression};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tar::{Builder, EntryType, Header};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use super::*;

const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
const OTHER: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const TAG: &str = "build-0123456789ab";
const VERSION: &str = env!("CARGO_PKG_VERSION");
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

fn program() -> &'static [u8] {
    static EXE: OnceLock<Vec<u8>> = OnceLock::new();
    EXE.get_or_init(|| {
        // A real, tiny native executable exercises the same process boundary
        // on MSVC and Linux with no cross-platform shell or external release.
        let work = tempfile::tempdir().unwrap();
        let source = work.path().join("fixture.rs");
        stdfs::write(
            &source,
            r#"fn main() {
            assert_eq!(std::env::args().skip(1).collect::<Vec<_>>(), ["--version"]);
            assert!(std::env::var_os("PAGERMAID_ROOT").is_none());
            assert!(std::env::var_os("GITHUB_TOKEN").is_none());
            println!("rustmaid {}", env!("RUSTMAID_FIXTURE_VERSION"));
        }"#,
        )
        .unwrap();
        let out = work
            .path()
            .join(format!("fixture{}", std::env::consts::EXE_SUFFIX));
        let compiler = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
        let built = Command::new(compiler)
            .env("RUSTMAID_FIXTURE_VERSION", VERSION)
            .arg(&source)
            .args(["--edition=2021", "-C", "opt-level=s", "-C", "debuginfo=0"])
            .arg("-o")
            .arg(&out)
            .status()
            .unwrap();
        assert!(built.success());
        stdfs::read(out).unwrap()
    })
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
            "examples/ping/plugin.toml",
            "examples/ping/plugin.wasm",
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
        {"tag_name":tag,"draft":false,"prerelease":true,"target_commitish":"main","assets":list}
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
async fn prepare_reuse_force_and_recheck_all_cached_bytes() {
    let t = Target::host().unwrap();
    let mut core = files(t, false);
    core.insert(t.binary(false).into(), program().to_vec());
    let server = Server::new(routes(
        TAG,
        Files::from([(t.core_name(), packed(&core))]),
        true,
    ))
    .await;
    let (_tmp, base) = install();
    stdfs::create_dir(base.join("data")).unwrap();
    stdfs::write(base.join("data/account.session"), b"untouched").unwrap();
    let a = prepare_from(&server.github, &base, &base, t, false, false);
    let b = prepare_from(&server.github, &base, &base, t, false, false);
    let (a, b) = tokio::join!(a, b);
    let directory = base.join(".rustmaid-updates/versions").join(COMMIT);
    let ready = Prepared::Ready {
        tag: TAG.into(),
        commit: COMMIT.into(),
        directory: directory.clone(),
    };
    assert_eq!(a.unwrap(), ready);
    assert_eq!(b.unwrap(), ready);
    assert_eq!(
        prepare_from(&server.github, &base, &directory, t, false, false)
            .await
            .unwrap(),
        Prepared::Current { tag: TAG.into() }
    );
    assert_eq!(
        prepare_from(&server.github, &base, &directory, t, false, true)
            .await
            .unwrap(),
        ready
    );
    let member = directory.join("utils/docker.md");
    let original = stdfs::read(&member).unwrap();
    stdfs::write(&member, vec![b'X'; original.len()]).unwrap();
    let mut identity_only = routes(TAG, Files::new(), true);
    identity_only.retain(|path, _| path.starts_with(API));
    let offline_assets = Server::new(identity_only).await;
    assert_eq!(
        prepare_from(&offline_assets.github, &base, &directory, t, false, false)
            .await
            .unwrap(),
        Prepared::Current { tag: TAG.into() }
    );
    assert!(format!(
        "{:#}",
        prepare_from(&server.github, &base, &directory, t, false, true)
            .await
            .unwrap_err()
    )
    .contains("SHA-256 mismatch"));
    assert!(prepare_from(&server.github, &base, &base, t, false, true)
        .await
        .is_err());
    stdfs::write(&member, original).unwrap();
    stdfs::create_dir(directory.join("plugins")).unwrap();
    assert!(prepare_from(&server.github, &base, &base, t, false, true)
        .await
        .is_err());
    assert_eq!(
        stdfs::read(base.join("data/account.session")).unwrap(),
        b"untouched"
    );
    assert_eq!(
        stdfs::read_dir(directory.parent().unwrap())
            .unwrap()
            .count(),
        1
    );
}

#[tokio::test]
async fn release_refs_and_asset_integrity() {
    let t = Target::host().unwrap();
    let tag = "v2.0.0-rc.1";
    let mut data = routes(
        tag,
        Files::from([(t.core_name(), b"asset".to_vec())]),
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
        .archive(&release, &sums, &t.core_name(), &work.path().join("asset"))
        .await
        .unwrap();

    let path = format!("{API}/releases?per_page=30&page=1");
    let data = routes(TAG, Files::from([(t.core_name(), b"asset".to_vec())]), true);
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
            .find(|a| a["name"] == t.core_name())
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
                bad.get_mut(&format!("{DOWNLOAD}/{TAG}/{}", t.core_name()))
                    .unwrap()[0] ^= 1;
            }
            "duplicate filename" => {
                let duplicate = entry.clone();
                entries.push(duplicate);
            }
            "missing archive" => {
                entries.retain(|a| a["name"] != t.core_name());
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
                    &t.core_name(),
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
    let t = Target::host().unwrap();
    let (_work, base) = install();
    for problem in [
        "commit",
        "target",
        "binary",
        "missing file",
        "empty remote commit",
        "legacy commit",
    ] {
        let mut core = files(t, false);
        let mut extras = Files::new();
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
                core.remove("examples/ping/plugin.wasm");
            }
            "empty remote commit" => {
                core.insert("RELEASE-INFO.json".into(), info(t, false, ""));
            }
            "legacy commit" => {
                let mut legacy = files(t, true);
                legacy.insert("legacy/RELEASE-INFO.json".into(), info(t, true, OTHER));
                extras.insert(t.legacy_name(), packed(&legacy));
            }
            _ => unreachable!(),
        }
        extras.insert(t.core_name(), packed(&core));
        let server = Server::new(routes(TAG, extras, true)).await;
        assert!(
            prepare_from(
                &server.github,
                &base,
                &base,
                t,
                problem == "legacy commit",
                false
            )
            .await
            .is_err(),
            "{problem}"
        );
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
        assert!(archive::extract(&archive, &base, false, t, &mut Inventory::default()).is_err());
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
    stdfs::write(&archive, packed(&legacy)).unwrap();
    let mut inv = Inventory::default();
    archive::extract(&archive, &new, true, t, &mut inv).unwrap();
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
    stdfs::write(&archive, packed(&legacy))?;
    let mut inventory = Inventory::default();
    archive::extract(&archive, &base, true, t, &mut inventory)?;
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
        assert_eq!(target.core_name(), format!("rustmaid-core-{triple}.tar.gz"));
        assert_eq!(
            target.legacy_name(),
            format!("rustmaid-legacy-{triple}-py3.{}.tar.gz", &python[1..])
        );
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
    assert!(
        fs::check_worker_override(&base, true, Target::host().unwrap(), Some(work.path())).is_err()
    );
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
    let assets = Files::from([
        (t.core_name(), packed(core)),
        (t.legacy_name(), packed(legacy)),
    ]);
    let mut responses = routes(tag, assets, true);
    responses.insert(
        format!("{API}/git/ref/tags/{tag}"),
        serde_json::to_vec(
            &json!({"ref":format!("refs/tags/{tag}"),"object":{"type":"commit","sha":commit}}),
        )
        .unwrap(),
    );
    Server::new(responses).await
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
    for entry in stdfs::read_dir(wheelhouse).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().into_string().unwrap();
        let Some((package, version)) = archive::wheel(&name) else {
            continue;
        };
        let bytes = stdfs::read(entry.path()).unwrap();
        lock.push_str(&format!(
            "{package}=={version} --hash=sha256:{}\n",
            sha(&bytes)
        ));
        legacy.insert(format!("legacy/wheels/{name}"), bytes);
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
    let result = prepare_from(&server.github, &base, &base, target, true, false)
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
    let worker = directory.join(target.binary(true));
    assert_eq!(
        legacy_site_packages(&worker, target.abi())?,
        Some(layer.join("site-packages"))
    );
    assert!(legacy_site_packages(&base.join(target.binary(true)), target.abi())?.is_none());
    let receipt_time = stdfs::metadata(layer.join("layer.json"))?.modified()?;
    assert_eq!(
        prepare_from(&server.github, &base, &directory, target, true, true).await?,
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
    let next_server = packaged_server(target, "v2", OTHER, &mut core, &mut legacy).await;
    let Prepared::Ready {
        directory: next, ..
    } = prepare_from(&next_server.github, &base, &directory, target, true, false).await?
    else {
        anyhow::bail!("expected to prepare the next managed release");
    };
    let next_site = base
        .join(".rustmaid-updates/python")
        .join(OTHER)
        .join("site-packages");
    assert_eq!(
        legacy_site_packages(&next.join(target.binary(true)), target.abi())?,
        Some(next_site)
    );
    assert_eq!(stdfs::read(layer.join("layer.json"))?, receipt);
    assert_eq!(
        legacy_site_packages(&worker, target.abi())?,
        Some(layer.join("site-packages"))
    );
    drop(next_server);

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
    let err = prepare_from(&bad_server.github, &base, &next, target, true, false)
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
