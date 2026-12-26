//! Real generation lifecycle tests: never contact Telegram or a live plugin source.
use super::*;
use std::path::Path;
use std::time::Duration;

const SCHEDULED: &str = r#"
import asyncio, os, time, uuid
from pathlib import Path
from pagermaid import scheduler
from pagermaid.hook import Hook
from pagermaid.listener import listener
generation = uuid.uuid4().hex

def record(what):
    with open('lifecycle.trace','a') as f:
        print(os.getpid(), generation, what, file=f)

record('import')
async def tick():
    record('tick')

@Hook.load_success()
async def loaded():
    scheduler.add_job(tick, 'interval', seconds=.1, id='fixture-cron',
                      replace_existing=True, max_instances=1)
    record('loaded')
    if Path('hold-activation').exists():
        record('activation-held')
        while Path('hold-activation').exists():
            await asyncio.sleep(.02)
        record('activation-released')

@Hook.reload_preprocessor()
async def retire():
    if scheduler.get_job('fixture-cron'):
        scheduler.remove_job('fixture-cron')
    record('pre')
    if Path('hold-pre').exists():
        record('pre-held')
        while Path('hold-pre').exists():
            await asyncio.sleep(.02)

@Hook.on_shutdown()
async def shutdown():
    record('shutdown')

@listener(command='poke')
async def poke(message):
    record('poke')

@listener(command='release')
async def release(message):
    Path('hold-pre').unlink(missing_ok=True)
    record('released-pre')

def detached_io():
    record('thread-start')
    while not Path('release-thread').exists():
        time.sleep(.02)
    record('thread-end')

@listener(command='threadjob')
async def threadjob(message):
    asyncio.create_task(asyncio.to_thread(detached_io))
"#;

async fn wait_for(root: &Path, condition: impl Fn(&str) -> bool) -> Result<String> {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let trace = fs::read_to_string(root.join("lifecycle.trace")).unwrap_or_default();
            if condition(&trace) {
                return trace;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .context("waiting for lifecycle fixture")
}
fn count(trace: &str, label: &str) -> usize {
    trace
        .lines()
        .filter(|line| line.split_whitespace().last() == Some(label))
        .count()
}
fn id_event(id: i64, text: &str) -> Event {
    Event { id, ..event(text) }
}
fn configure(root: &Path, base: &str, language: &str) -> Result<()> {
    fs::write(root.join("data/config.yml"), format!(
        "application_language: {language}\ngit_source: '{base}/modify/'\nplugin_sources:\n  pyro: '{base}/pyro/'\n  modify: '{base}/modify/'\n"
    ))?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires rebuilt legacy host and both pinned Python SDKs"]
async fn scheduler_reload_handoff_and_failed_candidate_recovery() -> Result<()> {
    let host = std::env::var_os("PAGERMAID_LEGACY_HOST").context("set PAGERMAID_LEGACY_HOST")?;
    let root = tempfile::tempdir()?;
    let path = root.path();
    let instance = Instance::open(path)?;
    let (base, server) = serve(|path| match path {
        "/modify/list.json" | "/pyro/list.json" => Some(
            serde_json::to_vec(&json!({
                "list":[{"name":"broken_fixture","version":1,"supported":true,
                    "section":"fixture","maintainer":"fixture","size":"tiny"}]
            }))
            .unwrap(),
        ),
        "/modify/broken_fixture/main.py" => {
            Some(b"raise RuntimeError('rejected fixture')\n".to_vec())
        }
        _ => None,
    })
    .await?;
    configure(path, &base, "en")?;
    fs::write(path.join("plugins/scheduled.py"), SCHEDULED)?;
    let rpc = Arc::new(Mock::default());
    let runtime = Runtime::open(instance, Some(Path::new(&host)), rpc.clone())?;
    runtime.start_plugins().await?;
    let initial = runtime.generation().await?;
    let first = wait_for(path, |s| count(s, "tick") >= 1).await?;
    // Failed package candidate after old pre: old files and scheduling must
    // be restored in a new logical generation, within the same host.
    runtime
        .dispatch(id_event(51, ",apt install broken_fixture"))
        .await?;
    assert!(!path.join("plugins/broken_fixture.py").exists());
    let next = runtime.generation().await?;
    assert!(initial.extensions.shares_worker(&next.extensions));
    assert!(!Arc::ptr_eq(&initial.extensions, &next.extensions));
    let recovered = wait_for(path, |s| {
        count(s, "loaded") == 2 && count(s, "tick") > count(&first, "tick")
    })
    .await?;
    assert_eq!(count(&recovered, "pre"), 1);
    assert_eq!(count(&recovered, "shutdown"), 1);
    // An unrelated bad edit does not prevent the healthy jobs from reloading.
    fs::write(
        path.join("plugins/rejected_manual.py"),
        b"raise RuntimeError('bad manual edit')\n",
    )?;
    runtime.dispatch(id_event(52, ",reload")).await?;
    let continued = wait_for(path, |s| count(s, "tick") >= count(&recovered, "tick") + 2).await?;
    assert_eq!(count(&continued, "loaded"), 3, "{continued}");
    assert!(!Arc::ptr_eq(&next, &runtime.generation().await?));
    assert_eq!(runtime.issues().await[0]["plugin"], "rejected_manual");
    fs::remove_file(path.join("plugins/rejected_manual.py"))?;

    // The old pre-hook waits for another update. Admission must remain open
    // until a replacement actually validates.
    fs::write(path.join("hold-pre"), "")?;
    let app = runtime.clone();
    let reload = tokio::spawn(async move { app.dispatch(id_event(53, ",reload")).await });
    wait_for(path, |s| count(s, "pre-held") == 1).await?;
    runtime.dispatch(id_event(54, ",release")).await?;
    reload.await??;
    assert!(initial
        .extensions
        .shares_worker(&runtime.generation().await?.extensions));

    // A detached to_thread cancellation does not finish the actual thread.
    runtime.dispatch(id_event(55, ",threadjob")).await?;
    wait_for(path, |s| count(s, "thread-start") == 1).await?;
    fs::write(path.join("hold-activation"), "")?;
    let app = runtime.clone();
    let reload = tokio::spawn(async move { app.dispatch(id_event(56, ",reload")).await });
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(
        count(
            &fs::read_to_string(path.join("lifecycle.trace"))?,
            "activation-held"
        ),
        0
    );
    fs::write(path.join("release-thread"), "")?;
    let held = wait_for(path, |s| count(s, "activation-held") == 1).await?;
    assert!(held.find("thread-end").unwrap() < held.find("activation-held").unwrap());
    let app = runtime.clone();
    let incoming = tokio::spawn(async move { app.dispatch(id_event(57, ",poke")).await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        !incoming.is_finished(),
        "incoming event escaped the handoff gate"
    );
    fs::remove_file(path.join("hold-activation"))?;
    reload.await??;
    incoming.await??;
    let final_trace = wait_for(path, |s| {
        count(s, "activation-released") == 1 && count(s, "poke") == 1
    })
    .await?;
    let last_loaded = final_trace
        .lines()
        .rev()
        .find(|l| l.ends_with(" loaded"))
        .unwrap();
    let poke = final_trace.lines().find(|l| l.ends_with(" poke")).unwrap();
    assert_eq!(
        last_loaded.split_whitespace().nth(1),
        poke.split_whitespace().nth(1)
    );
    assert_eq!(
        final_trace
            .lines()
            .map(|l| l.split_whitespace().next().unwrap())
            .collect::<std::collections::HashSet<_>>()
            .len(),
        1
    );
    assert!(initial
        .extensions
        .shares_worker(&runtime.generation().await?.extensions));
    runtime.close_plugins().await?;
    server.abort();
    Ok(())
}

#[tokio::test]
#[ignore = "requires rebuilt legacy host and both pinned Python SDKs"]
async fn reload_clears_tasks_before_import_even_after_shared_module_changes() -> Result<()> {
    let host = std::env::var_os("PAGERMAID_LEGACY_HOST").context("set PAGERMAID_LEGACY_HOST")?;
    let root = tempfile::tempdir()?;
    let path = root.path();
    let instance = Instance::open(path)?;
    let file = path.join("plugins/patcher.py");
    fs::write(
        &file,
        r#"
import asyncio, math
from pathlib import Path
from pagermaid import scheduler
from pagermaid.listener import listener
from pagermaid.hook import Hook

async def work(label):
    Path(label + '-started').touch()
    try:
        await asyncio.Event().wait()
    finally:
        Path(label + '-cancelled').touch()

@Hook.load_success()
async def start():
    asyncio.create_task(work('background'))
    scheduler.add_job(work, 'date', args=['job'])

@listener(command='patch')
async def patch(message):
    math.sqrt = lambda value: value
"#,
    )?;
    let runtime = Runtime::open(instance, Some(Path::new(&host)), Arc::new(Mock::default()))?;
    runtime.start_plugins().await?;
    let old = runtime.generation().await?;
    runtime.dispatch(id_event(60, ",patch")).await?;
    wait_for(path, |_| {
        path.join("job-started").exists() && path.join("background-started").exists()
    })
    .await?;
    fs::write(
        file,
        r#"
import math
from pathlib import Path
assert Path('job-cancelled').exists() and Path('background-cancelled').exists()
math.sqrt = lambda value: value
from pagermaid.listener import listener
@listener(command='fresh')
async def fresh(message): pass
"#,
    )?;
    runtime.dispatch(id_event(61, ",reload")).await?;
    let new = runtime.generation().await?;
    assert!(old.extensions.shares_worker(&new.extensions));
    assert!(new.issues.is_empty(), "{:?}", new.issues);
    assert!(!new.registrations.iter().any(|r| r["command"] == "patch"));
    assert_eq!(
        new.registrations
            .iter()
            .filter(|r| r["command"] == "fresh" && r["kind"] == "message")
            .count(),
        1
    );
    runtime.close_plugins().await
}

#[tokio::test]
#[ignore = "requires rebuilt legacy host and pinned SDKs"]
async fn batch_install_keeps_good_plugins_and_restores_only_failed_targets() -> Result<()> {
    let host = std::env::var_os("PAGERMAID_LEGACY_HOST").context("select rebuilt worker")?;
    for replace in [false, true] {
        let root = tempfile::tempdir()?;
        let path = root.path();
        let instance = Instance::open(path)?;
        let (base, server) = serve(|url| match url {
            "/modify/list.json" => {
                let rows = ["first", "bad", "second"].map(|name| json!({
                    "name": name, "version": 2, "supported": true, "section": "fixture",
                    "maintainer": "fixture", "size": "tiny"
                }));
                Some(serde_json::to_vec(&json!({"list":rows})).unwrap())
            }
            "/modify/bad/main.py" => Some(b"raise RuntimeError('bad plugin')\n".to_vec()),
            "/modify/first/main.py" | "/modify/second/main.py" => {
                let name = url.split('/').nth(2).unwrap();
                Some(format!(
                    "from pagermaid.listener import listener\n@listener(command='{name}')\nasync def cmd(message):\n    with open('calls', 'a') as f: print('{name}', file=f)\n"
                ).into_bytes())
            }
            _ => None,
        }).await?;
        configure(path, &base, "en")?;
        let bad = path.join("plugins/bad.py");
        let versions = path.join("plugins/version.json");
        let origins = path.join("data/plugin_catalog_sources.json");
        let prior = "from pagermaid.listener import listener\n@listener(command='prior')\nasync def prior(message): pass\n";
        if replace {
            fs::write(&bad, prior)?;
            fs::write(&versions, br#"{"bad":1}"#)?;
            fs::write(
                &origins,
                serde_json::to_vec(
                    &json!({"bad":{"dialect":"modify","url":format!("{base}/modify/")}}),
                )?,
            )?;
        }
        let rpc = Arc::new(Mock::default());
        let runtime = Runtime::open(instance, Some(Path::new(&host)), rpc.clone())?;
        runtime.start_plugins().await?;
        runtime
            .dispatch(id_event(81, ",apt install first bad second"))
            .await?;
        let receipt = rpc.0.lock().unwrap().last().unwrap().text.clone();
        let lang = runtime.builtins.services().language()?;
        assert!(
            receipt.contains(&format!(
                "{}: first, second",
                lang.text("apt_install_success", "Installed")
            )),
            "{receipt}"
        );
        assert!(
            receipt.contains(&format!(
                "{}: bad",
                lang.text("apt_plugin_failed", "Failed")
            )),
            "{receipt}"
        );
        let versions: Value = serde_json::from_slice(&fs::read(versions)?)?;
        let origins: Value = serde_json::from_slice(&fs::read(origins)?)?;
        for name in ["first", "second"] {
            assert_eq!(versions[name], 2.0);
            assert_eq!(origins[name]["dialect"], "modify");
        }
        assert_eq!(bad.exists(), replace);
        assert_eq!(origins.get("bad").is_some(), replace);
        if replace {
            assert_eq!(fs::read_to_string(&bad)?, prior);
            assert_eq!(versions["bad"].as_f64(), Some(1.0));
        } else {
            assert!(versions.get("bad").is_none());
        }
        assert_eq!(
            runtime
                .registered()
                .await
                .iter()
                .any(|r| r["command"] == "prior"),
            replace
        );
        runtime.dispatch(id_event(82, ",first")).await?;
        runtime.dispatch(id_event(83, ",second")).await?;
        assert_eq!(
            fs::read_to_string(path.join("calls"))?
                .lines()
                .collect::<Vec<_>>(),
            ["first", "second"]
        );
        assert!(runtime.issues().await.is_empty());
        runtime.close_plugins().await?;
        server.abort();
    }
    Ok(())
}
