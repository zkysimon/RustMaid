use super::{fs, json, Worker};

#[test]
#[ignore = "requires the two pinned SDKs and legacy services"]
fn update_views_await_only_the_original_packet_in_both_dialects() {
    let root = tempfile::tempdir().unwrap();
    let plugins = root.path().join("plugins");
    let data = root.path().join("data");
    fs::create_dir(&plugins).unwrap();
    fs::create_dir(&data).unwrap();
    for name in ["pyro_probe", "modify_probe"] {
        fs::write(
            plugins.join(format!("{name}.py")),
            include_bytes!("update.py"),
        )
        .unwrap();
    }
    fs::write(
        data.join("plugin_dialects.json"),
        br#"{"pyro_probe":"pyro","modify_probe":"modify"}"#,
    )
    .unwrap();
    let mut worker = Worker::start(root.path());
    let ready = worker.ready();
    assert_eq!(ready["type"], "ready", "{ready}");
    assert!(ready.get("issues").is_none(), "{ready}");
    let rows = ready["registrations"].as_array().unwrap();
    assert_eq!(
        rows.len(),
        2,
        "importing a command must not register it again"
    );
    for (index, row) in rows.iter().enumerate() {
        assert!(row["command"].is_null());
        for (id, text, expected_requests, force) in [
            (1, "-update", 2, false),
            (2, "-update debug", 3, true),
            (3, "-update", 0, false),
            (4, "-update", 1, true),
            (5, "-update  ", 1, true),
            (6, "-update ", 1, false),
            (7, "-update", 1, false),
        ] {
            let packet = 900 + index * 10 + id;
            let original_force = text
                .strip_prefix("-update ")
                .is_some_and(|tail| !tail.is_empty());
            let outgoing = id != 7;
            let sender = if outgoing { 42 } else { 7 };
            let mut dispatch = json!({"type":"dispatch","id":id,"plugin":row["plugin"],
                "handler":row["handler"],"event":{"id":id,"chat_id":7,"sender_id":sender,
                "outgoing":outgoing,"text":text,"raw":{"self_id":42}}});
            if id != 3 {
                dispatch["packet_id"] = packet.into();
            }
            worker.send(dispatch);
            for _ in 0..expected_requests {
                let request = worker.receive();
                assert_eq!(request["type"], "rpc", "{request}");
                assert_eq!(request["action"]["op"], "pagermaid.command");
                assert_eq!(
                    request["action"]["extra"],
                    json!({
                        "packet_id":packet,"method":"update","params":{"force":force}
                    })
                );
                // The worker must stay suspended in the imported callback until
                // the parent authenticates the request and acknowledges it.
                worker.send(json!({"type":"ping","id":5000}));
                assert_eq!(worker.receive()["id"], 5000);
                let mut reply = json!({"type":"rpc_result","id":request["id"]});
                if !outgoing {
                    reply["error"] = "update requires owner".into();
                } else if force != original_force {
                    reply["error"] = "force differs from original".into();
                } else {
                    reply["value"] = json!({"handled":true,"stop":false});
                }
                worker.send(reply);
            }
            let result = worker.receive();
            assert_eq!(result["type"], "result", "{result}");
            assert_eq!(result["id"], id);
            assert_eq!(result["actions"], json!([]));
            assert_eq!(result["stop"], false);
            assert_eq!(result["propagation"], "continue", "{result}");
        }
    }
    worker.close();
}
