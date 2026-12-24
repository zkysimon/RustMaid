//! Transient owner-command feedback. Progress never authorizes an operation and
//! never changes its result. The final edit is sent only after an attempted
//! progress edit completes, so a slow edit cannot overwrite the result.
use std::{future::Future, time::Duration};

use pagermaid_model::Event;

use super::Runtime;

const DELAY: Duration = Duration::from_secs(1);
const ACK_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Clone, Copy)]
pub(super) struct Notice {
    key: &'static str,
    fallback: &'static str,
}

impl Notice {
    pub(super) const fn delayed(key: &'static str, fallback: &'static str) -> Self {
        Self { key, fallback }
    }
}

async fn edit(runtime: &Runtime, event: &Event, owner: Option<i64>, notice: Notice) {
    // No detached Telegram request or retries. Bound the entire optional edit,
    // including localization; a cancelled locale lookup cannot send anything.
    let outcome = tokio::time::timeout(ACK_TIMEOUT, async {
        let services = runtime.builtins.services().clone();
        let text = tokio::task::spawn_blocking(move || {
            services
                .language()
                .ok()
                .map(|language| language.text(notice.key, notice.fallback).to_owned())
                .unwrap_or_else(|| notice.fallback.to_owned())
        })
        .await
        .unwrap_or_else(|_| notice.fallback.to_owned());
        let action = event.response(text);
        match owner {
            Some(owner) => runtime.transport.invoke_as_owner(owner, action).await,
            None => runtime.transport.invoke(action).await,
        }
    })
    .await;
    match outcome {
        Ok(Ok(_)) => (),
        Ok(Err(_)) => runtime.record("Transient command progress edit failed"),
        Err(_) => runtime.record("Transient command progress edit timed out"),
    }
}

/// Replace a notice after a failed operation without masking the underlying
/// failure or requiring the caller to reload the locale synchronously.
pub(super) async fn failed(runtime: &Runtime, event: &Event, owner: Option<i64>) {
    edit(
        runtime,
        event,
        owner,
        Notice::delayed("progress_failed", "Could not complete this command."),
    )
    .await;
}

/// The caller must first verify the command and its permissions. The returned
/// flag means the progress edit was attempted (not necessarily acknowledged).
/// Do not use on a command which may delete the triggering message or cannot
/// produce a final edit if progress was shown.
pub(super) async fn run<F: Future>(
    runtime: &Runtime,
    event: &Event,
    owner: Option<i64>,
    notice: Option<Notice>,
    operation: F,
) -> (F::Output, bool) {
    let Some(notice) = notice.filter(|_| {
        event.outgoing
            && event.id > 0
            && event.chat_id != 0
            && pagermaid_services::accepts_builtin_event(event)
    }) else {
        return (operation.await, false);
    };
    tokio::pin!(operation);
    tokio::select! {
        biased;
        result = &mut operation => (result,false),
        _ = tokio::time::sleep(DELAY) => {
            let (_,result) = tokio::join!(edit(runtime,event,owner,notice),operation);
            (result,true)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{instance::Instance, transport::Transport};
    use anyhow::Result;
    use async_trait::async_trait;
    use pagermaid_model::Action;
    use serde_json::{json, Value};
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct Edits(Mutex<Vec<Action>>);

    #[async_trait]
    impl Transport for Edits {
        async fn invoke(&self, action: Action) -> Result<Value> {
            self.0.lock().unwrap().push(action);
            Ok(Value::Null)
        }
    }

    #[tokio::test(start_paused = true)]
    async fn single_threshold_is_strict_and_completed_result_wins_ties() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let rpc = Arc::new(Edits::default());
        let runtime = Runtime::open(Instance::open(tmp.path())?, None, rpc.clone())?;
        let event: Event =
            serde_json::from_value(json!({"id":1,"chat_id":2,"outgoing":true,"kind":"message"}))?;
        for (ms, expected) in [
            (0, false),
            (990, false),
            (1000, false),
            (1010, true),
            (5000, true),
        ] {
            rpc.0.lock().unwrap().clear();
            let (value, attempted) = run(
                &runtime,
                &event,
                None,
                Some(Notice::delayed("progress_apt_update", "Updating plugins…")),
                async {
                    tokio::time::sleep(Duration::from_millis(ms)).await;
                    42
                },
            )
            .await;
            assert_eq!(value, 42);
            assert_eq!(attempted, expected, "duration {ms}ms");
            assert_eq!(
                rpc.0.lock().unwrap().len(),
                usize::from(expected),
                "duration {ms}ms"
            );
        }
        let incoming = Event {
            outgoing: false,
            ..event
        };
        let (_, attempted) = run(
            &runtime,
            &incoming,
            None,
            Some(Notice::delayed("progress_apt_update", "Updating plugins…")),
            tokio::time::sleep(Duration::from_secs(4)),
        )
        .await;
        assert!(!attempted);
        runtime.close_plugins().await?;
        Ok(())
    }
}
