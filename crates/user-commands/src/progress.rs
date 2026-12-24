//! Cosmetic feedback for authorized, slow account operations. Never dispatches
//! a new command, changes its result, or attempts another mutation on error.
use std::{future::Future, time::Duration};

use anyhow::Result;

use crate::{rpc, Command};

pub(super) enum Stage {
    Read,
    Repeat,
    Log,
    Select,
}

impl Stage {
    fn text(self) -> (&'static str, &'static str) {
        match self {
            Self::Read => ("account_progress_read", "Getting Telegram information…"),
            Self::Repeat => ("account_progress_repeat", "Repeating the selected message…"),
            Self::Log => ("account_progress_log", "Saving the selected message…"),
            Self::Select => (
                "account_progress_select",
                "Checking the messages to delete…",
            ),
        }
    }
}

impl Command<'_> {
    async fn cosmetic_edit(&self, key: &str, fallback: &str) {
        let edit = self.event.response(self.lang.text(key, fallback));
        // A missing or failed cosmetic acknowledgement is not an invitation
        // to retry the command (in particular, a delete/forward).
        let _ = tokio::time::timeout(Duration::from_secs(2), self.host.invoke(edit)).await;
    }

    pub(super) async fn with_progress<T>(
        &self,
        stage: Stage,
        work: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        // The host can execute certain reads for incoming sudo packets.
        // Never edit/reply to those packets for progress, even with a grant.
        if !self.owner()
            || self.self_id() != Some(self.event.sender_id)
            || self.raw_field("rich_editable") == false
        {
            return work.await;
        }
        tokio::pin!(work);
        tokio::select! {
            biased;
            result = &mut work => return result,
            _ = tokio::time::sleep(Duration::from_secs(1)) => {}
        }
        let (key, fallback) = stage.text();
        // Keep polling the real operation while the edit is in flight. Join
        // before returning so no background edit can overtake the final answer.
        let (_, result) = tokio::join!(self.cosmetic_edit(key, fallback), work);
        if let Err(error) = &result {
            if rpc::user_error(error, &self.lang).is_none() {
                self.cosmetic_edit(
                    "account_progress_unconfirmed",
                    "Could not confirm the result. Check before retrying.",
                )
                .await;
            }
        }
        result
    }
}
