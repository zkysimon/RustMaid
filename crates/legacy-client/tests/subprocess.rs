//! This integration-test executable doubles as the worker fixture. The client
//! launches the same binary using its production --root entry point on every OS.

mod fixture;

use std::env;
use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::future::{pending, Future};
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use pagermaid_legacy_client::{
    ClientError, LegacyClient, Propagation, ReloadPhase, StartupIssue, Timeouts, WorkerStartup,
};
use pagermaid_model::{Action, Event};
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::sync::Notify;
use tokio::time::{sleep, timeout};

fn main() {
    let mut args = env::args_os().skip(1);
    if args.next().as_deref() == Some(OsStr::new("--root")) {
        let path = args.next().expect("--root argument");
        assert!(args.next().is_none());
        fixture::run(Path::new(&path));
        return;
    }
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            case(
                "healthy registrations with a startup issue",
                partial_startup(),
            )
            .await;
            case(
                "malformed and oversized startup issues",
                startup_issue_limits(),
            )
            .await;
            case(
                "shared interpreter keeps generation RPC endpoints distinct",
                generation_endpoints(),
            )
            .await;
            case(
                "slow generation retirement never terminates the successor",
                slow_generation_retirement(),
            )
            .await;

            case("a slow pre-hook leaves the predecessor serving", slow_pre()).await;
            case(
                "negotiated plugin unload and uncertain receipts",
                plugin_unload(),
            )
            .await;
            case(
                "negotiated reconcile, stale plans and malformed receipts",
                plugin_reconcile(),
            )
            .await;
            case(
                "global reconcile receipt fencing and cancellation",
                plugin_reconcile_all(),
            )
            .await;
            case("duplex dispatch, RPC and fragmented frames", duplex()).await;
            case(
                "matched alias and conversation observation",
                matched_conversation(),
            )
            .await;
            case(
                "cancellation, disconnect and reload",
                cancellation_and_reload(),
            )
            .await;
            case(
                "packet identity for identical deliveries",
                packet_identity(),
            )
            .await;
            case("long commands answer the watchdog", responsive_commands()).await;
            case("heartbeat behind a partial pipe write", queued_heartbeat()).await;
            case("burst admission, observation and cancellation", burst()).await;
            case("heartbeat with all callback slots occupied", saturation()).await;
            case("missed heartbeat reaps the generation", frozen_worker()).await;
            case("RPC capacity", rpc_capacity()).await;
            case("cancel only unstarted RPCs", cancel_queued_rpcs()).await;
            case("callback cancellation receipts", cancellation_receipts()).await;
            case("deadlines and protocol failures", deadlines_and_failures()).await;
            case(
                "shutdown and cancelled startup",
                shutdown_and_startup_cancellation(),
            )
            .await;
        });
}

async fn case(name: &str, test: impl Future<Output = ()>) {
    timeout(Duration::from_secs(30), test)
        .await
        .unwrap_or_else(|_| panic!("test timed out: {name}"));
    println!("test {name} ... ok");
}

fn root(mode: &str) -> TempDir {
    let root = tempfile::Builder::new()
        .prefix("legacy worker ")
        .tempdir()
        .unwrap();
    std::fs::write(root.path().join("mode"), mode).unwrap();
    root
}

fn event(id: i64) -> Event {
    serde_json::from_value(json!({
        "id":id, "chat_id":-10012345678_i64, "sender_id":42, "topic_id":7,
        "text":"line one\nline two", "kind":"edited", "raw":{"users":["AA=="]}
    }))
    .unwrap()
}

fn limits() -> Timeouts {
    Timeouts {
        dispatch: Duration::from_secs(10),
        shutdown: Duration::from_millis(150),
        ..Timeouts::default()
    }
}

async fn start<F, Fut>(
    root: &TempDir,
    timeouts: Timeouts,
    invoke: F,
) -> Result<LegacyClient, ClientError>
where
    F: Fn(Action) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<Value, String>> + Send + 'static,
{
    LegacyClient::start_with_timeouts(env::current_exe().unwrap(), root.path(), timeouts, invoke)
        .await
}

async fn generation_endpoints() {
    let setup = root("generation-endpoints");
    let old = start(&setup, limits(), |_| async { Ok(json!("old")) })
        .await
        .unwrap();
    let next = old
        .stage_generation(limits().shutdown, |_| async { Ok(json!("new")) })
        .await
        .unwrap()
        .expect("negotiated generation");
    // Both generations have the same local handler ID and event.
    let update = event(1);
    let (a, b) = tokio::join!(
        old.dispatch("plugin", "0", &update),
        next.dispatch("plugin", "0", &update)
    );
    assert!(a.is_ok() && b.is_ok());
    old.shutdown().await.unwrap();
    assert!(old.is_closed());
    next.heartbeat(Duration::from_secs(2)).await.unwrap();
    next.shutdown().await.unwrap();
}

async fn slow_generation_retirement() {
    let setup = root("slow-generation-retirement");
    let old = start(&setup, limits(), unused).await.unwrap();
    let next = old
        .stage_generation(limits().shutdown, unused)
        .await
        .unwrap()
        .unwrap();
    assert!(old.shares_process(&next));
    assert!(matches!(
        old.shutdown().await,
        Err(ClientError::Timeout("retiring previous generation"))
    ));
    assert!(next.pending_retirements());
    assert!(!next.is_closed());
    next.heartbeat(Duration::from_secs(2)).await.unwrap();
    timeout(Duration::from_secs(2), async {
        while next.pending_retirements() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(!next.is_closed());
    next.shutdown().await.unwrap();
}

async fn plugin_unload() {
    let old_root = root("ready-file");
    std::fs::write(
        old_root.path().join("ready.json"),
        b"{\"type\":\"ready\",\"registrations\":[]}\n",
    )
    .unwrap();
    let old = start(&old_root, limits(), unused).await.unwrap();
    assert!(!old.plan_unload("plugin").await.unwrap());
    assert!(!old.commit_unload("plugin").await.unwrap());
    old.shutdown().await.unwrap();

    for mode in [
        "unload-agree",
        "unload-reject",
        "unload-malformed",
        "unload-abandon",
    ] {
        let setup = root(mode);
        let client = start(&setup, limits(), unused).await.unwrap();
        assert!(client.plan_unload("plugin").await.unwrap());
        if mode == "unload-abandon" {
            let cloned = client.clone();
            let commit = tokio::spawn(async move { cloned.commit_unload("plugin").await });
            while !setup.path().join("commit_received").exists() {
                sleep(Duration::from_millis(10)).await;
            }
            commit.abort();
            assert!(commit.await.unwrap_err().is_cancelled());
            assert!(client.is_closed());
        } else {
            let receipt = client.commit_unload("plugin").await;
            if mode == "unload-malformed" {
                assert!(receipt.is_err());
                assert!(client.is_closed());
            } else {
                assert_eq!(receipt.unwrap(), mode == "unload-agree");
                assert!(!client.is_closed());
                assert!(client.dispatch("plugin", "after", &event(1)).await.is_ok());
            }
        }
        client.shutdown().await.unwrap();
    }
}

async fn plugin_reconcile() {
    let old_root = root("ready-file");
    std::fs::write(
        old_root.path().join("ready.json"),
        b"{\"type\":\"ready\",\"registrations\":[]}\n",
    )
    .unwrap();
    let old = start(&old_root, limits(), unused).await.unwrap();
    assert!(old.plan_reconcile("plugin").await.unwrap().is_none());
    assert!(!old.commit_reconcile("plugin").await.unwrap());
    old.shutdown().await.unwrap();
    for mode in [
        "reconcile-agree",
        "reconcile-reject",
        "reconcile-unsupported",
        "reconcile-plan-error",
        "reconcile-wrong-token",
        "reconcile-commit-malformed",
        "reconcile-abandon",
        "reconcile-cancel-plan",
    ] {
        let setup = root(mode);
        let client = start(&setup, limits(), unused).await.unwrap();
        if mode == "reconcile-cancel-plan" {
            let cloned = client.clone();
            let task = tokio::spawn(async move { cloned.plan_reconcile("plugin").await });
            while !setup.path().join("plan_received").exists() {
                sleep(Duration::from_millis(10)).await;
            }
            task.abort();
            assert!(task.await.unwrap_err().is_cancelled());
            assert!(!client.commit_reconcile("plugin").await.unwrap());
            std::fs::write(setup.path().join("resume"), []).unwrap();
            client.heartbeat(Duration::from_secs(5)).await.unwrap();
        }
        let plan = client.plan_reconcile("plugin").await;
        if mode == "reconcile-wrong-token" {
            assert!(plan.is_err());
        } else if mode == "reconcile-unsupported" {
            assert!(plan.unwrap().is_none());
            assert!(!client.commit_reconcile("plugin").await.unwrap());
        } else if mode == "reconcile-plan-error" {
            assert!(matches!(plan, Err(ClientError::Remote(_))));
            assert!(!client.is_closed());
            assert!(!client.commit_reconcile("plugin").await.unwrap());
        } else {
            let snapshot = plan.unwrap().unwrap();
            assert_eq!(snapshot.registrations[0].handler, "99");
            assert_eq!(
                snapshot.registrations[0].command.as_deref(),
                Some("updated")
            );
            assert!(snapshot.issues.is_empty());
            if mode == "reconcile-abandon" {
                let cloned = client.clone();
                let task = tokio::spawn(async move { cloned.commit_reconcile("plugin").await });
                while !setup.path().join("commit_received").exists() {
                    sleep(Duration::from_millis(10)).await;
                }
                task.abort();
                assert!(task.await.unwrap_err().is_cancelled());
                assert!(client.is_closed());
            } else {
                let committed = client.commit_reconcile("plugin").await;
                if mode == "reconcile-commit-malformed" {
                    assert!(committed.is_err());
                    assert!(client.is_closed());
                } else {
                    assert_eq!(committed.unwrap(), mode != "reconcile-reject");
                    assert!(!client.commit_reconcile("plugin").await.unwrap());
                }
            }
        }
        if !matches!(
            mode,
            "reconcile-wrong-token" | "reconcile-commit-malformed" | "reconcile-abandon"
        ) {
            assert!(client.dispatch("plugin", "after", &event(1)).await.is_ok());
        }
        client.shutdown().await.unwrap();
    }
}

async fn plugin_reconcile_all() {
    let old_root = root("ready-file");
    std::fs::write(
        old_root.path().join("ready.json"),
        b"{\"type\":\"ready\",\"registrations\":[]}\n",
    )
    .unwrap();
    let old = start(&old_root, limits(), unused).await.unwrap();
    assert!(old.plan_reconcile_all().await.unwrap().is_none());
    assert!(!old.commit_reconcile_all().await.unwrap());
    old.shutdown().await.unwrap();
    for mode in [
        "global-agree",
        "global-reject",
        "global-error",
        "global-unsupported",
        "global-malformed",
        "global-abandon",
        "global-scope",
    ] {
        let setup = root(mode);
        let client = start(&setup, limits(), unused).await.unwrap();
        let planned = client.plan_reconcile_all().await;
        match mode {
            "global-error" => {
                assert!(matches!(planned, Err(ClientError::Remote(_))));
                assert!(!client.commit_reconcile_all().await.unwrap());
            }
            "global-unsupported" => {
                assert!(planned.unwrap().is_none());
                assert!(!client.commit_reconcile_all().await.unwrap());
            }
            _ => {
                assert!(planned.unwrap().unwrap().registrations.is_empty());
                if mode == "global-scope" {
                    assert!(!client.commit_reconcile("plugin").await.unwrap());
                    assert!(!client.commit_reconcile_all().await.unwrap());
                } else if mode == "global-abandon" {
                    let clone = client.clone();
                    let commit = tokio::spawn(async move { clone.commit_reconcile_all().await });
                    while !setup.path().join("commit_received").exists() {
                        sleep(Duration::from_millis(10)).await;
                    }
                    commit.abort();
                    assert!(commit.await.unwrap_err().is_cancelled());
                    assert!(client.is_closed());
                } else {
                    let receipt = client.commit_reconcile_all().await;
                    if mode == "global-malformed" {
                        assert!(receipt.is_err());
                        assert!(client.is_closed());
                    } else {
                        assert_eq!(receipt.unwrap(), mode == "global-agree");
                        assert!(!client.commit_reconcile_all().await.unwrap());
                    }
                }
            }
        }
        if !matches!(mode, "global-abandon" | "global-malformed") {
            assert!(client.dispatch("plugin", "after", &event(1)).await.is_ok());
        }
        client.shutdown().await.unwrap();
    }
}

async fn unused(_: Action) -> Result<Value, String> {
    panic!("unexpected RPC")
}

fn dispatch(
    client: &LegacyClient,
    handler: &'static str,
    id: i64,
) -> tokio::task::JoinHandle<Result<pagermaid_legacy_client::DispatchResult, ClientError>> {
    let client = client.clone();
    tokio::spawn(async move { client.dispatch("plugin", handler, &event(id)).await })
}

fn command_event(id: i64) -> Event {
    Event {
        kind: "message".into(),
        outgoing: true,
        text: ".ping".into(),
        ..event(id)
    }
}

fn command(
    client: &LegacyClient,
    id: i64,
    budget: Option<Duration>,
) -> tokio::task::JoinHandle<Result<pagermaid_legacy_client::DispatchResult, ClientError>> {
    let client = client.clone();
    tokio::spawn(async move {
        client
            .dispatch_packet_with_timeout(
                "plugin",
                "0",
                &command_event(id),
                Some("."),
                Some("ping"),
                id as u64,
                budget,
            )
            .await
    })
}

async fn marker(path: &Path, name: &str) {
    timeout(Duration::from_secs(5), async {
        while !path.join(name).is_file() {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("missing worker marker {name}"));
}

async fn partial_startup() {
    let root = root("startup-issue");
    let invocations = Arc::new(AtomicUsize::new(0));
    let client = start(&root, limits(), {
        let invocations = invocations.clone();
        move |action| {
            assert_eq!(action.op, "send");
            let count = invocations.fetch_add(1, Ordering::SeqCst) + 1;
            async move { Ok(json!(count)) }
        }
    })
    .await
    .unwrap();

    let issues: &[StartupIssue] = client.issues();
    assert_eq!(
        serde_json::to_value(issues).unwrap(),
        json!([{
            "family":"legacy","plugin":"broken","error":"ImportError: missing dependency\n  in broken.py"
        }])
    );
    // Older --root workers advertise registrations but do not accept lifecycle frames.
    client.reload_phase(ReloadPhase::ReloadPre).await.unwrap();
    let routes = client.registrations();
    assert_eq!(routes.len(), 2);
    assert!(routes.iter().all(|row| row.plugin == "plugin"));
    let command = routes
        .iter()
        .find(|row| row.command.as_deref() == Some("ping"))
        .unwrap();
    let result = client
        .dispatch(&command.plugin, &command.handler, &command_event(42))
        .await
        .unwrap();
    assert!(result.actions.is_empty());
    client.shutdown().await.unwrap();
    assert_eq!(invocations.load(Ordering::SeqCst), 1);
    assert!(root.path().join("eof").is_file());
}

async fn slow_pre() {
    let root = root("slow-pre");
    let client = start(
        &root,
        Timeouts {
            startup: Duration::from_secs(1),
            ..limits()
        },
        unused,
    )
    .await
    .unwrap();
    assert_eq!(
        client.reload_phase(ReloadPhase::ReloadPre).await,
        Err(ClientError::Timeout("lifecycle hook")),
    );
    assert_eq!(
        client.reload_phase(ReloadPhase::ReloadPre).await,
        Err(ClientError::Busy)
    );
    let live = client
        .dispatch("plugin", "still-active", &event(1))
        .await
        .unwrap();
    assert_eq!(live.actions, [event(1).response("ok")]);
    client.reload_phase(ReloadPhase::ReloadPre).await.unwrap();
    client.shutdown().await.unwrap();
}

async fn report(root: &TempDir, issues: Value) -> Result<LegacyClient, ClientError> {
    let mut file = File::create(root.path().join("ready.json")).unwrap();
    serde_json::to_writer(
        &mut file,
        &json!({"type":"ready","registrations":[],"issues":issues}),
    )
    .unwrap();
    file.write_all(b"\n").unwrap();
    drop(file);
    start(root, limits(), unused).await
}

async fn startup_issue_limits() {
    let root = root("ready-file");
    let empty = report(&root, json!([])).await.unwrap();
    assert!(empty.issues().is_empty());
    empty.shutdown().await.unwrap();

    let mut entries: Vec<_> = (0..4096)
        .map(
            |id| json!({"family":"legacy","plugin":format!("broken-{id}"),"error":"import failed"}),
        )
        .collect();
    entries[0]["plugin"] = "p".repeat(1024).into();
    entries[0]["error"] = "e".repeat(16 * 1024).into();
    let bounded = report(&root, Value::Array(entries.clone())).await.unwrap();
    assert_eq!(bounded.issues().len(), 4096);
    assert_eq!(bounded.issues()[0].plugin.len(), 1024);
    assert_eq!(bounded.issues()[0].error.len(), 16 * 1024);
    assert_eq!(bounded.issues().last().unwrap().plugin, "broken-4095");
    bounded.shutdown().await.unwrap();
    entries.push(json!({"family":"legacy","plugin":"one-more","error":"import failed"}));
    for (label, invalid) in [
        ("null list", Value::Null),
        ("object list", json!({})),
        ("positional row", json!([["legacy", "broken", "error"]])),
        (
            "missing field",
            json!([{"family":"legacy","plugin":"broken"}]),
        ),
        (
            "wrong family",
            json!([{"family":"native","plugin":"broken","error":"x"}]),
        ),
        (
            "null ID",
            json!([{"family":"legacy","plugin":null,"error":"x"}]),
        ),
        (
            "blank ID",
            json!([{"family":"legacy","plugin":" ","error":"x"}]),
        ),
        (
            "blank error",
            json!([{"family":"legacy","plugin":"broken","error":"\n"}]),
        ),
        (
            "oversized ID",
            json!([{"family":"legacy","plugin":"p".repeat(1025),"error":"x"}]),
        ),
        (
            "oversized error",
            json!([{"family":"legacy","plugin":"broken","error":"e".repeat(16 * 1024 + 1)}]),
        ),
        ("too many rows", Value::Array(entries)),
    ] {
        assert!(
            matches!(report(&root, invalid).await, Err(ClientError::Protocol(_))),
            "{label}"
        );
    }
    for frame in [
        r#"{"type":"ready","registrations":[],"issues":[{"family":"legacy","plugin":"a","plugin":"b","error":"x"}]}"#,
        r#"["ready",[],[]]"#,
    ] {
        std::fs::write(root.path().join("ready.json"), format!("{frame}\n")).unwrap();
        assert!(matches!(
            start(&root, limits(), unused).await,
            Err(ClientError::Protocol(_))
        ));
    }
    let huge = json!([{"family":"legacy","plugin":"broken","error":"x".repeat(16 * 1024 * 1024)}]);
    assert!(matches!(
        report(&root, huge).await,
        Err(ClientError::FrameTooLarge)
    ));
}

async fn duplex() {
    let root = root("duplex");
    let path = root.path().to_owned();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let client = start(&root, limits(), {
        let entered = entered.clone();
        let release = release.clone();
        move |action| {
            let entered = entered.clone();
            let release = release.clone();
            let path = path.clone();
            async move {
                assert_eq!(action.chat_id, -42);
                match action.op.as_str() {
                    "hold" => {
                        entered.notify_one();
                        release.notified().await;
                        Ok(json!({"tl":"AA=="}))
                    }
                    "reject" => Err("denied".into()),
                    "drain" => {
                        // The worker is holding the dispatch pipe half read.
                        std::fs::write(path.join("drain"), []).unwrap();
                        Ok(Value::Null)
                    }
                    other => panic!("unexpected RPC {other}"),
                }
            }
        }
    })
    .await
    .unwrap();
    assert!(client.issues().is_empty(), "old worker omitted issues");
    let regs = client.registrations();
    assert_eq!(regs.len(), 2);
    assert_eq!(regs[0].command.as_deref(), Some("ping"));
    assert_eq!(regs[0].aliases, ["pong"]);
    assert!(!regs[0].sudo);
    assert_eq!(regs[0].priority, -3);
    assert_eq!(regs[1].command, None);

    let slow = dispatch(&client, "slow", 1);
    entered.notified().await;
    let mut large = event(2);
    large.text = "abcdef\n".repeat(180_000);
    let fast = client.dispatch("plugin", "fast", &large).await.unwrap();
    assert_eq!(fast.actions, [event(2).response("fast")]);
    assert!(!fast.stop);
    release.notify_one();
    let slow = slow.await.unwrap().unwrap();
    assert!(slow.actions.is_empty());
    assert_eq!(slow.propagation, Some(Propagation::Stop));
    assert!(slow.stop);
    assert_eq!(
        client.dispatch("plugin", "error", &event(3)).await,
        Err(ClientError::Remote("plugin raised".into()))
    );

    // Reading pauses halfway through a JSON frame while another dispatch writes.
    let first = dispatch(&client, "partial", 4);
    marker(root.path(), "partial").await;
    assert!(client.observe(&event(5)).await.unwrap().actions.is_empty());
    assert_eq!(
        first.await.unwrap().unwrap().actions,
        [event(4).response("partial")]
    );
    client.shutdown().await.unwrap();
    assert!(root.path().join("eof").is_file());
}

async fn matched_conversation() {
    let root = root("matched");
    let client = start(&root, limits(), unused).await.unwrap();
    let mut command = event(20);
    command.kind = "message".into();
    command.outgoing = true;
    command.text = "👩‍💻!PoNg  next\nline".into();

    for (prefix, spelling) in [(Some("👩‍💻!"), None), (None, Some("PoNg"))] {
        assert!(matches!(
            client
                .dispatch_matched("plugin", "0", &command, prefix, spelling)
                .await,
            Err(ClientError::Protocol(_))
        ));
    }
    let matched = tokio::spawn({
        let client = client.clone();
        let command = command.clone();
        async move {
            client
                .dispatch_matched("plugin", "0", &command, Some("👩‍💻!"), Some("PoNg"))
                .await
        }
    });
    marker(root.path(), "waiting").await;
    let mut reply = event(21);
    reply.kind = "message".into();
    reply.text = "conversation reply".into();
    assert!(client.observe(&reply).await.unwrap().actions.is_empty());
    assert_eq!(
        matched.await.unwrap().unwrap().actions,
        [command.response(&reply.text)]
    );
    assert!(client
        .dispatch("plugin", "1", &reply)
        .await
        .unwrap()
        .actions
        .is_empty());
    client.shutdown().await.unwrap();
    assert!(root.path().join("eof").is_file());
}

async fn packet_identity() {
    let root = root("packets");
    let sends = Arc::new(AtomicUsize::new(0));
    let client = start(&root, limits(), {
        let sends = sends.clone();
        move |action| {
            assert_eq!(action.op, "send");
            let count = sends.fetch_add(1, Ordering::SeqCst) + 1;
            async move { Ok(json!(count)) }
        }
    })
    .await
    .unwrap();

    for packet_id in [0, u64::MAX] {
        let mut delivery = event(42);
        delivery.text = "!!PoNg".into();
        delivery.outgoing = true;
        let observed = client.observe_packet(&delivery, packet_id).await.unwrap();
        assert!(observed.actions.is_empty());
        let (command, listener) = tokio::join!(
            client.dispatch_packet(
                "plugin",
                "0",
                &delivery,
                Some("!!"),
                Some("PoNg"),
                packet_id
            ),
            client.dispatch_packet("plugin", "1", &delivery, None, None, packet_id),
        );
        let command = command.unwrap();
        let listener = listener.unwrap();
        assert!(command.stop && !listener.stop);
        assert!(command.actions.is_empty() && listener.actions.is_empty());
    }
    client.shutdown().await.unwrap();
    assert_eq!(sends.load(Ordering::SeqCst), 2);
    assert!(root.path().join("eof").is_file());
}

async fn cancellation_and_reload() {
    let root = root("cancel");
    let count = Arc::new(AtomicUsize::new(0));
    let invoke = {
        let count = count.clone();
        move |action: Action| {
            assert_eq!(action.op, "send");
            let sequence = count.fetch_add(1, Ordering::SeqCst) + 1;
            async move { Ok(json!(sequence)) }
        }
    };
    let old = start(&root, limits(), invoke.clone()).await.unwrap();
    let abandoned = dispatch(&old, "abandon", 1);
    marker(root.path(), "acknowledged").await;
    abandoned.abort();
    assert!(abandoned.await.unwrap_err().is_cancelled());
    assert_eq!(
        old.dispatch("plugin", "next", &event(2))
            .await
            .unwrap()
            .actions,
        [event(2).response("next")]
    );
    // This dispatch has an acknowledged side effect but loses its final result.
    assert!(matches!(
        old.dispatch("plugin", "crash", &event(3)).await,
        Err(ClientError::Transport(_))
    ));
    old.shutdown().await.unwrap();
    assert_eq!(count.load(Ordering::SeqCst), 2);

    std::fs::write(root.path().join("mode"), "reload").unwrap();
    let new = start(&root, limits(), invoke).await.unwrap();
    assert!(matches!(
        old.dispatch("plugin", "stale", &event(1)).await,
        Err(ClientError::Closed)
    ));
    assert!(new
        .dispatch("plugin", "fresh", &event(4))
        .await
        .unwrap()
        .actions
        .is_empty());
    assert_eq!(count.load(Ordering::SeqCst), 3);
    new.shutdown().await.unwrap();
    assert!(root.path().join("eof").is_file());
}

async fn responsive_commands() {
    let root = root("awaiting-commands");
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let mut timeouts = limits();
    timeouts.dispatch = Duration::from_millis(100);
    let client = start(&root, timeouts, {
        let entered = entered.clone();
        let release = release.clone();
        move |action| {
            assert_eq!(action.op, "hold");
            let entered = entered.clone();
            let release = release.clone();
            async move {
                entered.notify_one();
                release.notified().await;
                Ok(json!("done"))
            }
        }
    })
    .await
    .unwrap();

    let long = command(&client, 1, Some(Duration::from_secs(3600)));
    let unlimited = command(&client, 2, None);
    entered.notified().await;
    sleep(2 * timeouts.dispatch).await;
    client.heartbeat(Duration::from_secs(2)).await.unwrap();
    assert!(!long.is_finished() && !unlimited.is_finished());
    release.notify_one();
    assert_eq!(
        long.await.unwrap().unwrap().actions,
        [command_event(1).response("done")]
    );
    assert_eq!(
        unlimited.await.unwrap().unwrap().actions,
        [command_event(2).response("done")]
    );
    client.shutdown().await.unwrap();
    assert!(root.path().join("eof").is_file());
}

async fn queued_heartbeat() {
    let root = root("queued-heartbeat");
    let client = start(&root, limits(), unused).await.unwrap();
    let large = tokio::spawn({
        let client = client.clone();
        async move {
            let mut update = event(1);
            update.text = "x".repeat(4 * 1024 * 1024);
            client.dispatch("plugin", "large", &update).await
        }
    });
    marker(root.path(), "prefix-read").await;

    let update = event(2);
    let queued = client.dispatch("plugin", "queued", &update);
    let budget = Duration::from_millis(400);
    let probe = client.heartbeat(budget);
    tokio::pin!(queued, probe);
    // Submit both requests behind the unfinished line, then keep the pipe
    // blocked for longer than the probe's reply budget.
    tokio::select! {
        biased;
        result = &mut queued => panic!("queued dispatch completed early: {result:?}"),
        result = &mut probe => panic!("unsent heartbeat completed early: {result:?}"),
        _ = sleep(2 * budget) => {}
    }
    std::fs::write(root.path().join("drain"), []).unwrap();
    probe.await.unwrap();
    large.await.unwrap().unwrap();
    queued.await.unwrap();
    client.shutdown().await.unwrap();
    assert!(root.path().join("eof").is_file());
}

async fn frozen_worker() {
    for cancel_probe in [false, true] {
        let root = root("frozen");
        let sends = Arc::new(AtomicUsize::new(0));
        let client = start(&root, limits(), {
            let sends = sends.clone();
            move |action| {
                assert_eq!(action.op, "send");
                let count = sends.fetch_add(1, Ordering::SeqCst) + 1;
                async move { Ok(json!(count)) }
            }
        })
        .await
        .unwrap();
        let work = command(&client, 7, None);
        marker(root.path(), "sent").await;
        let watchdog = tokio::spawn({
            let client = client.clone();
            async move { client.heartbeat(Duration::from_millis(500)).await }
        });
        if cancel_probe {
            marker(root.path(), "ping-received").await;
            watchdog.abort();
            assert!(watchdog.await.unwrap_err().is_cancelled());
        } else {
            assert_eq!(
                watchdog.await.unwrap(),
                Err(ClientError::Timeout("heartbeat"))
            );
            assert_worker_exited(root.path());
        }

        assert_eq!(work.await.unwrap(), Err(ClientError::Timeout("heartbeat")));
        assert!(client.is_closed());
        assert_eq!(
            client.heartbeat(Duration::from_secs(1)).await,
            Err(ClientError::Timeout("heartbeat"))
        );
        assert_worker_exited(root.path());
        client.shutdown().await.unwrap();
        assert_eq!(sends.load(Ordering::SeqCst), 1);
    }
}

async fn limited(root: &TempDir, concurrency: usize) -> LegacyClient {
    LegacyClient::start_with_concurrency(
        env::current_exe().unwrap(),
        root.path(),
        limits(),
        WorkerStartup::Initial,
        concurrency,
        unused,
    )
    .await
    .unwrap()
}

async fn waiting(client: &LegacyClient, count: usize) {
    timeout(Duration::from_secs(3), async {
        while client.load()["callbacks"]["waiting"] != count {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("expected queued callbacks");
}

async fn burst() {
    let root = root("burst");
    let client = limited(&root, 32).await;
    let held: Vec<_> = (1..=32).map(|id| command(&client, id, None)).collect();
    marker(root.path(), "full").await;
    // Start all 96 calls while the first wave is waiting on a conversation.
    let mut calls = Vec::new();
    for id in 33..=128 {
        let copy = client.clone();
        calls.push(tokio::spawn(async move {
            let name = format!("plugin{}", id % 5);
            copy.dispatch_packet(&name, "burst", &event(id), None, None, id as u64)
                .await
        }));
    }
    waiting(&client, 96).await;
    assert_eq!(
        calls.iter().filter(|call| call.is_finished()).count(),
        0,
        "callbacks rejected before a slot was available"
    );
    let queued = command(&client, 201, Some(Duration::from_millis(100)));
    assert_eq!(
        queued.await.unwrap(),
        Err(ClientError::Timeout("dispatch queue"))
    );
    let abandoned = command(&client, 202, None);
    waiting(&client, 97).await;
    abandoned.abort();
    assert!(abandoned.await.unwrap_err().is_cancelled());
    // This observation is itself the signal to finish the first 32 tasks.
    timeout(
        Duration::from_secs(2),
        client.observe_packet(&event(130), 130),
    )
    .await
    .unwrap()
    .unwrap();
    for call in held.into_iter().chain(calls) {
        call.await.unwrap().unwrap();
    }
    assert_eq!(client.load()["callbacks"]["waiting"], 0);
    assert_eq!(client.load()["callbacks"]["in_flight"], 0);
    assert_eq!(client.load()["observations"]["in_flight"], 0);
    client
        .dispatch("plugin", "after", &event(131))
        .await
        .unwrap();
    client.shutdown().await.unwrap();
}

async fn saturation() {
    let root = root("capacity");
    let client = limited(&root, 32).await;
    let mut huge = event(0);
    huge.text = "x".repeat(16 * 1024 * 1024);
    assert_eq!(
        client.dispatch("plugin", "oversized", &huge).await,
        Err(ClientError::FrameTooLarge)
    );
    let calls: Vec<_> = (0..32).map(|id| command(&client, id, None)).collect();
    marker(root.path(), "full").await;
    let excess = dispatch(&client, "excess", 40);
    waiting(&client, 1).await;
    let watchdog = tokio::spawn({
        let client = client.clone();
        async move { client.heartbeat(Duration::from_secs(5)).await }
    });
    marker(root.path(), "ping-received").await;
    assert_eq!(
        client.heartbeat(Duration::from_secs(1)).await,
        Err(ClientError::Busy)
    );
    std::fs::write(root.path().join("release"), []).unwrap();
    watchdog.await.unwrap().unwrap();
    excess.await.unwrap().unwrap();
    for (id, call) in calls.into_iter().enumerate() {
        assert_eq!(
            call.await.unwrap().unwrap().actions,
            [command_event(id as i64).response("batch")]
        );
    }
    assert!(client
        .dispatch("plugin", "after", &event(41))
        .await
        .unwrap()
        .actions
        .is_empty());
    client.shutdown().await.unwrap();
}

async fn rpc_capacity() {
    let root = root("rpc-capacity");
    let count = Arc::new(AtomicUsize::new(0));
    let full = Arc::new(Notify::new());
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let client = start(&root, limits(), {
        let count = count.clone();
        let full = full.clone();
        let gate = gate.clone();
        move |action| {
            let gate = gate.clone();
            if count.fetch_add(1, Ordering::SeqCst) + 1 == 16 {
                full.notify_one();
            }
            async move {
                if action.op == "hold" {
                    gate.acquire().await.unwrap().forget();
                }
                Ok(Value::Null)
            }
        }
    })
    .await
    .unwrap();
    let request = dispatch(&client, "rpc-batch", 1);
    full.notified().await;
    marker(root.path(), "framework").await;
    assert_eq!(count.load(Ordering::SeqCst), 17);
    gate.add_permits(32);
    request.await.unwrap().unwrap();
    client.shutdown().await.unwrap();
    assert_eq!(count.load(Ordering::SeqCst), 33);
    assert!(root.path().join("eof").is_file());
}

async fn cancel_queued_rpcs() {
    let root = root("rpc-cancel");
    let started = Arc::new(tokio::sync::Semaphore::new(0));
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let client = start(&root, limits(), {
        let gate = gate.clone();
        let started = started.clone();
        move |_| {
            let gate = gate.clone();
            started.add_permits(1);
            async move {
                gate.acquire().await.unwrap().forget();
                Ok(json!(true))
            }
        }
    })
    .await
    .unwrap();
    let callback = dispatch(&client, "cancel-rpcs", 1);
    started.acquire_many(16).await.unwrap().forget();
    callback.abort();
    assert!(callback.await.unwrap_err().is_cancelled());
    marker(root.path(), "drained").await;
    gate.add_permits(16);
    marker(root.path(), "finished").await;
    client.dispatch("plugin", "after", &event(2)).await.unwrap();
    assert_eq!(started.available_permits(), 0);
    client.shutdown().await.unwrap();
}

async fn cancellation_receipts() {
    let root = root("cancellable");
    let client = limited(&root, 1).await;
    let first = command(&client, 1, None);
    marker(root.path(), "started").await;
    first.abort();
    assert!(first.await.unwrap_err().is_cancelled());
    marker(root.path(), "cancel").await;
    let next = command(&client, 2, Some(Duration::from_secs(1)));
    waiting(&client, 1).await;
    std::fs::write(root.path().join("release"), []).unwrap();
    assert_eq!(next.await.unwrap(), Err(ClientError::Timeout("dispatch")));
    assert_eq!(client.load()["callbacks"]["in_flight"], 0);
    client.dispatch("plugin", "after", &event(3)).await.unwrap();
    client.shutdown().await.unwrap();
}

async fn deadlines_and_failures() {
    for (mode, expected) in [
        ("bad-ready", "protocol"),
        ("missing-sudo", "protocol"),
        ("oversized", "size"),
        ("unterminated", "protocol"),
    ] {
        let root = root(mode);
        let result = start(&root, limits(), unused).await;
        assert!(
            matches!(
                (result, expected),
                (Err(ClientError::Protocol(_)), "protocol")
                    | (Err(ClientError::FrameTooLarge), "size")
            ),
            "invalid handshake {mode}"
        );
    }

    let slow = root("delay");
    let mut short = limits();
    short.startup = Duration::from_millis(200);
    assert!(matches!(
        start(&slow, short, unused).await,
        Err(ClientError::Timeout("startup"))
    ));

    let stuck = root("stuck");
    short = limits();
    short.dispatch = Duration::from_millis(250);
    let client = start(&stuck, short, unused).await.unwrap();
    assert_eq!(
        client.dispatch("plugin", "hang", &event(1)).await,
        Err(ClientError::Timeout("dispatch"))
    );
    client.shutdown().await.unwrap();
    assert_worker_exited(stuck.path());

    let client = start(&stuck, limits(), unused).await.unwrap();
    assert_eq!(
        client
            .dispatch_packet_with_timeout(
                "plugin",
                "hang",
                &event(1),
                None,
                None,
                9,
                Some(Duration::from_millis(200))
            )
            .await,
        Err(ClientError::Timeout("dispatch"))
    );
    client.shutdown().await.unwrap();
    assert_worker_exited(stuck.path());

    let blocked = root("blocked-input");
    short = limits();
    short.write = Duration::from_millis(200);
    let client = start(&blocked, short, unused).await.unwrap();
    marker(blocked.path(), "locked").await;
    let mut large = event(2);
    large.text = "x".repeat(2 * 1024 * 1024);
    assert_eq!(
        client
            .dispatch_packet_with_timeout("plugin", "blocked", &large, None, None, 2, None)
            .await,
        Err(ClientError::Timeout("pipe write"))
    );
    assert!(client.is_closed());
    client.shutdown().await.unwrap();
    assert_worker_exited(blocked.path());

    let malformed = root("bad-pong");
    let client = start(&malformed, limits(), unused).await.unwrap();
    assert!(matches!(
        client.heartbeat(Duration::from_secs(1)).await,
        Err(ClientError::Protocol(_))
    ));
    assert!(client.is_closed());
    client.shutdown().await.unwrap();

    let duplicate = root("duplicate");
    let count = Arc::new(AtomicUsize::new(0));
    let client = start(&duplicate, limits(), {
        let count = count.clone();
        move |_| {
            count.fetch_add(1, Ordering::SeqCst);
            async { Ok(Value::Null) }
        }
    })
    .await
    .unwrap();
    assert!(matches!(
        client.dispatch("plugin", "trigger", &event(1)).await,
        Err(ClientError::Protocol(_))
    ));
    client.shutdown().await.unwrap();
    assert_eq!(count.load(Ordering::SeqCst), 1);

    let timed = root("rpc-timeout");
    short = limits();
    short.rpc = Duration::from_millis(80);
    let client = start(&timed, short, |_| pending()).await.unwrap();
    assert!(client
        .dispatch("plugin", "rpc", &event(1))
        .await
        .unwrap()
        .actions
        .is_empty());
    client.shutdown().await.unwrap();
}

fn worker_lock(root: &Path) -> File {
    OpenOptions::new()
        .read(true)
        .write(true)
        .open(root.join("worker.lock"))
        .unwrap()
}

fn assert_worker_exited(root: &Path) {
    worker_lock(root)
        .try_lock()
        .expect("worker should have released its file lock");
}

async fn shutdown_and_startup_cancellation() {
    let delayed = root("delay");
    let path = delayed.path().to_owned();
    let startup = tokio::spawn(async move {
        LegacyClient::start(env::current_exe().unwrap(), path, unused).await
    });
    marker(delayed.path(), "locked").await;
    startup.abort();
    assert!(matches!(startup.await, Err(error) if error.is_cancelled()));
    timeout(Duration::from_secs(5), async {
        let lock = worker_lock(delayed.path());
        while lock.try_lock().is_err() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("cancelled startup reaps child");

    let wedged = root("shutdown");
    let entered = Arc::new(Notify::new());
    let lifetime = Arc::new(());
    let weak = Arc::downgrade(&lifetime);
    let client = start(&wedged, limits(), {
        let entered = entered.clone();
        move |_| {
            let lifetime = lifetime.clone();
            let entered = entered.clone();
            async move {
                entered.notify_one();
                let result = pending().await;
                drop(lifetime);
                result
            }
        }
    })
    .await
    .unwrap();
    let active = dispatch(&client, "pending", 1);
    entered.notified().await;
    let (one, two) = tokio::join!(client.shutdown(), client.shutdown());
    one.unwrap();
    two.unwrap();
    assert_eq!(active.await.unwrap(), Err(ClientError::Closed));
    assert!(
        weak.upgrade().is_none(),
        "RPC task and invoker should be gone"
    );
    assert_worker_exited(wedged.path());
}
