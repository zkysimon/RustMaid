#[cfg(test)]
mod backup_tests;

use std::{collections::VecDeque, fs::File, path::Path, sync::Arc, time::Duration};

use anyhow::{bail, Context, Result};
use pagermaid_model::{Action, Event};
use tokio::{
    sync::mpsc,
    task::{JoinError, JoinSet},
    time,
};

use crate::{
    account::Account,
    application::{backup::Restore, Runtime},
    instance::Instance,
    transport::Transport,
};

const QUEUED: usize = 256;

enum Exit {
    Stop,
    Restart,
    Switch(crate::self_update::Switch),
    SwitchFailed(crate::self_update::Switch, anyhow::Error),
    Restore(Restore, File),
}

pub fn run(instance: Instance, worker: Option<&Path>) -> Result<()> {
    if supervise(instance, |instance, notice| cycle(instance, worker, notice))? {
        // supervise returned only after the executor, account and instance lock
        // were dropped. The original launcher reaps us before starting the next binary.
        std::process::exit(crate::self_update::RELAUNCH);
    }
    Ok(())
}

// The instance lock outlives every account cycle and its entire executor.
fn supervise<F: std::future::Future<Output = Result<Exit>>>(
    instance: Instance,
    mut account_cycle: impl FnMut(Arc<Instance>, Option<(i64, Action)>) -> F,
) -> Result<bool> {
    let instance = Arc::new(instance);
    let mut notice = None;
    loop {
        // Dropping the cycle's executor also joins cancelled spawn_blocking work.
        // HTTP requests, retired callbacks and journal writes must all finish
        // before a verified archive can replace live files.
        let exit = tokio::runtime::Runtime::new()?
            .block_on(account_cycle(instance.clone(), notice.take()))?;
        match exit {
            Exit::Stop => return Ok(false),
            Exit::Restart => {}
            Exit::Switch(selection) => {
                match Arc::try_unwrap(instance) {
                    Ok(owner) => drop(owner),
                    Err(leaked) => {
                        eprintln!(
                            "RustMaid update aborted: {} instance references survived shutdown",
                            Arc::strong_count(&leaked)
                        );
                        selection.abort()?;
                        return Ok(true);
                    }
                }
                if let Err(error) = selection.activate() {
                    eprintln!("RustMaid release selection failed: {error:#}");
                }
                return Ok(true);
            }
            Exit::SwitchFailed(selection, error) => {
                eprintln!("RustMaid update aborted while draining: {error:#}");
                drop(instance);
                selection.abort()?;
                return Ok(true);
            }
            Exit::Restore(request, session_lease) => {
                let mut response = request.notice;
                if let Err(error) = request.archive.restore() {
                    eprintln!("Local recovery failed: {error:#}");
                    pagermaid_backup::command::require_clean(&instance.root)
                        .context("verify rollback before restarting")?;
                    response.text = request.failure;
                }
                drop(session_lease);
                notice = Some((request.owner, response));
            }
        }
    }
}

async fn cycle(
    instance: Arc<Instance>,
    worker: Option<&Path>,
    notice: Option<(i64, Action)>,
) -> Result<Exit> {
    let journal = Arc::new(crate::journal::Journal::open(&instance.root)?);
    let (account, events) = Account::connect(&instance.root).await?;
    let runtime = Runtime::open_with_journal(instance, worker, account.clone(), Some(journal))?;
    let admin_runtime = runtime.clone();
    let login = account.clone();
    let mut web = tokio::spawn(async move {
        crate::admin_http::serve(admin_runtime.root(), admin_runtime.clone(), login).await?;
        // The disabled listener also waits here until this account cycle ends.
        admin_runtime.stopping().await;
        Ok::<(), anyhow::Error>(())
    });
    let work = async {
        account.authorize().await?;
        let owner = account.active_owner()?;
        runtime
            .start_plugins()
            .await
            .context("load plugin registrations")?;
        print_startup_banner(
            &account,
            &account.identity_label().await?,
            runtime.plugin_summary().await,
        );
        let pending = runtime.pending_restarts(owner).await?;
        let updates = runtime.pending_updates(owner).await?;
        runtime.record("Account authorized; plugin dispatcher ready");
        runtime.confirm_release_ready().await?;
        let updates = runtime.decide_updates(owner, &updates).await?;
        if let Some((owner, response)) = notice {
            if let Err(error) = account.invoke_as_owner(owner, response).await {
                runtime.record(format!("Delivering recovery result: {error:#}"));
            }
        }
        tokio::try_join!(
            consume(runtime.clone(), events),
            runtime.complete_restarts(owner, pending),
            runtime.complete_updates(owner, updates),
        )?;
        Ok(())
    };
    enum End {
        Stop,
        Restart,
        Switch(crate::self_update::Switch, Option<i64>),
    }
    let mut web_done = false;
    let result: Result<End> = tokio::select! {
        result = work => result.map(|()| End::Stop),
        () = account.track_connection(&runtime.health) => Err(anyhow::anyhow!("account health monitor stopped")),
        result = &mut web => {
            web_done = true;
            result.context("Web interface task").and_then(|r| r.context("Web interface")).map(|()| End::Stop)
        }
        (plan, owner) = runtime.updating() => Ok(End::Switch(crate::self_update::Switch::Prepared(plan), owner)),
        changed = crate::self_update::changed() => changed.map(|selection| End::Switch(selection, None)),
        () = runtime.restarting() => Ok(End::Restart),
        result = shutdown_signal() => result.map(|()| End::Stop),
    };
    runtime.health.set_connected(false);
    runtime.stop_web();
    let web_closed = if web_done {
        Ok(())
    } else {
        match time::timeout(Duration::from_secs(5), &mut web).await {
            Ok(done) => done.context("stop Web console").and_then(|r| r),
            Err(_) => {
                web.abort();
                let _ = web.await;
                Err(anyhow::anyhow!("Web console did not drain before recovery"))
            }
        }
    };
    // The IPC client reaps each child, including retired generations.
    let plugins = runtime.close_plugins().await;
    let restore = if matches!(result, Ok(End::Restart)) {
        runtime.take_restore().await
    } else {
        None
    };
    if let Some(request) = restore {
        let lease = time::timeout(
            Duration::from_secs(15),
            account.close_for_restore(request.owner),
        )
        .await
        .context("Telegram shutdown timed out before recovery")??;
        web_closed?;
        plugins?;
        return Ok(Exit::Restore(request, lease));
    }
    let close = async {
        if let Ok(End::Switch(_, Some(owner))) = &result {
            return account.close_for_restore(*owner).await.map(drop);
        }
        account.close().await
    };
    let closed = time::timeout(Duration::from_secs(15), close)
        .await
        .context("Telegram connection shutdown timed out")
        .and_then(|r| r);
    let end = result?;
    if let End::Switch(selection, _) = end {
        if let Err(error) = web_closed.and(plugins).and(closed) {
            return Ok(Exit::SwitchFailed(selection, error));
        }
        return Ok(Exit::Switch(selection));
    }
    plugins?;
    closed?;
    Ok(if matches!(end, End::Restart) {
        runtime.record("Restarting account, plugins and Web interface");
        Exit::Restart
    } else {
        Exit::Stop
    })
}

fn print_startup_banner(
    account: &Account,
    identity: &str,
    (plugins, handlers, failures): (usize, usize, usize),
) {
    println!(
        r#"
    ____             __  __  ___      _     __
   / __ \__  _______/ /_/  |/  /___ _(_)___/ /
  / /_/ / / / / ___/ __/ /|_/ / __ `/ / __  /
 / _, _/ /_/ (__  ) /_/ /  / / /_/ / / /_/ /
/_/ |_|\__,_/____/\__/_/  /_/\__,_/_/\__,_/
"#
    );
    println!("  RustMaid {}", pagermaid_model::VERSION);
    let welcome = account
        .login_text("startup_welcome", "Welcome back, {name}")
        .replace("{name}", identity);
    let ready = account
        .login_text(
            "startup_plugins",
            "Plugins: {plugins}, handlers: {handlers}",
        )
        .replace("{plugins}", &plugins.to_string())
        .replace("{handlers}", &handlers.to_string());
    println!("  {welcome}\n  {ready}");
    if failures != 0 {
        let failed = account
            .login_text("startup_failures", "Plugins that failed to load: {count}")
            .replace("{count}", &failures.to_string());
        println!("  {failed}");
    }
    println!();
}

async fn consume(runtime: Arc<Runtime>, mut updates: mpsc::Receiver<Event>) -> Result<()> {
    let callbacks = runtime.worker_concurrency;
    let command_reserve = (callbacks / 8).max(1).min(callbacks - 1);
    let mut active = JoinSet::new();
    let mut priority = VecDeque::new();
    let mut ordinary = VecDeque::new();
    let mut monitor = time::interval(Duration::from_secs(10));
    monitor.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
    let mut recovery = JoinSet::new();
    loop {
        while active.len() < callbacks {
            let event = priority.pop_front().or_else(|| {
                (active.len() < callbacks - command_reserve)
                    .then(|| ordinary.pop_front())
                    .flatten()
            });
            let Some(event) = event else {
                break;
            };
            let app = runtime.clone();
            active.spawn(async move { app.dispatch_queued(event).await });
        }
        tokio::select! {
            update = updates.recv(), if ordinary.len() + priority.len() < QUEUED => {
                let Some(event) = update else { bail!("Telegram update stream closed"); };
                let urgent = event.outgoing || event.text.starts_with('/');
                let limit = if urgent { callbacks } else { callbacks - command_reserve };
                if active.len() < limit {
                    let app = runtime.clone();
                    active.spawn(async move { app.dispatch(event).await });
                } else {
                    // A conversation reply can release the very slot that its
                    // handlers are waiting for. Only routing waits in the FIFO.
                    let queue = if urgent { &mut priority } else { &mut ordinary };
                    queue.push_back(runtime.queue_update(event));
                }
            }
            Some(done) = active.join_next(), if !active.is_empty() => report(&runtime, "dispatch", done),
            Some(done) = recovery.join_next(), if !recovery.is_empty() => report(&runtime, "plugin recovery", done),
            _ = monitor.tick(), if recovery.is_empty() => {
                let app = runtime.clone();
                recovery.spawn(async move { app.recover_worker().await });
            }
        }
    }
}

fn report(runtime: &Runtime, operation: &str, result: Result<Result<()>, JoinError>) {
    match result {
        Ok(Ok(())) => {}
        Ok(Err(error)) => runtime.record(format!("{operation}: {error:#}")),
        Err(error) => runtime.record(format!("{operation}: {error}")),
    }
}

#[tokio::test]
#[ignore = "requires PAGERMAID_LEGACY_HOST and the pinned Python SDKs"]
async fn queued_reply_releases_the_only_callback_slot() -> Result<()> {
    use std::fs;
    let worker = std::env::var_os("PAGERMAID_LEGACY_HOST").context("set PAGERMAID_LEGACY_HOST")?;
    let root = tempfile::tempdir()?;
    let path = root.path();
    let instance = Instance::open(path)?;
    fs::write(
        path.join("data/config.yml"),
        "health: {worker_concurrency: 1}\n",
    )?;
    fs::write(
        path.join("plugins/waiter.py"),
        r#"import asyncio, pyrogram
from pathlib import Path
from pagermaid import bot

@bot.on_message()
async def wait(client, message):
    if message.text == "wait":
        for answer in ("first", "second"):
            pending = asyncio.create_task(client.listen(-123, timeout=20))
            await asyncio.sleep(0)
            Path(answer + ".ready").touch()
            received = await pending
            assert received.text == answer
        Path("released").touch()
    else:
        with open("routed", "a") as out:
            print(message.text, file=out)
"#,
    )?;
    let runtime = Runtime::open(
        instance,
        Some(Path::new(&worker)),
        Arc::new(crate::replay::Replay::new(None)?),
    )?;
    runtime.start_plugins().await?;
    assert_eq!(runtime.worker_concurrency, 1);
    let (tx, rx) = mpsc::channel(4);
    let consumer = tokio::spawn(consume(runtime.clone(), rx));
    let send = |id: i64, text: &str| {
        let event: Event = serde_json::from_value(serde_json::json!({
            "id":id,"chat_id":-123,"sender_id":42,"kind":"message","text":text
        }))
        .unwrap();
        tx.send(event)
    };
    let wait = |file: &'static str| async move {
        time::timeout(Duration::from_secs(10), async {
            while !path.join(file).exists() {
                time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .with_context(|| format!("waiting for {file}"))
    };
    send(1, "wait").await?;
    wait("first.ready").await?;
    send(2, "first").await?;
    wait("second.ready").await?;
    assert!(!path.join("routed").exists());
    send(3, "second").await?;
    wait("released").await?;
    time::timeout(Duration::from_secs(10), async {
        while runtime.health.snapshot()["updates_completed"] != 3 {
            time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    assert_eq!(
        fs::read_to_string(path.join("routed"))?
            .lines()
            .collect::<Vec<_>>(),
        ["first", "second"]
    );
    consumer.abort();
    assert!(consumer.await.unwrap_err().is_cancelled());
    runtime.close_plugins().await
}

#[cfg(unix)]
async fn shutdown_signal() -> Result<()> {
    use tokio::signal::unix::{signal, SignalKind};
    let mut term = signal(SignalKind::terminate())?;
    tokio::select! {
        result = tokio::signal::ctrl_c() => result?,
        _ = term.recv() => (),
    }
    Ok(())
}

#[cfg(not(unix))]
async fn shutdown_signal() -> Result<()> {
    tokio::signal::ctrl_c().await?;
    Ok(())
}
