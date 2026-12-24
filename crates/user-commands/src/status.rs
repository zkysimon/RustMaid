use std::{
    collections::{BTreeSet, HashMap},
    net::IpAddr,
    time::Duration,
};

use anyhow::{ensure, Context, Result};
use grammers_tl_types::{enums as e, functions as f, RemoteCall, Serializable};
use pagermaid_model::{Action, Event, FormattedText, TextStyle};
use pagermaid_services::{accepts_builtin_event, i18n::Catalog, Services};
use serde_json::{json, Value};
use tokio::time::{timeout, Instant};

use crate::{
    peer::{dialog_cursor, marked},
    Command,
};

pub(super) fn is_status(name: &str) -> bool {
    matches!(name, "stats" | "connection" | "pingdc")
}

/// Private instance operation. The router already checked the alias, prefix,
/// disables and grants. Recheck the grant for the canonical command before
/// disclosing account information in an incoming message.
pub(super) fn status_grant(services: &Services, action: &Action) -> Result<Value> {
    let name = action.extra["command"]
        .as_str()
        .context("missing status command")?;
    ensure!(is_status(name), "unknown status permission");
    let event: Event = serde_json::from_value(action.extra["event"].clone())?;
    ensure!(
        !event.outgoing && event.chat_id == action.chat_id,
        "unexpected status principal"
    );
    Ok(services
        .authorized(&event, &format!("modules.{name}"))?
        .into())
}

enum Failure {
    Flood(Option<u32>),
    Timeout,
    Unavailable,
    Incomplete,
}

impl Failure {
    fn rpc(error: anyhow::Error) -> Self {
        // Live grammers displays the numeric parameter as "(value: N)".
        // Offline RPC records and Telegram's original spelling use "_N".
        for cause in error.chain() {
            let detail = cause.to_string();
            for name in ["FLOOD_WAIT", "FLOOD_PREMIUM_WAIT", "FLOOD_TEST_PHONE_WAIT"] {
                if let Some((_, tail)) = detail.split_once(name) {
                    let value = tail
                        .strip_prefix('_')
                        .or_else(|| tail.split_once("(value: ").map(|(_, n)| n))
                        .and_then(|n| n.split(|c: char| !c.is_ascii_digit()).next()?.parse().ok());
                    return Self::Flood(value);
                }
            }
        }
        Self::Unavailable
    }

    fn text(&self, catalog: &Catalog) -> String {
        match self {
            Self::Flood(Some(seconds)) => format!("FLOOD_WAIT ({seconds} s)"),
            Self::Flood(None) => "FLOOD_WAIT".into(),
            Self::Timeout => catalog
                .text(
                    "conversation_timed_out_error",
                    "Telegram request timed out.",
                )
                .into(),
            Self::Unavailable => catalog
                .text("telegram_connection_failed", "Telegram connection failed.")
                .into(),
            Self::Incomplete => catalog
                .text(
                    "stats_incomplete",
                    "Telegram returned an incomplete dialog list.",
                )
                .into(),
        }
    }
}

type StatusResult<T> = std::result::Result<T, Failure>;

fn status_field(out: &mut FormattedText, label: &str, value: &str) {
    out.push("\n");
    out.push(label);
    out.push(": ");
    out.styled(TextStyle::Code, value);
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Private,
    Group,
    Supergroup,
    Channel,
    Bot,
    Unknown,
    Empty,
}

fn classify(peer: &e::Peer, users: &[e::User], chats: &[e::Chat]) -> Kind {
    match peer {
        e::Peer::User(p) => match users.iter().find(|u| u.id() == p.user_id) {
            Some(e::User::User(u)) if u.bot => Kind::Bot,
            Some(e::User::User(_)) => Kind::Private,
            Some(e::User::Empty(_)) => Kind::Empty,
            None => Kind::Unknown,
        },
        e::Peer::Chat(p) => {
            if chats
                .iter()
                .any(|c| matches!(c, e::Chat::Empty(c) if c.id == p.chat_id))
            {
                Kind::Empty
            } else {
                Kind::Group
            }
        }
        e::Peer::Channel(p) => chats
            .iter()
            .find_map(|c| match c {
                e::Chat::Channel(c) if c.id == p.channel_id => {
                    Some((c.megagroup || c.gigagroup || c.forum, c.broadcast))
                }
                e::Chat::ChannelForbidden(c) if c.id == p.channel_id => {
                    Some((c.megagroup, c.broadcast))
                }
                _ => None,
            })
            .map_or(Kind::Unknown, |flags| match flags {
                (true, _) => Kind::Supergroup,
                (_, true) => Kind::Channel,
                _ => Kind::Unknown,
            }),
    }
}

impl Command<'_> {
    pub(super) async fn status_allowed(&self, handler: &str, registration: &Value) -> Result<bool> {
        if registration["command"] != handler || !accepts_builtin_event(self.event) {
            return Ok(false);
        }
        if self.event.outgoing {
            return Ok(self.owner() && !self.event.text.starts_with('/'));
        }
        if registration["sudo"] != true
            || registration["matched_prefix"] != "/"
            || !self.event.text.starts_with('/')
            || self.event.sender_id == 0
            || Some(self.event.sender_id) == self.self_id()
        {
            return Ok(false);
        }
        // The local policy service needs the sender, chat and slash command.
        // The SDK filters above have already inspected the raw update.
        self.op("account.status_grant",self.event.chat_id,json!({
            "command": handler, "event": { "id": self.event.id, "chat_id": self.event.chat_id,
                "sender_id": self.event.sender_id, "kind": self.event.kind, "text": self.event.text }
        })).await?.as_bool().context("invalid status permission response")
    }

    async fn status_rpc<R: RemoteCall + Sync>(
        &self,
        request: &R,
        dc: Option<i32>,
    ) -> StatusResult<R::Return> {
        timeout(Duration::from_secs(10), self.rpc_dc(request, dc))
            .await
            .map_err(|_| Failure::Timeout)?
            .map_err(Failure::rpc)
    }

    pub(super) async fn status(&self, name: &str, args: &str) -> Vec<Action> {
        if !args.trim().is_empty() {
            return self.response(
                self.lang
                    .text("arg_error", "This command takes no arguments."),
            );
        }
        let result = match name {
            "stats" => self.stats().await,
            "connection" => self.connection().await,
            "pingdc" => self.pingdc().await,
            _ => unreachable!(),
        };
        match result {
            Ok(text) => vec![self.event.formatted_response(text)],
            Err(failure) => self.response(failure.text(&self.lang)),
        }
    }

    async fn stats(&self) -> StatusResult<FormattedText> {
        let mut request = f::messages::GetDialogs {
            exclude_pinned: false,
            folder_id: None,
            offset_date: 0,
            offset_id: 0,
            offset_peer: e::InputPeer::Empty,
            limit: 100,
            hash: 0,
        };
        let mut seen = HashMap::new();
        let mut expected = None;
        let mut cursors = BTreeSet::new();
        loop {
            let (dialogs, messages, users, chats, complete) = match self
                .status_rpc(&request, None)
                .await?
            {
                e::messages::Dialogs::Dialogs(p) => (p.dialogs, p.messages, p.users, p.chats, true),
                e::messages::Dialogs::Slice(p) => {
                    if expected.is_none() {
                        expected = usize::try_from(p.count).ok();
                    }
                    (p.dialogs, p.messages, p.users, p.chats, false)
                }
                e::messages::Dialogs::NotModified(_) => return Err(Failure::Incomplete),
            };
            for dialog in &dialogs {
                let e::Dialog::Dialog(d) = dialog else {
                    continue;
                };
                let id = marked(&d.peer).ok_or(Failure::Incomplete)?;
                let kind = classify(&d.peer, &users, &chats);
                let previous = seen.entry(id).or_insert(kind);
                if matches!(previous, Kind::Unknown | Kind::Empty) {
                    *previous = kind;
                }
            }
            if complete || dialogs.is_empty() || expected.is_some_and(|n| seen.len() >= n) {
                break;
            }
            // Pinned entries appear ahead of chronological history. When a
            // first page contains only pins/folder rows, start unpinned history
            // at the top instead of skipping newer dialogs behind an old pin.
            if !request.exclude_pinned
                && !dialogs
                    .iter()
                    .any(|d| matches!(d, e::Dialog::Dialog(d) if !d.pinned))
            {
                request.exclude_pinned = true;
                continue;
            }
            let unpinned = dialogs
                .iter()
                .filter(|d| matches!(d, e::Dialog::Dialog(d) if !d.pinned));
            let (date, id, peer) =
                dialog_cursor(unpinned, &messages, &users, &chats).ok_or(Failure::Incomplete)?;
            if !cursors.insert((date, id, peer.to_bytes())) {
                return Err(Failure::Incomplete);
            }
            request.exclude_pinned = true;
            request.offset_id = id;
            request.offset_date = date;
            request.offset_peer = peer;
        }
        let count = |kind| seen.values().filter(|k| **k == kind).count();
        let mut out = FormattedText::new();
        out.styled(
            TextStyle::Bold,
            self.lang.text("stats_hint", "Conversation statistics"),
        );
        status_field(
            &mut out,
            self.lang.text("stats_dialogs", "Total"),
            &(seen.len() - count(Kind::Empty)).to_string(),
        );
        for (kind, key, label) in [
            (Kind::Private, "stats_private", "Private chats"),
            (Kind::Group, "stats_group", "Groups"),
            (Kind::Supergroup, "stats_supergroup", "Supergroups"),
            (Kind::Channel, "stats_channel", "Channels"),
            (Kind::Bot, "stats_bot", "Bots"),
        ] {
            status_field(
                &mut out,
                self.lang.text(key, label),
                &count(kind).to_string(),
            );
        }
        let unknown = count(Kind::Unknown);
        if unknown != 0 {
            status_field(
                &mut out,
                self.lang.text("stats_unknown", "Unclassified"),
                &unknown.to_string(),
            );
        }
        Ok(out)
    }

    async fn connection(&self) -> StatusResult<FormattedText> {
        let e::NearestDc::Dc(dc) = self.status_rpc(&f::help::GetNearestDc {}, None).await?;
        if dc.this_dc <= 0 || dc.nearest_dc <= 0 {
            return Err(Failure::Unavailable);
        }
        let mut out = FormattedText::new();
        out.styled(
            TextStyle::Bold,
            self.lang.text("connection_hint", "Connection information"),
        );
        status_field(
            &mut out,
            self.lang.text("connection_country", "Country"),
            &dc.country,
        );
        status_field(
            &mut out,
            self.lang.text("connection_dc", "Connected data center"),
            &dc.this_dc.to_string(),
        );
        status_field(
            &mut out,
            self.lang
                .text("connection_nearest_dc", "Nearest data center"),
            &dc.nearest_dc.to_string(),
        );
        Ok(out)
    }

    async fn pingdc(&self) -> StatusResult<FormattedText> {
        let e::Config::Config(config) = self.status_rpc(&f::help::GetConfig {}, None).await?;
        let ids: BTreeSet<i32> = config
            .dc_options
            .iter()
            .filter_map(|e::DcOption::Option(o)| {
                (o.id > 0
                    && !o.media_only
                    && !o.tcpo_only
                    && !o.cdn
                    && u16::try_from(o.port).is_ok_and(|p| p != 0)
                    && o.ip_address.parse::<IpAddr>().is_ok())
                .then_some(o.id)
            })
            .collect();
        if ids.is_empty() {
            return Err(Failure::Unavailable);
        }
        let mut out = FormattedText::new();
        out.styled(TextStyle::Bold, "Telegram RPC");
        for id in ids {
            let fallback = format!("DC{id}");
            let label = self.lang.text(&format!("pingdc_{id}"), &fallback);
            let start = Instant::now();
            match self.status_rpc(&f::help::GetNearestDc {}, Some(id)).await {
                Ok(e::NearestDc::Dc(response)) if response.this_dc == id => {
                    let elapsed = start.elapsed();
                    let duration = if elapsed < Duration::from_micros(1) {
                        "<0.001 ms".into()
                    } else {
                        format!("{:.3} ms", elapsed.as_secs_f64() * 1000.0)
                    };
                    status_field(&mut out, label, &duration);
                }
                result => {
                    let failure = result.err().unwrap_or(Failure::Unavailable);
                    status_field(&mut out, label, &failure.text(&self.lang));
                    if matches!(failure, Failure::Flood(_)) {
                        break;
                    }
                }
            }
        }
        Ok(out)
    }
}
