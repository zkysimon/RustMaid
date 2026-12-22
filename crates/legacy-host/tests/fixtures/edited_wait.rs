use super::{fs, json, Worker};

#[test]
#[ignore = "requires the pinned SDKs and legacy services"]
fn edited_packet_resolves_one_pyro_wait_and_runs_one_parent_callback() {
    let root = tempfile::tempdir().unwrap();
    let plugins = root.path().join("plugins");
    fs::create_dir(&plugins).unwrap();
    fs::write(
        plugins.join("wait.py"),
        r#"
import asyncio
from pagermaid import bot
from pyrogram import raw

calls = []
@bot.on_message()
async def start(client, message):
    async def accept(client, reply):
        calls.append(("filter", reply.id))
        return True
    pending = asyncio.create_task(client.listen(message.chat.id, accept, timeout=5))
    await asyncio.sleep(0)
    await client.invoke(raw.functions.updates.GetState())
    reply = await pending
    assert reply.edit_date and reply.id == 92 and reply.text == "edited reply"

@bot.on_edited_message()
async def edited(client, message):
    calls.append(("callback", message.id))
    assert calls == [("filter", 92), ("callback", 92)]
"#,
    )
    .unwrap();
    let mut worker = Worker::start(root.path());
    let ready = worker.ready();
    assert_eq!(ready["type"], "ready", "{ready}");
    let rows = ready["registrations"].as_array().unwrap();
    let row = |kind: &str| &rows.iter().find(|row| row["kind"] == kind).unwrap()["handler"];
    let event = |id, text, kind| json!({"id":id, "chat_id":-1000000000500i64, "sender_id":42, "outgoing":true, "text":text, "kind":kind});
    worker.send(json!({"type":"dispatch","id":1,"packet_id":81,"plugin":"wait","handler":row("message"),"event":event(91,"start","message")}));
    let barrier = worker.receive();
    assert_eq!(barrier["type"], "rpc", "{barrier}");
    assert_eq!(barrier["action"]["extra"]["tl"], "KojU7Q==");
    worker.send(json!({"type":"rpc_result","id":barrier["id"],"value":{"tl":"PipspQcAAAAAAAAAAAAAAAEAAAAAAAAA"}}));
    let reply = event(92, "edited reply", "edited");
    worker.send(json!({"type":"observe","id":2,"packet_id":82,"event":reply}));
    worker.send(json!({"type":"dispatch","id":3,"packet_id":82,"plugin":"wait","handler":row("edited"),"event":reply}));
    let mut results = [worker.receive(), worker.receive(), worker.receive()];
    results.sort_by_key(|r| r["id"].as_u64());
    for (id, result) in [1, 2, 3].into_iter().zip(results) {
        assert_eq!(result["type"], "result", "{result}");
        assert_eq!(result["id"], id);
        assert_ne!(result["propagation"], "skipped");
    }
    worker.close();
}
