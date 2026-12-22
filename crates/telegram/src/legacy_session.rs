//! Import the documented storage layouts used by PagerMaid's pinned SDKs.
//! Authorization keys are opaque session fields. Grammers owns all network authentication.

use std::{
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    path::Path,
};

use base64::{
    engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD},
    Engine,
};
use grammers_session::{
    storages::SqliteSession,
    types::{ChannelState, PeerAuth, PeerId, PeerInfo, PeerKind},
    Session, SessionData,
};
use libsql::{Builder, Connection, OpenFlags, Row};

use crate::{Result, TransportError};

const INVALID: TransportError =
    TransportError::Invalid("Invalid or unsupported legacy Telegram session");
const LEGACY_FILES: [&str; 4] = [
    "pagermaid_unified.session",
    "pagermaid_pyrogram.session",
    "pagermaid.session",
    "pagermaid_telethon.session",
];
const LEGACY_DC1_IPV4: [Ipv4Addr; 2] = [
    Ipv4Addr::new(149, 154, 175, 50), // Telegram Desktop bootstrap address
    Ipv4Addr::new(149, 154, 175, 60), // help.getConfig (gotd/td#1871)
];

struct Authorization {
    dc_id: i32,
    key: [u8; 256],
    owner: Option<i64>,
    bot: Option<bool>,
    endpoint: Option<SocketAddr>,
    test: Option<bool>,
}

impl Authorization {
    fn into_session(self) -> Result<SessionData> {
        let mut data = SessionData::default();
        let dc = data.dc_options.get_mut(&self.dc_id).ok_or(INVALID)?;
        if self.key.iter().all(|byte| *byte == 0) {
            return Err(INVALID);
        }
        // Grammers starts from production DC options. Do not mix production and test keys/endpoints.
        let test_endpoint = self.endpoint.is_some_and(|addr| {
            matches!(
                addr.ip().to_string().as_str(),
                "149.154.175.10"
                    | "149.154.167.40"
                    | "149.154.175.117"
                    | "2001:b28:f23d:f001::e"
                    | "2001:67c:4e8:f002::e"
                    | "2001:b28:f23d:f003::e"
            )
        });
        if self.test == Some(true) || test_endpoint {
            return Err(TransportError::Invalid(
                "Telegram test-datacenter session import is unsupported",
            ));
        }
        if let Some(address) = self.endpoint {
            let address = match (self.test, self.dc_id, address.ip(), address.port()) {
                (None, 1, IpAddr::V4(ip), 443) if LEGACY_DC1_IPV4.contains(&ip) => {
                    SocketAddr::V4(dc.ipv4)
                }
                _ => address,
            };
            // Telethon doesn't record the environment. Only infer production for known
            // production endpoints of this DC, including those used by the old Pyro SDK.
            let historical = [
                "149.154.175.53",
                "149.154.167.51",
                "149.154.175.100",
                "149.154.167.91",
                "91.108.56.130",
            ];
            if self.test.is_none()
                && address.ip() != IpAddr::V4(*dc.ipv4.ip())
                && address.ip() != IpAddr::V6(*dc.ipv6.ip())
                && address.ip().to_string() != historical[self.dc_id as usize - 1]
            {
                return Err(TransportError::Invalid(
                    "Unrecognized Telethon datacenter endpoint",
                ));
            }
            if address.port() == 0 {
                return Err(INVALID);
            }
            match address {
                SocketAddr::V4(v4) => dc.ipv4 = v4,
                SocketAddr::V6(v6) => dc.ipv6 = v6,
            }
        }
        dc.auth_key = Some(self.key);
        data.home_dc = self.dc_id;
        if let Some(id) = self.owner {
            let peer = PeerId::user(id).ok_or(INVALID)?;
            data.peer_infos.insert(
                peer,
                PeerInfo::User {
                    id,
                    auth: None,
                    bot: self.bot,
                    is_self: Some(true),
                },
            );
        }
        Ok(data)
    }
}

/// Decode a pinned Pyrogram (including historical 32/64-bit) or Telethon v1 string.
/// These sessions are kept in memory and never written to a file by the app.
pub(crate) fn string_session(value: &str) -> Result<SessionData> {
    if value.len() > 400 {
        return Err(INVALID);
    }
    let telethon = value.starts_with('1') && matches!(value.len(), 353 | 369);
    let encoded = if telethon { &value[1..] } else { value };
    let bytes = if encoded.contains('=') {
        URL_SAFE.decode(encoded)
    } else {
        URL_SAFE_NO_PAD.decode(encoded)
    }
    .map_err(|_| INVALID)?;
    let dc_id = i32::from(*bytes.first().ok_or(INVALID)?);
    let parsed = if telethon {
        let (ip, port_at) = match bytes.len() {
            263 => (
                IpAddr::V4(Ipv4Addr::from(<[u8; 4]>::try_from(&bytes[1..5]).unwrap())),
                5,
            ),
            275 => (
                IpAddr::V6(Ipv6Addr::from(<[u8; 16]>::try_from(&bytes[1..17]).unwrap())),
                17,
            ),
            _ => return Err(INVALID),
        };
        let port = u16::from_be_bytes(bytes[port_at..port_at + 2].try_into().unwrap());
        Authorization {
            dc_id,
            key: bytes[port_at + 2..].try_into().unwrap(),
            owner: None,
            bot: None,
            test: None,
            endpoint: Some(SocketAddr::new(ip, port)),
        }
    } else {
        let flag_at = match bytes.len() {
            263 | 267 => 1,
            271 => 5,
            _ => return Err(INVALID),
        };
        let end = flag_at + 1 + 256;
        let user = &bytes[end..bytes.len() - 1];
        let owner = match user.len() {
            4 => i64::from(u32::from_be_bytes(user.try_into().unwrap())),
            8 => {
                i64::try_from(u64::from_be_bytes(user.try_into().unwrap())).map_err(|_| INVALID)?
            }
            _ => return Err(INVALID),
        };
        let boolean = |flag: u8| match flag {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(INVALID),
        };
        Authorization {
            dc_id,
            key: bytes[flag_at + 1..end].try_into().unwrap(),
            owner: Some(owner),
            bot: Some(boolean(bytes[bytes.len() - 1])?),
            test: Some(boolean(bytes[flag_at])?),
            endpoint: None,
        }
    };
    parsed.into_session()
}

async fn one<T>(db: &Connection, sql: &str, read: impl FnOnce(&Row) -> Result<T>) -> Result<T> {
    let mut rows = db.query(sql, ()).await?;
    // Local libSQL rows read the current position of the underlying statement.
    let value = read(&rows.next().await?.ok_or(INVALID)?)?;
    if rows.next().await?.is_some() {
        return Err(INVALID);
    }
    Ok(value)
}

fn optional_integer(row: &Row, col: i32) -> Result<Option<i64>> {
    match row.get_value(col)? {
        libsql::Value::Null => Ok(None),
        libsql::Value::Integer(n) => Ok(Some(n)),
        _ => Err(INVALID),
    }
}

fn integer(row: &Row, col: i32) -> Result<i64> {
    optional_integer(row, col)?.ok_or(INVALID)
}
fn int32(row: &Row, col: i32) -> Result<i32> {
    i32::try_from(integer(row, col)?).map_err(|_| INVALID)
}
fn flag(row: &Row, col: i32) -> Result<Option<bool>> {
    match optional_integer(row, col)? {
        None => Ok(None),
        Some(0) => Ok(Some(false)),
        Some(1) => Ok(Some(true)),
        _ => Err(INVALID),
    }
}

fn read_authorization(row: &Row) -> Result<Authorization> {
    let libsql::Value::Blob(key) = row.get_value(1)? else {
        return Err(INVALID);
    };
    let endpoint = if row.column_count() == 7 {
        let libsql::Value::Text(address) = row.get_value(5)? else {
            return Err(INVALID);
        };
        let ip = address.parse().map_err(|_| INVALID)?;
        let port = u16::try_from(integer(row, 6)?).map_err(|_| INVALID)?;
        Some(SocketAddr::new(ip, port))
    } else {
        None
    };
    Ok(Authorization {
        dc_id: int32(row, 0)?,
        key: key.try_into().map_err(|_| INVALID)?,
        owner: optional_integer(row, 2)?,
        bot: flag(row, 3)?,
        test: flag(row, 4)?,
        endpoint,
    })
}

async fn file_session(path: &Path, with_cache: bool) -> Result<(bool, SessionData)> {
    let db = Builder::new_local(path)
        .flags(OpenFlags::SQLITE_OPEN_READ_ONLY)
        .build()
        .await?;
    let conn = db.connect()?;
    conn.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA query_only=ON")
        .await?;
    let tx = conn.transaction().await?;
    let (pyro, version) = one(&tx, "SELECT * FROM version LIMIT 2", |row| {
        let version = integer(row, 0)?;
        let pyro = match (row.column_name(0), version) {
            (Some("number"), 1..=7) => true,
            (Some("version"), 1..=8) => false,
            _ => return Err(INVALID),
        };
        Ok((pyro, version))
    })
    .await?;
    let sql = match (pyro, version) {
        (true, 7) => "SELECT dc_id, auth_key, user_id, is_bot, test_mode, server_address, port FROM sessions LIMIT 2",
        (true, _) => "SELECT dc_id, auth_key, user_id, is_bot, test_mode FROM sessions LIMIT 2",
        (false, _) => "SELECT dc_id, auth_key, (SELECT hash FROM entities WHERE id=0), NULL, NULL, server_address, port FROM sessions LIMIT 2",
    };
    let mut data = one(&tx, sql, read_authorization).await?.into_session()?;
    if with_cache {
        let sql = if pyro {
            "SELECT id, access_hash FROM peers"
        } else {
            "SELECT id, hash FROM entities WHERE id != 0"
        };
        let mut peers = tx.query(sql, ()).await?;
        while let Some(peer) = peers.next().await? {
            let Some(id) = PeerId::from_bot_api_dialog_id(integer(&peer, 0)?) else {
                continue;
            };
            let auth = optional_integer(&peer, 1)?.map(PeerAuth::from_hash);
            let bare = id.bare_id_unchecked();
            let info = match id.kind() {
                PeerKind::User => PeerInfo::User {
                    id: bare,
                    auth,
                    bot: None,
                    is_self: None,
                },
                PeerKind::Chat => PeerInfo::Chat { id: bare },
                PeerKind::Channel => PeerInfo::Channel {
                    id: bare,
                    auth,
                    kind: None,
                },
            };
            data.peer_infos
                .entry(id)
                .and_modify(|old| {
                    old.extend_info(&info);
                })
                .or_insert(info);
        }
        if one(
            &tx,
            "SELECT count(*) FROM sqlite_master WHERE type='table' AND name='update_state'",
            |row| integer(row, 0),
        )
        .await?
            != 0
        {
            let mut states = tx
                .query("SELECT id, pts, qts, date, seq FROM update_state", ())
                .await?;
            while let Some(state) = states.next().await? {
                let id = integer(&state, 0)?;
                if id == 0 {
                    data.updates_state.pts = int32(&state, 1)?;
                    data.updates_state.qts = int32(&state, 2)?;
                    data.updates_state.date = int32(&state, 3)?;
                    data.updates_state.seq = int32(&state, 4)?;
                } else {
                    let channel = if pyro {
                        PeerId::from_bot_api_dialog_id(id)
                    } else {
                        PeerId::channel(id)
                    };
                    if let Some(channel) = channel.filter(|p| p.kind() == PeerKind::Channel) {
                        data.updates_state.channels.push(ChannelState {
                            id: channel.bare_id_unchecked(),
                            pts: int32(&state, 1)?,
                        });
                    }
                }
            }
        }
    }
    Ok((pyro, data))
}

fn owner(data: &SessionData) -> Option<i64> {
    data.peer_infos.values().find_map(|info| match info {
        PeerInfo::User {
            id,
            is_self: Some(true),
            ..
        } => Some(*id),
        _ => None,
    })
}

fn same_authorization(a: &SessionData, b: &SessionData) -> bool {
    a.home_dc == b.home_dc && a.dc_options[&a.home_dc].auth_key == b.dc_options[&b.home_dc].auth_key
}

/// If the native session does not exist yet, import matching legacy SQLite
/// authorizations from the instance's data directory into a new native file.
/// A conflict or unreadable source is an error. Source databases are opened read-only.
pub async fn import_legacy_sessions(data_dir: &Path, destination: &Path) -> Result<bool> {
    if destination.try_exists()? {
        return Ok(false);
    }
    let mut candidates = Vec::new();
    for filename in LEGACY_FILES {
        let path = data_dir.join(filename);
        match std::fs::symlink_metadata(&path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if data_dir.join(format!("{filename}-wal")).try_exists()?
                    || data_dir.join(format!("{filename}-journal")).try_exists()?
                {
                    return Err(TransportError::Invalid(
                        "Found a journal without its legacy session database",
                    ));
                }
                continue;
            }
            Err(e) => return Err(e.into()),
            Ok(_) => {}
        }
        let (pyro, data) = file_session(&path, false).await?;
        if let Some((_, _, first)) = candidates.first() {
            if !same_authorization(first, &data) {
                return Err(TransportError::Invalid(
                    "Multiple different Telegram authorizations in the instance data directory",
                ));
            }
        }
        candidates.push((path, pyro, data));
    }
    if candidates.iter().any(|(_, pyro, _)| !*pyro) {
        // The historical converter wrote the service account's ID into its own
        // named output. Prefer the matching original Telethon authorization.
        candidates.retain(|(path, pyro, data)| {
            !(*pyro && path.ends_with("pagermaid_pyrogram.session") && owner(data) == Some(777000))
        });
    }
    let owners: std::collections::HashSet<_> = candidates
        .iter()
        .filter_map(|(_, _, data)| owner(data))
        .collect();
    if owners.len() > 1 {
        return Err(TransportError::Invalid(
            "Conflicting account IDs in legacy Telegram sessions",
        ));
    }
    let Some((path, _, first)) = candidates
        .iter()
        .find(|(_, pyro, _)| *pyro)
        .or_else(|| candidates.first())
    else {
        return Ok(false);
    };
    let (_, mut data) = file_session(path, true).await?;
    if !same_authorization(first, &data) || owner(first) != owner(&data) {
        return Err(TransportError::Invalid(
            "The source Telegram authorization changed during import",
        ));
    }
    let parent = destination
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let staging = tempfile::NamedTempFile::new_in(parent)?.into_temp_path();
    let session = SqliteSession::open(&staging)
        .await
        .map_err(|e| TransportError::Session(Box::new(e)))?;
    let peers = std::mem::take(&mut data.peer_infos);
    data.import_to(&session)
        .await
        .map_err(|e| TransportError::Session(Box::new(e)))?;
    session
        .cache_peers(peers.into_values().collect())
        .await
        .map_err(|e| TransportError::Session(Box::new(e)))?;
    drop(session);
    std::fs::OpenOptions::new()
        .write(true)
        .open(&staging)?
        .sync_all()?;
    staging
        .persist_noclobber(destination)
        .map_err(|e| e.error)?;
    Ok(true)
}
