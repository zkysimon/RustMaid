use super::*;
use crate::{application::Runtime, instance::Instance};
use anyhow::bail;
use async_trait::async_trait;
use grammers_tl_types::types;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use tokio::time::sleep;

#[derive(Default)]
struct Script {
    seen: Mutex<Vec<Action>>,
    delayed: bool,
    fail_rpc: bool,
    fail_msg: bool,
}
#[async_trait]
impl Transport for Script {
    async fn invoke(&self, _: Action) -> Result<Value> {
        bail!("ping used unbound transport")
    }
    async fn invoke_as_owner(&self, owner: i64, a: Action) -> Result<Value> {
        ensure!(owner == 42, "wrong account");
        let call_number = {
            let mut seen = self.seen.lock().unwrap();
            seen.push(a.clone());
            seen.len()
        };
        if a.op == "raw" {
            assert_eq!(
                a.extra["tl"],
                STANDARD.encode(functions::Ping { ping_id: 0 }.to_bytes())
            );
            if self.fail_rpc {
                bail!("private failure details");
            }
            if self.delayed {
                sleep(Duration::from_millis(1250)).await;
            }
            let pong = enums::Pong::Pong(types::Pong {
                msg_id: 16,
                ping_id: 0,
            });
            return Ok(json!({"tl":STANDARD.encode(pong.to_bytes())}));
        }
        // The first message acknowledgement follows the raw MTProto probe.
        if call_number == 2 && !self.fail_rpc {
            if self.fail_msg {
                bail!("private failure details");
            }
            if self.delayed {
                sleep(Duration::from_millis(60)).await;
            }
        }
        Ok(
            json!({"chat_id":a.chat_id,"message_id": if a.op=="reply" {90} else {a.message_id.unwrap_or_default()}}),
        )
    }
}
fn event(text: &str, outgoing: bool) -> Result<Event> {
    Ok(serde_json::from_value(json!({
        "id":11,"chat_id":202,"sender_id":if outgoing{42}else{77},"outgoing":outgoing,
        "text":text,"topic_id":17,"kind":"message","raw":{"self_id":42}
    }))?)
}

#[tokio::test]
async fn command_measures_two_full_telegram_round_trips() -> Result<()> {
    let root = tempfile::tempdir()?;
    let tg = Arc::new(Script {
        delayed: true,
        ..Default::default()
    });
    let app = Runtime::open(Instance::open(root.path())?, None, tg.clone())?;
    app.start_plugins().await?;
    app.builtins.services().set_alias("ping", "rtt")?;
    app.dispatch(event(",rtt", true)?).await?;
    app.close_plugins().await?;
    let rows = tg.seen.lock().unwrap();
    assert_eq!(
        rows.iter().map(|r| r.op.as_str()).collect::<Vec<_>>(),
        ["raw", "edit", "edit"]
    );
    assert!(!rows[1].text.trim().is_empty());
    let txt = rows[2]
        .text
        .split_once("PING: ")
        .unwrap()
        .1
        .strip_suffix(" ms")
        .unwrap();
    let (ping, msg) = txt.split_once(" ms | MSG: ").unwrap();
    assert!(ping.parse::<f64>()? >= 1250.);
    assert!(msg.parse::<f64>()? >= 60.);
    for r in &rows[1..] {
        assert_eq!(
            (r.chat_id, r.message_id, r.extra["topic_id"].as_i64()),
            (202, Some(11), Some(17))
        );
    }
    Ok(())
}

#[tokio::test]
async fn incoming_grant_targets_only_the_acknowledged_reply() -> Result<()> {
    let root = tempfile::tempdir()?;
    let tg = Arc::new(Script::default());
    let app = Runtime::open(Instance::open(root.path())?, None, tg.clone())?;
    app.start_plugins().await?;
    let e = event("/ping", false)?;
    app.dispatch(e.clone()).await?;
    assert!(tg.seen.lock().unwrap().is_empty());
    let s = app.builtins.services();
    s.set_sudo_enabled(true)?;
    s.set_sudo_member(77, true)?;
    s.set_permission("77", "modules.ping", true)?;
    app.dispatch(e).await?;
    app.close_plugins().await?;
    let rows = tg.seen.lock().unwrap();
    assert_eq!(
        rows.iter().map(|r| r.op.as_str()).collect::<Vec<_>>(),
        ["raw", "reply", "edit"]
    );
    assert_eq!(
        (rows[1].message_id, rows[2].message_id),
        (Some(11), Some(90))
    );
    assert_eq!(rows[2].extra["topic_id"], 17);
    Ok(())
}

#[tokio::test]
async fn failed_measurements_do_not_invent_numbers_or_reveal_errors() -> Result<()> {
    let e = event(",ping", true)?;
    for fail_rpc in [true, false] {
        let tg = Script {
            fail_rpc,
            fail_msg: !fail_rpc,
            ..Default::default()
        };
        measure(&e, e.response("Checking…"), &tg, &Catalog::default()).await?;
        let seen = tg.seen.lock().unwrap();
        let final_text = &seen.last().unwrap().text;
        assert!(!final_text.contains("private"));
        if fail_rpc {
            assert!(!final_text.contains(" ms") && seen.len() == 2)
        } else {
            assert!(final_text.contains(" ms | MSG: unavailable") && seen.len() == 3)
        }
    }
    Ok(())
}
