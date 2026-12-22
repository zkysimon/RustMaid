use std::{
    net::{IpAddr, SocketAddr},
    path::Path,
};

use base64::{
    engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD},
    Engine,
};
use grammers_session::{types::PeerId, Session};
use libsql::Builder;

use crate::{
    import_legacy_sessions, legacy_session::string_session, session::open_session, Account,
    AccountConfig,
};

const DC2_ENDPOINT: &str = "149.154.167.51:443";
const GRAMMERS_DC1_ENDPOINT: &str = "149.154.175.53:443";

// All session fields in these tests are local fixtures. The sender pool is never
// asked to connect to any Telegram DC.
pub(super) fn pyro_string(tag: u8, width: usize, modern: bool) -> String {
    let mut fields = vec![2];
    if modern {
        fields.extend(12345_i32.to_be_bytes());
    }
    fields.push(0);
    fields.extend([tag; 256]);
    fields.extend_from_slice(&33_u64.to_be_bytes()[8 - width..]);
    fields.push(0);
    URL_SAFE_NO_PAD.encode(fields)
}

fn telethon_string(dc_id: u8, endpoint: &str) -> String {
    let endpoint: SocketAddr = endpoint.parse().unwrap();
    let mut fields = vec![dc_id];
    match endpoint.ip() {
        IpAddr::V4(ip) => fields.extend(ip.octets()),
        IpAddr::V6(ip) => fields.extend(ip.octets()),
    }
    fields.extend(endpoint.port().to_be_bytes());
    fields.extend([41; 256]);
    format!("1{}", URL_SAFE.encode(fields))
}

#[test]
fn imports_sdk_export_string_layouts_with_an_opaque_key() {
    for value in [
        pyro_string(17, 4, false),
        pyro_string(17, 8, false),
        pyro_string(17, 8, true),
    ] {
        let data = string_session(&value).unwrap();
        assert_eq!(data.home_dc, 2);
        assert!(data.dc_options[&2].auth_key == Some([17; 256]));
        assert!(data.peer_infos.contains_key(&PeerId::user(33).unwrap()));
    }
    for (dc_id, endpoint, expected) in [
        (2, DC2_ENDPOINT, DC2_ENDPOINT),
        (2, "149.154.167.51:80", "149.154.167.51:80"),
        (1, "149.154.175.50:443", GRAMMERS_DC1_ENDPOINT),
        (1, "149.154.175.60:443", GRAMMERS_DC1_ENDPOINT),
    ] {
        let data = string_session(&telethon_string(dc_id, endpoint)).unwrap();
        assert_eq!(data.home_dc, i32::from(dc_id));
        let dc = &data.dc_options[&data.home_dc];
        assert_eq!(dc.ipv4.to_string(), expected);
        assert!(dc.auth_key == Some([41; 256]));
    }
    assert!(string_session("invalid").is_err());
    assert!(string_session(&pyro_string(0, 8, true)).is_err());
}

async fn sqlite_fixture(path: &Path, pyro: bool, tag: u8, owner: i64) {
    sqlite_fixture_at(path, pyro, tag, owner, 2, DC2_ENDPOINT).await;
}

async fn sqlite_fixture_at(
    path: &Path,
    pyro: bool,
    tag: u8,
    owner: i64,
    dc_id: i32,
    endpoint: &str,
) {
    let endpoint: SocketAddr = endpoint.parse().unwrap();
    let address = endpoint.ip().to_string();
    let port = i64::from(endpoint.port());
    let db = Builder::new_local(path).build().await.unwrap();
    let conn = db.connect().unwrap();
    if pyro {
        conn.execute_batch("
            CREATE TABLE version(number INTEGER); INSERT INTO version VALUES(7);
            CREATE TABLE sessions(dc_id INTEGER, auth_key BLOB, user_id INTEGER, is_bot INTEGER,
                test_mode INTEGER, server_address TEXT, port INTEGER);
            CREATE TABLE peers(id INTEGER, access_hash INTEGER);
            INSERT INTO peers VALUES(-1000000000777, 888);
            CREATE TABLE update_state(id INTEGER, pts INTEGER, qts INTEGER, date INTEGER, seq INTEGER);
            INSERT INTO update_state VALUES(0, 22, 8, 1234, 5),(-1000000000777, 33, 0, 1234, 0);
        ").await.unwrap();
        conn.execute(
            "INSERT INTO sessions VALUES (?1, ?2, ?3, 0, 0, ?4, ?5)",
            libsql::params![dc_id, vec![tag; 256], owner, address, port],
        )
        .await
        .unwrap();
    } else {
        conn.execute_batch("
            CREATE TABLE version(version INTEGER); INSERT INTO version VALUES(8);
            CREATE TABLE sessions(dc_id INTEGER, server_address TEXT, port INTEGER, auth_key BLOB);
            CREATE TABLE entities(id INTEGER PRIMARY KEY, hash INTEGER);
            INSERT INTO entities VALUES(-1000000000777, 888);
            CREATE TABLE update_state(id INTEGER, pts INTEGER, qts INTEGER, date INTEGER, seq INTEGER);
            INSERT INTO update_state VALUES(0, 22, 8, 1234, 5),(777, 33, 0, 1234, 0);
        ").await.unwrap();
        conn.execute("INSERT INTO entities VALUES(0, ?1)", [owner])
            .await
            .unwrap();
        conn.execute(
            "INSERT INTO sessions VALUES(?1, ?2, ?3, ?4)",
            libsql::params![dc_id, address, port, vec![tag; 256]],
        )
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn sqlite_import_is_atomic_preserves_sources_and_restores_cursors_and_peers() {
    for (pyro, dc_id, endpoint, expected) in [
        (false, 2, DC2_ENDPOINT, DC2_ENDPOINT),
        (true, 2, DC2_ENDPOINT, DC2_ENDPOINT),
        (false, 1, "149.154.175.50:443", GRAMMERS_DC1_ENDPOINT),
        (false, 1, "149.154.175.60:443", GRAMMERS_DC1_ENDPOINT),
        (true, 1, "149.154.175.50:443", "149.154.175.50:443"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("pagermaid.session");
        let target = dir.path().join("native.session");
        sqlite_fixture_at(&source, pyro, 21, 33, dc_id, endpoint).await;
        let before = std::fs::read(&source).unwrap();
        assert!(open_session(&source).await.is_err());
        assert!(import_legacy_sessions(dir.path(), &target).await.unwrap());
        assert_eq!(std::fs::read(&source).unwrap(), before);
        assert!(!import_legacy_sessions(dir.path(), &target).await.unwrap());
        let native = open_session(&target).await.unwrap();
        assert_eq!(native.home_dc_id().unwrap(), dc_id);
        let dc = native.dc_option(dc_id).unwrap().unwrap();
        assert_eq!(dc.ipv4.to_string(), expected);
        assert!(dc.auth_key == Some([21; 256]));
        assert_eq!(
            native
                .peer(PeerId::self_user())
                .await
                .unwrap()
                .unwrap()
                .id(),
            PeerId::user(33).unwrap()
        );
        assert_eq!(
            native
                .peer_ref(PeerId::channel(777).unwrap())
                .await
                .unwrap()
                .unwrap()
                .auth
                .hash(),
            888
        );
        let cursor = native.updates_state().await.unwrap();
        assert_eq!(
            (cursor.pts, cursor.qts, cursor.date, cursor.seq),
            (22, 8, 1234, 5)
        );
        assert_eq!((cursor.channels[0].id, cursor.channels[0].pts), (777, 33));
    }
}

#[tokio::test]
async fn rejects_unrecognized_or_test_telethon_routes_without_creating_a_destination() {
    for (dc_id, endpoint) in [
        (2, "149.154.175.50:443"),
        (2, "149.154.175.60:443"),
        (1, "149.154.175.50:80"),
        (1, "149.154.175.60:8443"),
        (1, "149.154.175.10:443"),
        (2, "149.154.167.40:443"),
        (1, "149.154.175.59:443"),
        (1, "[::ffff:149.154.175.50]:443"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("pagermaid_telethon.session");
        let target = dir.path().join("native.session");
        sqlite_fixture_at(&source, false, 21, 33, i32::from(dc_id), endpoint).await;
        assert!(
            import_legacy_sessions(dir.path(), &target).await.is_err(),
            "SQLite import accepted DC {dc_id} at {endpoint}"
        );
        assert!(!target.exists());
        assert!(
            string_session(&telethon_string(dc_id, endpoint)).is_err(),
            "String import accepted DC {dc_id} at {endpoint}"
        );
    }
}

#[tokio::test]
async fn rejects_conflicting_authorizations_without_creating_a_destination() {
    let dir = tempfile::tempdir().unwrap();
    sqlite_fixture(&dir.path().join("pagermaid.session"), true, 1, 33).await;
    sqlite_fixture(&dir.path().join("pagermaid_telethon.session"), false, 2, 44).await;
    let target = dir.path().join("native.session");
    assert!(import_legacy_sessions(dir.path(), &target).await.is_err());
    assert!(!target.exists());
}

#[tokio::test]
async fn historical_converter_owner_is_recovered_from_the_original() {
    let dir = tempfile::tempdir().unwrap();
    sqlite_fixture(
        &dir.path().join("pagermaid_pyrogram.session"),
        true,
        1,
        777000,
    )
    .await;
    sqlite_fixture(&dir.path().join("pagermaid_telethon.session"), false, 1, 44).await;
    let target = dir.path().join("native.session");
    assert!(import_legacy_sessions(dir.path(), &target).await.unwrap());
    let session = open_session(&target).await.unwrap();
    assert_eq!(
        session
            .peer(PeerId::self_user())
            .await
            .unwrap()
            .unwrap()
            .id(),
        PeerId::user(44).unwrap()
    );
}

#[tokio::test]
async fn string_session_takes_precedence_and_never_touches_disk() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("native.session");
    std::fs::write(&path, b"unrelated contents").unwrap();
    let mut config = AccountConfig::new(&path, 123, "synthetic");
    config.session_string = Some(pyro_string(1, 8, true));
    let mut account = Account::connect(config).await.unwrap();
    assert!(account.sign_in_code("local").await.is_err());
    assert!(account.sign_in_password("local").await.is_err());
    account.close().await.unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"unrelated contents");
}

#[tokio::test]
async fn acknowledged_logout_resets_only_native_storage_and_retries_atomically() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("pagermaid.session");
    let target = dir.path().join("native.session");
    sqlite_fixture(&source, true, 21, 33).await;
    let original = std::fs::read(&source).unwrap();
    assert!(import_legacy_sessions(dir.path(), &target).await.unwrap());

    let mut store =
        crate::AccountSession::new(AccountConfig::new(&target, 123, "fixture")).unwrap();
    store.connect().await.unwrap().close().await.unwrap();
    let db = Builder::new_local(&target).build().await.unwrap();
    let conn = db.connect().unwrap();
    conn.execute_batch(
        "CREATE TRIGGER block_clear BEFORE DELETE ON peer_info BEGIN
        SELECT RAISE(ABORT, 'test rollback'); END;",
    )
    .await
    .unwrap();
    assert!(store.clear_after_logout().await.is_err());
    let saved = open_session(&target).await.unwrap();
    assert!(saved.dc_option(2).unwrap().unwrap().auth_key == Some([21; 256]));
    assert_eq!(saved.updates_state().await.unwrap().pts, 22);
    drop(saved);
    conn.execute("DROP TRIGGER block_clear", ()).await.unwrap();
    store.clear_after_logout().await.unwrap();

    let empty = open_session(&target).await.unwrap();
    assert!(empty.dc_option(2).unwrap().unwrap().auth_key.is_none());
    assert!(empty.peer(PeerId::self_user()).await.unwrap().is_none());
    let cursor = empty.updates_state().await.unwrap();
    assert_eq!((cursor.pts, cursor.seq, cursor.qts), (0, 0, 0));
    assert!(cursor.channels.is_empty());
    assert!(!import_legacy_sessions(dir.path(), &target).await.unwrap());
    assert_eq!(std::fs::read(&source).unwrap(), original);
}
