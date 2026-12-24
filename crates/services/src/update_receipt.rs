//! Durable, local-only receipts for one authenticated update command.
use anyhow::{ensure, Result};
use rusqlite::{params, OptionalExtension, Row};

use crate::Services;

pub(crate) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS pm_update_receipts (
    owner INTEGER NOT NULL, chat_id INTEGER NOT NULL, message_id INTEGER NOT NULL,
    topic_id INTEGER, expected_commit TEXT NOT NULL, notice TEXT NOT NULL,
    success TEXT NOT NULL, failure TEXT NOT NULL, decided_commit TEXT,
    PRIMARY KEY (owner, chat_id, message_id))";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateReceipt {
    pub owner: i64,
    pub chat_id: i64,
    pub message_id: i32,
    pub topic_id: Option<i32>,
    pub expected_commit: String,
    pub notice: String,
    pub success: String,
    pub failure: String,
}

impl UpdateReceipt {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.owner > 0
                && self.chat_id != 0
                && self.message_id > 0
                && self.topic_id.is_none_or(|topic| topic > 0),
            "invalid update receipt identity"
        );
        ensure!(
            self.expected_commit.len() == 40
                && self.expected_commit.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid expected update commit"
        );
        let messages = [&self.notice, &self.success, &self.failure];
        ensure!(
            messages
                .iter()
                .all(|s| { !s.trim().is_empty() && s.encode_utf16().count() <= 4096 }),
            "invalid update receipt text"
        );
        ensure!(
            self.notice != self.success
                && self.notice != self.failure
                && self.success != self.failure,
            "update receipt texts must differ"
        );
        Ok(())
    }

    pub fn final_text(&self, running_commit: &str) -> &str {
        if self.expected_commit.eq_ignore_ascii_case(running_commit) {
            &self.success
        } else {
            &self.failure
        }
    }
}

fn receipt(r: &Row<'_>) -> rusqlite::Result<UpdateReceipt> {
    Ok(UpdateReceipt {
        owner: r.get(0)?,
        chat_id: r.get(1)?,
        message_id: r.get(2)?,
        topic_id: r.get(3)?,
        expected_commit: r.get(4)?,
        notice: r.get(5)?,
        success: r.get(6)?,
        failure: r.get(7)?,
    })
}

impl Services {
    /// Journal before scheduling a restart. Identical retries are idempotent;
    /// a conflicting request for the same message cannot replace the receipt.
    pub fn remember_update_receipt(&self, row: &UpdateReceipt) -> Result<bool> {
        row.validate()?;
        self.write(|db| {
            db.execute(
                "INSERT OR IGNORE INTO pm_update_receipts
                 (owner,chat_id,message_id,topic_id,expected_commit,notice,success,failure)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
                params![
                    row.owner,
                    row.chat_id,
                    row.message_id,
                    row.topic_id,
                    row.expected_commit,
                    row.notice,
                    row.success,
                    row.failure
                ],
            )?;
            let saved = db.query_row(
                "SELECT owner,chat_id,message_id,topic_id,expected_commit,notice,success,failure
                 FROM pm_update_receipts WHERE owner=?1 AND chat_id=?2 AND message_id=?3",
                params![row.owner,row.chat_id,row.message_id], receipt
            ).optional()?;
            Ok(saved.as_ref() == Some(row))
        })
    }

    pub fn pending_update_receipts(&self, owner: i64) -> Result<Vec<UpdateReceipt>> {
        ensure!(owner > 0, "missing update receipt owner");
        self.read(|db| {
            let mut stmt = db.prepare(
                "SELECT owner,chat_id,message_id,topic_id,expected_commit,notice,success,failure
                 FROM pm_update_receipts WHERE owner=?1 ORDER BY rowid",
            )?;
            let rows = stmt
                .query_map([owner], receipt)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            for row in &rows {
                row.validate()?;
            }
            Ok(rows)
        })
    }

    /// Pin the outcome once, before accepting commands in this boot. A Telegram
    /// delivery retry after a later upgrade must not change a previous verdict.
    pub fn settle_update_receipts(
        &self,
        owner: i64,
        running: Option<&str>,
    ) -> Result<Vec<(UpdateReceipt, String)>> {
        ensure!(owner > 0, "missing update receipt owner");
        ensure!(
            running.is_none_or(|s| s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit())),
            "invalid confirmed running commit"
        );
        self.write(|db| {
            if let Some(commit) = running {
                db.execute("UPDATE pm_update_receipts SET decided_commit=?1 WHERE owner=?2 AND decided_commit IS NULL",
                    params![commit,owner])?;
            }
            let mut q = db.prepare("SELECT owner,chat_id,message_id,topic_id,expected_commit,notice,success,failure,decided_commit
                FROM pm_update_receipts WHERE owner=?1 AND decided_commit IS NOT NULL ORDER BY rowid")?;
            let rows = q.query_map([owner],|r| Ok((receipt(r)?,r.get::<_,String>(8)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            for (row, commit) in &rows {
                row.validate()?;
                ensure!(commit.len()==40 && commit.bytes().all(|b| b.is_ascii_hexdigit()), "invalid stored update verdict");
            }
            Ok(rows)
        })
    }

    /// Only acknowledge the exact snapshot delivered. A stale worker cannot
    /// remove a receipt subsequently created for this message.
    pub fn confirm_update_receipt(&self, row: &UpdateReceipt) -> Result<bool> {
        row.validate()?;
        self.write(|db| {
            Ok(db.execute(
                "DELETE FROM pm_update_receipts WHERE owner=?1 AND chat_id=?2 AND message_id=?3
                 AND topic_id IS ?4 AND expected_commit=?5 AND notice=?6 AND success=?7 AND failure=?8",
                params![row.owner,row.chat_id,row.message_id,row.topic_id,row.expected_commit,
                    row.notice,row.success,row.failure],
            )? == 1)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_the_exact_receipt_is_idempotent_and_acknowledged_after_restart() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let row = UpdateReceipt {
            owner: 42,
            chat_id: -7,
            message_id: 13,
            topic_id: Some(5),
            expected_commit: "a".repeat(40),
            notice: "Updating…".into(),
            success: "Updated".into(),
            failure: "Rolled back".into(),
        };
        let services = Services::open(dir.path())?;
        assert!(services.remember_update_receipt(&row)?);
        assert!(services.remember_update_receipt(&row)?);
        let changed = UpdateReceipt {
            expected_commit: "b".repeat(40),
            ..row.clone()
        };
        assert!(!services.remember_update_receipt(&changed)?);
        assert!(!services.confirm_update_receipt(&changed)?);
        let another_owner = UpdateReceipt {
            owner: 99,
            ..row.clone()
        };
        assert!(services.remember_update_receipt(&another_owner)?);
        drop(services);
        let reopened = Services::open(dir.path())?;
        assert_eq!(reopened.pending_update_receipts(42)?, vec![row.clone()]);
        assert_eq!(
            reopened.pending_update_receipts(99)?,
            vec![another_owner.clone()]
        );
        assert_eq!(row.final_text(&row.expected_commit), row.success);
        assert_eq!(row.final_text(&changed.expected_commit), row.failure);
        assert!(reopened.settle_update_receipts(42, None)?.is_empty());
        assert_eq!(
            reopened.settle_update_receipts(42, Some(&row.expected_commit))?,
            vec![(row.clone(), row.expected_commit.clone())]
        );
        assert!(reopened.settle_update_receipts(99, None)?.is_empty());
        assert_eq!(
            reopened.settle_update_receipts(42, Some(&changed.expected_commit))?,
            vec![(row.clone(), row.expected_commit.clone())]
        ); // never flip a previous success
        assert_eq!(
            reopened.settle_update_receipts(99, Some(&changed.expected_commit))?,
            vec![(another_owner.clone(), changed.expected_commit.clone())]
        );
        assert_eq!(
            reopened.settle_update_receipts(99, Some(&row.expected_commit))?,
            vec![(another_owner.clone(), changed.expected_commit.clone())]
        ); // never flip an earlier rollback
        assert!(reopened.confirm_update_receipt(&row)?);
        assert!(!reopened.confirm_update_receipt(&row)?);
        assert!(reopened.pending_update_receipts(42)?.is_empty());
        assert_eq!(
            reopened.pending_update_receipts(99)?,
            vec![another_owner.clone()]
        );
        assert!(reopened.remember_update_receipt(&changed)?);
        assert!(!reopened.confirm_update_receipt(&row)?);
        assert_eq!(reopened.pending_update_receipts(42)?, vec![changed]);
        Ok(())
    }
}
