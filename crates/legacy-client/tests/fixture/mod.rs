use std::collections::BTreeSet;
use std::fs;
use std::io::{self, BufRead, Read, Write};
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use pagermaid_model::Event;
use serde_json::{json, Value};

pub fn run(root: &Path) {
    let mode = fs::read_to_string(root.join("mode")).unwrap();
    // Keep a process-owned resource so the parent can verify cleanup without
    // probing process IDs (which the OS can reuse).
    let _lease = matches!(
        mode.as_str(),
        "delay" | "blocked-input" | "stuck" | "shutdown" | "frozen"
    )
    .then(|| worker_lock(root));
    let mut input = io::stdin().lock();
    match mode.as_str() {
        "generation-endpoints" => generation_endpoints(&mut input),
        "slow-generation-retirement" => slow_generation_retirement(&mut input),
        "delay" => thread::sleep(Duration::from_secs(30)),
        "ready-file" => {
            let mut frame = fs::File::open(root.join("ready.json")).unwrap();
            let mut output = io::stdout().lock();
            let _ = io::copy(&mut frame, &mut output);
            let _ = output.flush();
        }
        "bad-ready" => send(json!({"type":"result","id":1,"actions":[],"stop":false})),
        "missing-sudo" => send(json!({"type":"ready","registrations":[
            {"plugin":"plugin","handler":"0","dialect":"modify","kind":"raw","command":null}
        ]})),
        "oversized" => {
            let mut out = io::stdout().lock();
            let _ = out.write_all(&vec![b'x'; 16 * 1024 * 1024 + 1]);
        }
        "unterminated" => {
            io::stdout()
                .write_all(br#"{"type":"ready","registrations":[]}"#)
                .unwrap();
            io::stdout().flush().unwrap();
        }
        mode => {
            let mut ready = json!({"type":"ready","registrations":[
                {"plugin":"plugin","handler":"0","dialect":"pyro","command":"ping","kind":"message",
                 "sudo":false,"priority":-3,"aliases":["pong"]},
                {"plugin":"plugin","handler":"1","dialect":"modify","command":null,"kind":"edited","sudo":true}
            ]});
            if mode.starts_with("unload-") {
                ready["plugin_unload_v1"] = json!(true);
            }
            if mode.starts_with("reconcile-") {
                ready["plugin_reconcile_v1"] = json!(true);
            }
            if mode.starts_with("global-") {
                ready["plugin_reconcile_all_v1"] = json!(true);
                ready["plugin_reconcile_v1"] = json!(true);
            }
            if mode == "slow-pre" {
                ready["reload_hooks"] = json!(true);
            }
            if mode == "cancellable" || mode == "rpc-cancel" {
                ready["cancel_callback_v1"] = json!(true);
            }
            if mode == "startup-issue" {
                ready["issues"] = json!([{
                    "family":"legacy","plugin":"broken","error":"ImportError: missing dependency\n  in broken.py"
                }]);
            }
            send(ready);
            match mode {
                "global-agree" | "global-reject" | "global-error" | "global-unsupported"
                | "global-malformed" | "global-abandon" | "global-scope" => {
                    let plan = line(&mut input);
                    assert_eq!(plan, json!({"type":"plugin_reconcile_all","id":plan["id"]}));
                    match mode {
                        "global-error" => send(
                            json!({"type":"error","id":plan["id"],"error":"invalid candidate"}),
                        ),
                        "global-unsupported" => send(
                            json!({"type":"result","id":plan["id"],"actions":[],"stop":false,
                            "reconcile":{"phase":"unsupported"}}),
                        ),
                        _ => {
                            send(
                                json!({"type":"result","id":plan["id"],"actions":[],"stop":false,
                                "reconcile":{"phase":"planned","token":plan["id"],
                                "snapshot":{"registrations":[],"issues":[]}}}),
                            );
                            if mode != "global-scope" {
                                let commit = line(&mut input);
                                assert_eq!(
                                    commit,
                                    json!({"type":"plugin_reconcile_all","id":commit["id"],"token":plan["id"]})
                                );
                                if mode == "global-abandon" {
                                    fs::write(root.join("commit_received"), []).unwrap();
                                    let mut tail = String::new();
                                    assert_eq!(input.read_line(&mut tail).unwrap(), 0);
                                    return;
                                }
                                let mut response = json!({"type":"result","id":commit["id"],"actions":[],"stop":false});
                                if mode != "global-malformed" {
                                    response["reconcile"] =
                                        json!({"phase":"committed","applied":mode=="global-agree"});
                                }
                                send(response);
                            }
                        }
                    }
                    if mode != "global-malformed" {
                        complete(&request(&mut input, "after"), None);
                    }
                }
                "reconcile-agree"
                | "reconcile-reject"
                | "reconcile-unsupported"
                | "reconcile-plan-error"
                | "reconcile-wrong-token"
                | "reconcile-commit-malformed"
                | "reconcile-abandon"
                | "reconcile-cancel-plan" => {
                    let mut plan = line(&mut input);
                    assert_eq!(
                        plan,
                        json!({"type":"plugin_reconcile","id":plan["id"],"owner":"plugin"})
                    );
                    let snapshot = json!({"registrations":[{"plugin":"plugin","handler":"99",
                        "dialect":"modify","kind":"message","command":"updated","sudo":false}],"issues":[]});
                    let planned = |plan: &Value, token: Value| {
                        json!({"type":"result","id":plan["id"],
                        "actions":[],"stop":false,
                        "reconcile":{"phase":"planned","token":token,"snapshot":snapshot}})
                    };
                    if mode == "reconcile-cancel-plan" {
                        fs::write(root.join("plan_received"), []).unwrap();
                        wait_marker(root, "resume");
                        send(planned(&plan, plan["id"].clone()));
                        pong(ping(&mut input));
                        let old = plan;
                        plan = line(&mut input);
                        assert_eq!(
                            plan,
                            json!({"type":"plugin_reconcile","id":plan["id"],"owner":"plugin"})
                        );
                        assert_ne!(plan["id"], old["id"]);
                    }
                    if mode == "reconcile-unsupported" {
                        send(
                            json!({"type":"result","id":plan["id"],"actions":[],"stop":false,
                            "reconcile":{"phase":"unsupported"}}),
                        );
                    } else if mode == "reconcile-plan-error" {
                        send(json!({"type":"error","id":plan["id"],"error":"invalid candidate"}));
                    } else if mode == "reconcile-wrong-token" {
                        send(planned(&plan, json!(plan["id"].as_u64().unwrap() + 1)));
                    } else {
                        send(planned(&plan, plan["id"].clone()));
                        let commit = line(&mut input);
                        assert_eq!(
                            commit,
                            json!({"type":"plugin_reconcile","owner":"plugin",
                            "id":commit["id"],"token":plan["id"]})
                        );
                        if mode == "reconcile-abandon" {
                            fs::write(root.join("commit_received"), []).unwrap();
                            let mut tail = String::new();
                            assert_eq!(input.read_line(&mut tail).unwrap(), 0);
                            return;
                        }
                        if mode == "reconcile-commit-malformed" {
                            send(
                                json!({"type":"result","id":commit["id"],"actions":[],"stop":false}),
                            );
                        } else {
                            send(
                                json!({"type":"result","id":commit["id"],"actions":[],"stop":false,
                                "reconcile":{"phase":"committed","applied":mode!="reconcile-reject"}}),
                            );
                        }
                    }
                    if !matches!(mode, "reconcile-wrong-token" | "reconcile-commit-malformed") {
                        complete(&request(&mut input, "after"), None);
                    }
                }
                "unload-agree" | "unload-reject" | "unload-malformed" | "unload-abandon" => {
                    let plan = line(&mut input);
                    assert_eq!(
                        plan,
                        json!({"type":"plugin_unload","id":plan["id"],
                        "owner":"plugin","commit":false})
                    );
                    send(
                        json!({"type":"result","id":plan["id"],"actions":[],"stop":false,"unload":true}),
                    );
                    let commit = line(&mut input);
                    assert_eq!(
                        commit,
                        json!({"type":"plugin_unload","id":commit["id"],
                        "owner":"plugin","commit":true})
                    );
                    if mode == "unload-abandon" {
                        fs::write(root.join("commit_received"), []).unwrap();
                        // Wait for the parent to abandon an already-submitted commit.
                        let mut tail = String::new();
                        assert_eq!(input.read_line(&mut tail).unwrap(), 0);
                        return;
                    }
                    let mut receipt =
                        json!({"type":"result","id":commit["id"],"actions":[],"stop":false});
                    if mode != "unload-malformed" {
                        receipt["unload"] = json!(mode == "unload-agree");
                    }
                    send(receipt);
                    if mode != "unload-malformed" {
                        let call = request(&mut input, "after");
                        complete(&call, Some("still alive"));
                    }
                }
                "startup-issue" => {
                    let good = request(&mut input, "0");
                    call_send(&mut input, 12, 1);
                    complete(&good, None);
                }
                "slow-pre" => {
                    let pre = line(&mut input);
                    assert_eq!(pre["type"], "lifecycle");
                    assert_eq!(pre["phase"], "reload_pre");
                    // Leave pre outstanding until the parent times out and invokes a handler again.
                    let active = request(&mut input, "still-active");
                    send(json!({"type":"result","id":pre["id"],"actions":[],"stop":false}));
                    complete(&active, Some("ok"));
                    let retry = line(&mut input);
                    assert_eq!(retry["type"], "lifecycle");
                    assert_eq!(retry["phase"], "reload_pre");
                    assert_ne!(pre["id"], retry["id"]);
                    send(json!({"type":"result","id":retry["id"],"actions":[],"stop":false}));
                }
                "duplex" => duplex(root, &mut input),
                "packets" => packet_deliveries(&mut input),
                "matched" => {
                    let matched = request(&mut input, "0");
                    assert_eq!(matched["matched_prefix"], "👩‍💻!");
                    assert_eq!(matched["matched_command"], "PoNg");
                    assert_eq!(matched["event"]["text"], "👩‍💻!PoNg  next\nline");
                    fs::write(root.join("waiting"), []).unwrap();

                    let observed = line(&mut input);
                    assert_eq!(observed["type"], "observe");
                    assert!(observed.get("matched_prefix").is_none());
                    assert!(observed.get("matched_command").is_none());
                    assert_eq!(observed["event"]["text"], "conversation reply");
                    complete(&observed, None);
                    complete(&matched, observed["event"]["text"].as_str());

                    let plain = request(&mut input, "1");
                    assert!(plain.get("matched_prefix").is_none());
                    assert!(plain.get("matched_command").is_none());
                    assert_eq!(plain["event"], observed["event"]);
                    for frame in [&matched, &observed, &plain] {
                        assert!(frame.get("packet_id").is_none());
                    }
                    complete(&plain, None);
                }
                "cancel" => {
                    let first = request(&mut input, "abandon");
                    call_send(&mut input, 1, 1);
                    fs::write(root.join("acknowledged"), []).unwrap();
                    let next = request(&mut input, "next");
                    complete(&first, Some("abandoned"));
                    complete(&next, Some("next"));
                    request(&mut input, "crash");
                    call_send(&mut input, 2, 2);
                    return; // Unacknowledged dispatch. EOF is the only signal.
                }
                "reload" => {
                    let fresh = request(&mut input, "fresh");
                    call_send(&mut input, 1, 3);
                    complete(&fresh, None);
                }
                "awaiting-commands" => {
                    let commands = [request(&mut input, "0"), request(&mut input, "0")];
                    for call in &commands {
                        assert_eq!(call["event"]["text"], ".ping");
                        assert_eq!(call["packet_id"], call["event"]["id"]);
                        assert_eq!(call["matched_prefix"], ".");
                        assert_eq!(call["matched_command"], "ping");
                    }
                    rpc(1, "hold");
                    let id = ping(&mut input);
                    assert!(commands.iter().all(|call| call["id"] != id));
                    pong(id);
                    assert_eq!(
                        line(&mut input),
                        json!({"type":"rpc_result","id":1,"value":"done"})
                    );
                    for call in commands.iter().rev() {
                        complete(call, Some("done"));
                    }
                }
                "queued-heartbeat" => {
                    let mut large = vec![0; 4096];
                    input.read_exact(&mut large).unwrap();
                    fs::write(root.join("prefix-read"), []).unwrap();
                    wait_marker(root, "drain");
                    input.read_until(b'\n', &mut large).unwrap();
                    pong(ping(&mut input));
                    let call: Value = serde_json::from_slice(&large).unwrap();
                    assert_eq!(call["handler"], "large");
                    assert_eq!(
                        call["event"]["text"].as_str().unwrap().len(),
                        4 * 1024 * 1024
                    );
                    complete(&call, None);
                    complete(&request(&mut input, "queued"), None);
                }
                "frozen" => {
                    request(&mut input, "0");
                    call_send(&mut input, 1, 1);
                    fs::write(root.join("sent"), []).unwrap();
                    ping(&mut input);
                    fs::write(root.join("ping-received"), []).unwrap();
                    thread::sleep(Duration::from_secs(30));
                }
                "bad-pong" => {
                    let id = ping(&mut input);
                    send(
                        json!({"type":"result","id":id,"actions":[{"op":"send","chat_id":-1}],"stop":false}),
                    );
                }
                "burst" => {
                    let batch: Vec<_> = (0..32).map(|_| request(&mut input, "0")).collect();
                    fs::write(root.join("full"), []).unwrap();
                    let observation = line(&mut input);
                    assert_eq!(observation["type"], "observe");
                    complete(&observation, None);
                    for req in &batch {
                        complete(req, None);
                    }
                    let mut seen = BTreeSet::new();
                    for _ in 0..96 {
                        let req = line(&mut input);
                        assert_eq!(req["handler"], "burst");
                        let id = req["packet_id"].as_u64().unwrap();
                        assert!(seen.insert(id));
                        assert_eq!(req["plugin"], format!("plugin{}", id % 5));
                        complete(&req, None);
                    }
                    assert_eq!(seen, (33..=128).collect());
                    complete(&request(&mut input, "after"), None);
                }
                "capacity" => {
                    let batch: Vec<_> = (0..32).map(|_| request(&mut input, "0")).collect();
                    fs::write(root.join("full"), []).unwrap();
                    let id = ping(&mut input);
                    fs::write(root.join("ping-received"), []).unwrap();
                    wait_marker(root, "release");
                    pong(id);
                    for req in batch.iter().rev() {
                        complete(req, Some("batch"));
                    }
                    complete(&request(&mut input, "excess"), None);
                    complete(&request(&mut input, "after"), None);
                }
                "cancellable" => {
                    for i in 1..=2 {
                        let req = request(&mut input, "0");
                        if i == 1 {
                            fs::write(root.join("started"), []).unwrap();
                        }
                        assert_eq!(
                            line(&mut input),
                            json!({"type":"cancel_callback","id":req["id"]})
                        );
                        if i == 1 {
                            fs::write(root.join("cancel"), []).unwrap();
                            wait_marker(root, "release");
                        }
                        send(json!({"type":"error","id":req["id"],"error":"callback cancelled"}));
                    }
                    complete(&request(&mut input, "after"), None);
                }
                "rpc-cancel" => {
                    let req = request(&mut input, "cancel-rpcs");
                    for id in 1..=32 {
                        send(
                            json!({"type":"rpc","id":id,"callback_id":req["id"],"action":{"op":"hold","chat_id":-42}}),
                        );
                    }
                    assert_eq!(
                        line(&mut input),
                        json!({"type":"cancel_callback","id":req["id"]})
                    );
                    // The queue must drain without releasing any active RPC.
                    let mut seen = BTreeSet::new();
                    for _ in 0..16 {
                        let reply = line(&mut input);
                        assert!(reply["error"].as_str().unwrap().contains("cancelled"));
                        assert!(seen.insert(reply["id"].as_u64().unwrap()));
                    }
                    send(json!({"type":"error","id":req["id"],"error":"callback cancelled"}));
                    fs::write(root.join("drained"), []).unwrap();
                    for _ in 0..16 {
                        let reply = line(&mut input);
                        assert_eq!(reply["value"], true);
                        assert!(seen.insert(reply["id"].as_u64().unwrap()));
                    }
                    assert_eq!(seen, (1..=32).collect());
                    fs::write(root.join("finished"), []).unwrap();
                    complete(&request(&mut input, "after"), None);
                }
                "rpc-capacity" => {
                    let req = request(&mut input, "rpc-batch");
                    for id in 1..=32 {
                        rpc(id, "hold");
                    }
                    rpc(33, "pagermaid.command");
                    assert_eq!(
                        line(&mut input),
                        json!({"type":"rpc_result","id":33,"value":null})
                    );
                    fs::write(root.join("framework"), []).unwrap();
                    let mut seen = BTreeSet::new();
                    for _ in 0..32 {
                        let reply = line(&mut input);
                        assert_eq!(
                            reply,
                            json!({"type":"rpc_result","id":reply["id"],"value":null})
                        );
                        assert!(seen.insert(reply["id"].as_u64().unwrap()));
                    }
                    assert_eq!(seen, (1..=32).collect());
                    complete(&req, None);
                }
                "blocked-input" => thread::sleep(Duration::from_secs(30)),
                "stuck" => {
                    request(&mut input, "hang");
                    thread::sleep(Duration::from_secs(30));
                }
                "duplicate" => {
                    request(&mut input, "trigger");
                    rpc(19, "send");
                    assert_eq!(
                        line(&mut input),
                        json!({"type":"rpc_result","id":19,"value":null})
                    );
                    rpc(19, "send");
                }
                "rpc-timeout" => {
                    let req = request(&mut input, "rpc");
                    rpc(3, "wait");
                    let reply = line(&mut input);
                    assert_eq!(reply["id"], 3);
                    assert_eq!(reply["type"], "rpc_result");
                    assert!(reply["error"].as_str().unwrap().contains("timed out"));
                    assert!(reply.get("value").is_none());
                    complete(&req, None);
                }
                "shutdown" => {
                    request(&mut input, "pending");
                    rpc(7, "wait");
                    thread::sleep(Duration::from_secs(30)); // Ignore EOF and require a kill.
                }
                other => panic!("unknown fixture mode {other}"),
            }
            let mut tail = String::new();
            assert_eq!(
                input.read_line(&mut tail).unwrap(),
                0,
                "unexpected input {tail}"
            );
            fs::write(root.join("eof"), []).unwrap();
        }
    }
}

fn send(value: Value) {
    let mut out = io::stdout().lock();
    writeln!(out, "{value}").unwrap();
    out.flush().unwrap();
}

fn ping(input: &mut impl BufRead) -> u64 {
    let frame = line(input);
    let id = frame["id"].as_u64().unwrap();
    assert_eq!(frame, json!({"type":"ping","id":id}));
    id
}

fn pong(id: u64) {
    send(json!({"type":"result","id":id,"actions":[],"stop":false}));
}

fn rpc(id: u64, op: &str) {
    send(json!({"type":"rpc","id":id,"action":{"op":op,"chat_id":-42}}));
}

fn line(input: &mut impl BufRead) -> Value {
    let mut data = String::new();
    assert!(input.read_line(&mut data).unwrap() > 0, "unexpected EOF");
    serde_json::from_str(&data).unwrap()
}

fn request(input: &mut impl BufRead, handler: &str) -> Value {
    let req = line(input);
    assert_eq!(req["type"], "dispatch");
    assert_eq!(req["plugin"], "plugin");
    assert_eq!(req["handler"], handler);
    req
}

fn complete(req: &Value, text: Option<&str>) {
    let event: Event = serde_json::from_value(req["event"].clone()).unwrap();
    let actions: Vec<_> = text.map(|text| event.response(text)).into_iter().collect();
    send(json!({"type":"result","id":req["id"],"actions":actions,"stop":false}));
}

fn call_send(input: &mut impl BufRead, rpc_id: u64, sequence: u64) {
    rpc(rpc_id, "send");
    assert_eq!(
        line(input),
        json!({"type":"rpc_result","id":rpc_id,"value":sequence})
    );
}

fn packet_deliveries(input: &mut impl BufRead) {
    let mut original = None;
    let mut request_ids = BTreeSet::new();
    for (packet_id, sequence) in [(0, 1), (u64::MAX, 2)] {
        let observed = line(input);
        assert_eq!(observed["type"], "observe");
        let event = original.get_or_insert_with(|| observed["event"].clone());
        complete(&observed, None);

        let dispatches = [line(input), line(input)];
        for frame in std::iter::once(&observed).chain(&dispatches) {
            assert_eq!(&frame["event"], event);
            assert_eq!(frame["packet_id"].as_u64(), Some(packet_id));
            assert!(request_ids.insert(frame["id"].as_u64().unwrap()));
        }
        assert_ne!(dispatches[0]["handler"], dispatches[1]["handler"]);
        for frame in &dispatches {
            assert_eq!(frame["type"], "dispatch");
            assert_eq!(frame["plugin"], "plugin");
            if frame["handler"] == "0" {
                assert_eq!(frame["matched_prefix"], "!!");
                assert_eq!(frame["matched_command"], "PoNg");
            } else {
                assert_eq!(frame["handler"], "1");
                assert!(frame.get("matched_prefix").is_none());
                assert!(frame.get("matched_command").is_none());
            }
        }

        call_send(input, sequence, sequence);
        for frame in dispatches.iter().rev() {
            send(
                json!({"type":"result","id":frame["id"],"actions":[],"stop":frame["handler"] == "0"}),
            );
        }
    }
}

fn generation_endpoints(input: &mut impl BufRead) {
    send(json!({"type":"ready","registrations":[],"generation_host_v1":true}));
    let mut generations = Vec::new();
    for staged in [false, true] {
        let open = line(input);
        assert_eq!(open["type"], "open_generation");
        assert_eq!(open["staged"], staged);
        generations.push(open["target"].as_u64().unwrap());
        send(
            json!({"type":"result","id":open["id"],"actions":[],"stop":false,
            "generation_ready":{"type":"ready","registrations":[]}}),
        );
    }
    assert_ne!(generations[0], generations[1]);
    let calls = [line(input), line(input)];
    for call in calls.iter().rev() {
        assert_eq!(call["type"], "dispatch");
        send(
            json!({"type":"rpc","id":call["id"],"generation":call["generation"],
            "action":{"op":"send","chat_id":42,"text":"endpoint probe"}}),
        );
    }
    for _ in &calls {
        let reply = line(input);
        assert_eq!(reply["type"], "rpc_result");
        let call = calls.iter().find(|c| c["id"] == reply["id"]).unwrap();
        assert_eq!(reply["generation"], call["generation"]);
        let expected = if call["generation"] == generations[0] {
            "old"
        } else {
            "new"
        };
        assert_eq!(reply["value"], expected);
        send(
            json!({"type":"result","id":call["id"],"generation":call["generation"],"actions":[],"stop":false}),
        );
    }
    for (index, target) in generations.into_iter().enumerate() {
        if index == 1 {
            let ping = line(input);
            assert_eq!(ping["type"], "ping");
            assert_eq!(ping["generation"], target);
            send(
                json!({"type":"result","id":ping["id"],"generation":target,"actions":[],"stop":false}),
            );
        }
        let close = line(input);
        assert_eq!(close["type"], "close_generation");
        assert_eq!(close["target"], target);
        send(json!({"type":"result","id":close["id"],"actions":[],"stop":false}));
    }
}

fn slow_generation_retirement(input: &mut impl BufRead) {
    send(json!({"type":"ready","registrations":[],"generation_host_v1":true}));
    let mut generations = Vec::new();
    for _ in 0..2 {
        let open = line(input);
        assert_eq!(open["type"], "open_generation");
        generations.push(open["target"].as_u64().unwrap());
        send(
            json!({"type":"result","id":open["id"],"actions":[],"stop":false,
            "generation_ready":{"type":"ready","registrations":[]}}),
        );
    }
    let retired = line(input);
    assert_eq!(retired["type"], "close_generation");
    assert_eq!(retired["target"], generations[0]);
    // The old close has not completed, but the host still serves the new
    // generation. Only after the new ping do we return the late close result.
    let ping = line(input);
    assert_eq!(ping["type"], "ping");
    assert_eq!(ping["generation"], generations[1]);
    send(
        json!({"type":"result","id":ping["id"],"generation":generations[1],"actions":[],"stop":false}),
    );
    send(json!({"type":"result","id":retired["id"],"actions":[],"stop":false}));
    let close = line(input);
    assert_eq!(close["type"], "close_generation");
    assert_eq!(close["target"], generations[1]);
    send(json!({"type":"result","id":close["id"],"actions":[],"stop":false}));
}

fn duplex(root: &Path, input: &mut impl BufRead) {
    let slow = request(input, "slow");
    assert_eq!(slow["event"]["chat_id"], -10012345678_i64);
    assert_eq!(slow["event"]["raw"]["users"], json!(["AA=="]));
    assert_eq!(slow["event"]["kind"], "edited");
    assert_eq!(slow["event"]["topic_id"], 7);
    rpc(1, "hold");

    let mut large = vec![0; 4096];
    input.read_exact(&mut large).unwrap();
    // Windows and Unix pipe buffers are smaller than this frame. Require the
    // parent to run an RPC before allowing it to finish its pending write.
    rpc(4, "drain");
    wait_marker(root, "drain");
    input.read_until(b'\n', &mut large).unwrap();
    let fast: Value = serde_json::from_slice(&large).unwrap();
    assert_eq!(fast["handler"], "fast");
    assert_eq!(
        fast["event"]["text"].as_str().unwrap(),
        "abcdef\n".repeat(180_000)
    );
    complete(&fast, Some("fast"));
    rpc(2, "reject");
    let mut seen = Vec::new();
    for _ in 0..3 {
        let reply = line(input);
        let id = reply["id"].as_u64().unwrap();
        let expected = match id {
            1 => json!({"type":"rpc_result","id":1,"value":{"tl":"AA=="}}),
            2 => json!({"type":"rpc_result","id":2,"error":"denied"}),
            4 => json!({"type":"rpc_result","id":4,"value":null}),
            other => panic!("unexpected RPC response {other}"),
        };
        assert_eq!(reply, expected);
        seen.push(id);
    }
    seen.sort();
    assert_eq!(seen, [1, 2, 4]);
    send(json!({"type":"result","id":slow["id"],"actions":[],"stop":true,"propagation":"stop"}));

    let failed = request(input, "error");
    send(json!({"type":"error","id":failed["id"],"error":"plugin raised"}));
    let partial = request(input, "partial");
    let event: Event = serde_json::from_value(partial["event"].clone()).unwrap();
    let result = json!({"type":"result","id":partial["id"],"actions":[event.response("partial")],"stop":false}).to_string();
    let split = result.len() / 2;
    let mut out = io::stdout().lock();
    out.write_all(&result.as_bytes()[..split]).unwrap();
    out.flush().unwrap();
    fs::write(root.join("partial"), []).unwrap();
    let observe = line(input);
    assert_eq!(observe["type"], "observe");
    assert_eq!(observe["event"]["id"], 5);
    writeln!(out, "{}", &result[split..]).unwrap();
    out.flush().unwrap();
    drop(out);
    complete(&observe, None);
}

fn wait_marker(root: &Path, name: &str) {
    let start = Instant::now();
    while !root.join(name).is_file() {
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "timed out waiting for {name}"
        );
        thread::sleep(Duration::from_millis(5));
    }
}

fn worker_lock(root: &Path) -> fs::File {
    let lock = fs::File::create(root.join("worker.lock")).unwrap();
    lock.lock().unwrap();
    fs::write(root.join("locked"), []).unwrap();
    lock
}
