//! Durable acknowledgements for a specific account and message in this instance.
use anyhow::{ensure, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::{legacy, Services};

pub(crate) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS pm_restart_receipts (
    account INTEGER NOT NULL, cid INTEGER NOT NULL, mid INTEGER NOT NULL,
    notice TEXT, complete TEXT NOT NULL, state TEXT NOT NULL DEFAULT 'pending',
    PRIMARY KEY (account, cid, mid))";

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Target {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<i64>,
    pub cid: i64,
    pub mid: i32,
}

impl Target {
    pub fn new(account: Option<i64>, cid: i64, mid: i32) -> Result<Self> {
        ensure!(
            account.is_none_or(|id| id > 0) && cid != 0 && mid > 0,
            "invalid restart message identity"
        );
        Ok(Self { account, cid, mid })
    }
}

#[derive(Clone, Debug)]
pub struct Receipt {
    pub target: Target,
    /// The initial edit for an authenticated parent restart. SDK hooks re-read their message.
    pub notice: Option<String>,
    pub complete: String,
}

impl Receipt {
    /// If an edit succeeded before its acknowledgement was lost, both transports
    /// recognize the completion line on the next read.
    pub fn completed_body(&self, body: &str, caption: bool) -> Option<String> {
        let limit = if caption { 1024 } else { 4096 };
        let suffix = format!("\n\n> {}", self.complete);
        let suffix = fit(&suffix, limit);
        if body.ends_with(suffix) || body.contains(&format!("{suffix}\n")) {
            return None;
        }
        let body = fit(body, limit - suffix.encode_utf16().count());
        Some(format!("{body}{suffix}"))
    }
}

fn fit(text: &str, mut units: usize) -> &str {
    for (index, ch) in text.char_indices() {
        if ch.len_utf16() > units {
            return &text[..index];
        }
        units -= ch.len_utf16();
    }
    text
}

fn legacy_target(db: &Connection) -> Result<Option<Target>> {
    // Old instances may have an empty or invalid marker. Leave unknown values
    // alone so they cannot block acknowledgements for independent messages.
    Ok(legacy::raw(db, "exit_msg")?
        .and_then(|bytes| serde_pickle::from_slice::<Target>(&bytes, Default::default()).ok())
        .filter(|row| row.cid != 0 && row.mid > 0 && row.account.is_none_or(|id| id > 0)))
}

fn migrate_message(db: &Connection, completion: &str) -> Result<()> {
    // Historical records contain only cid/mid. A worker checks the fetched message's
    // peer, id and authorship before editing one of these unbound records.
    if let Some(old) = legacy_target(db)? {
        db.execute(
            "INSERT OR IGNORE INTO pm_restart_receipts(account,cid,mid,complete)
             SELECT ?1,?2,?3,?4 WHERE NOT EXISTS (
                 SELECT 1 FROM pm_restart_receipts WHERE cid=?2 AND mid=?3
                 AND state!='done' AND (?1=0 OR account=?1))",
            params![old.account.unwrap_or(0), old.cid, old.mid, completion],
        )?;
    }
    Ok(())
}

fn pending(db: &Connection, account: i64, native: bool) -> Result<Vec<Receipt>> {
    let mut stmt = db.prepare(
        "SELECT account,cid,mid,notice,complete FROM pm_restart_receipts
        WHERE state=CASE WHEN ?2 THEN 'waiting' ELSE 'pending' END
          AND (account=?1 OR (account=0 AND NOT ?2)) AND (notice IS NOT NULL)=?2 ORDER BY rowid",
    )?;
    let rows = stmt.query_map(params![account, native], |r| {
        let id: i64 = r.get(0)?;
        Ok(Receipt {
            target: Target {
                account: (id != 0).then_some(id),
                cid: r.get(1)?,
                mid: r.get(2)?,
            },
            notice: r.get(3)?,
            complete: r.get(4)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

impl Services {
    /// Insert before the first outbound edit. Preserve other outstanding messages and
    /// the original translation if the same update is delivered twice.
    pub fn remember_restart(
        &self,
        target: &Target,
        notice: Option<&str>,
        complete: &str,
    ) -> Result<Option<Receipt>> {
        let account = target.account.unwrap_or(0);
        Target::new(target.account, target.cid, target.mid)?;
        ensure!(
            notice.is_none() || target.account.is_some(),
            "a native restart needs an account owner"
        );
        self.write(|db| {
            // Only SDK requests can overwrite exit_msg. Migrate it with the SDK's
            // completion text so a retry recognizes an edit Telegram already applied.
            if notice.is_none() {
                migrate_message(db, complete)?;
            }
            if account != 0 {
                // A shutdown event can supply the identity missing from an old marker.
                db.execute("UPDATE OR IGNORE pm_restart_receipts SET account=?1
                    WHERE account=0 AND cid=?2 AND mid=?3", params![account, target.cid, target.mid])?;
                db.execute("DELETE FROM pm_restart_receipts WHERE account=0 AND cid=?1 AND mid=?2",
                    params![target.cid, target.mid])?;
            }
            db.execute("INSERT INTO pm_restart_receipts(account,cid,mid,notice,complete) VALUES (?1,?2,?3,?4,?5)
                ON CONFLICT(account,cid,mid) DO UPDATE SET notice=excluded.notice, complete=excluded.complete
                WHERE state='pending' AND notice IS NULL AND excluded.notice IS NOT NULL",
                params![account, target.cid, target.mid, notice, complete])?;
            let receipt = db.query_row("SELECT notice,complete FROM pm_restart_receipts
                WHERE account=?1 AND cid=?2 AND mid=?3 AND state='pending'", params![account,target.cid,target.mid], |r| {
                Ok(Receipt {target:target.clone(), notice:r.get(0)?, complete:r.get(1)?})
            }).optional()?;
            if receipt.as_ref().is_some_and(|r| r.notice.is_none()) {
                let marker = Target { account: None, ..target.clone() };
                legacy::put(db, "exit_msg", &marker)?;
            }
            Ok(receipt)
        })
    }

    pub fn accept_restart(&self, target: &Target) -> Result<()> {
        self.write(|db| {
            db.execute(
                "UPDATE pm_restart_receipts SET state='waiting'
                WHERE account=?1 AND cid=?2 AND mid=?3 AND notice IS NOT NULL AND state='pending'",
                params![target.account, target.cid, target.mid],
            )?;
            Ok(())
        })
    }

    /// Claim the previous cycle's requests before dispatch starts. Even if Telegram
    /// replays the original command during a failed completion, it cannot restart again.
    pub fn startup_restart_receipts(&self, account: i64) -> Result<Vec<Receipt>> {
        self.write(|db| {
            db.execute(
                "UPDATE pm_restart_receipts SET state='waiting'
                WHERE account=?1 AND notice IS NOT NULL AND state='pending'",
                [account],
            )?;
            pending(db, account, true)
        })
    }

    pub fn has_sdk_restart_receipts(&self) -> Result<bool> {
        self.read(|db| {
            let pending: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM pm_restart_receipts
                WHERE state='pending' AND notice IS NULL)",
                [],
                |r| r.get(0),
            )?;
            Ok(pending || legacy_target(db)?.is_some())
        })
    }

    pub fn sdk_restart_receipts(&self, account: i64, complete: &str) -> Result<Vec<Receipt>> {
        ensure!(account > 0, "missing restart account identity");
        self.write(|db| {
            migrate_message(db, complete)?;
            pending(db, account, false)
        })
    }

    pub fn confirm_restart(&self, target: &Target, native: bool) -> Result<()> {
        self.write(|db| {
            let args = params![target.account.unwrap_or(0), target.cid, target.mid];
            if native {
                // A checkpoint may redeliver the command after the new account cycle.
                db.execute("UPDATE pm_restart_receipts SET state='done' WHERE account=?1 AND cid=?2 AND mid=?3 AND notice IS NOT NULL", args)?;
            } else {
                db.execute("DELETE FROM pm_restart_receipts WHERE account=?1 AND cid=?2 AND mid=?3 AND notice IS NULL", args)?;
            }
            if let Some(marker) = legacy_target(db)?.filter(|r| r.cid == target.cid && r.mid == target.mid
                && (r.account.is_none() || r.account == target.account)) {
                // Two accounts in the same instance may have the same cid/mid.
                db.execute("DELETE FROM unnamed WHERE key='exit_msg' AND NOT EXISTS (
                    SELECT 1 FROM pm_restart_receipts WHERE cid=?1 AND mid=?2
                    AND state!='done' AND (?3 IS NULL OR account=?3))",
                    params![marker.cid, marker.mid, marker.account])?;
            }
            Ok(())
        })
    }
}
