use pagermaid_services::restart::{Receipt, Target};
use pagermaid_user_commands::{complete_saved_restart, confirm_backup_command};

use super::*;

fn saved_text(id: i32, text: &str) -> t::Message {
    let mut m = msg(id, peer_user(42), 42, None);
    m.out = false;
    m.from_id = None;
    m.message = text.into();
    m
}

fn packet(m: &t::Message) -> Event {
    let mut ev = event(42, None, None);
    ev.id = m.id.into();
    ev.text.clone_from(&m.message);
    let update = e::Update::from(t::UpdateNewMessage {
        message: m.clone().into(),
        pts: 1,
        pts_count: 1,
    });
    ev.raw.as_mut().unwrap()["tl"] = STANDARD.encode(update.to_bytes()).into();
    ev
}

fn host(steps: Vec<Step>) -> Offline {
    Offline {
        language: Catalog::default(),
        steps: Mutex::new(steps.into()),
    }
}

#[tokio::test]
async fn recovery_checks_the_original_command_current_message_and_receipt() -> Result<()> {
    let mut command = saved_text(213, ",recovery");
    let mut header = t::MessageReplyHeader::from_bytes(&[0; 4])?;
    header.reply_to_msg_id = Some(210);
    command.reply_to = Some(header.into());
    let event = packet(&command);
    let mut receipt = saved_text(210, "verified receipt");
    receipt.from_id = Some(peer_user(42));
    let expected = Some((210, "verified receipt"));
    let api = host(vec![
        reply_read(213, command.clone(), vec![]),
        reply_read(210, receipt.clone(), vec![]),
    ]);
    assert!(confirm_backup_command(&event, &api, expected).await?);
    assert!(api.steps.lock().unwrap().is_empty());

    // All of these envelopes still advertise outgoing=true and sender_id=42.
    let mut foreign = command.clone();
    foreign.from_id = Some(peer_user(77));
    assert!(confirm_backup_command(&packet(&foreign), &host(vec![]), expected)
        .await
        .is_err());
    let mut wrong_update = event.clone();
    let channel = e::Update::from(t::UpdateNewChannelMessage {
        message: command.clone().into(),
        pts: 1,
        pts_count: 1,
    });
    wrong_update.raw.as_mut().unwrap()["tl"] = STANDARD.encode(channel.to_bytes()).into();
    assert!(confirm_backup_command(&wrong_update, &host(vec![]), expected)
        .await
        .is_err());

    let mut delegated = command.clone();
    delegated.via_business_bot_id = Some(77);
    let mut changed_reply = command.clone();
    changed_reply.reply_to = None;
    for current in [delegated, changed_reply] {
        let api = host(vec![reply_read(213, current, vec![])]);
        assert!(confirm_backup_command(&event, &api, expected).await.is_err());
        assert!(api.steps.lock().unwrap().is_empty());
    }
    receipt.fwd_from = Some(t::MessageFwdHeader::from_bytes(&[0; 8])?.into());
    let api = host(vec![
        reply_read(213, command, vec![]),
        reply_read(210, receipt, vec![]),
    ]);
    assert!(!confirm_backup_command(&event, &api, expected).await?);
    assert!(api.steps.lock().unwrap().is_empty());
    Ok(())
}

#[tokio::test]
async fn restart_edits_only_the_verified_saved_receipt() -> Result<()> {
    const DONE: &str = "Starting.\n\n> Restarted.";
    let row = Receipt {
        target: Target::new(Some(42), 42, 213)?,
        notice: None,
        complete: "Restarted.".into(),
    };
    let message = saved_text(213, "Starting.");
    let api = host(vec![
        reply_read(213, message.clone(), vec![]),
        mark_command(&packet(&message), DONE),
    ]);
    complete_saved_restart(42, &row, &api).await?;
    assert!(api.steps.lock().unwrap().is_empty());
    let already_edited = t::Message {
        message: DONE.into(),
        ..message.clone()
    };
    let api = host(vec![reply_read(213, already_edited, vec![])]);
    complete_saved_restart(42, &row, &api).await?;
    assert!(api.steps.lock().unwrap().is_empty());

    let mut forwarded = message.clone();
    forwarded.fwd_from = Some(t::MessageFwdHeader::from_bytes(&[0; 8])?.into());
    let mut wrong_peer = message;
    wrong_peer.peer_id = peer_user(77);
    for target in [forwarded, wrong_peer] {
        let api = host(vec![reply_read(213, target, vec![])]);
        assert!(complete_saved_restart(42, &row, &api).await.is_err());
        assert!(api.steps.lock().unwrap().is_empty());
    }
    assert!(complete_saved_restart(77, &row, &host(vec![]))
        .await
        .is_err());
    Ok(())
}

#[tokio::test]
async fn selfprune_checks_raw_history_and_the_live_command_before_deleting() {
    let command = saved_text(213, ",selfprune 1");
    let ev = packet(&command);
    let mut indirect = saved_text(212, "via a bot");
    indirect.via_bot_id = Some(77);
    let mut foreign = saved_text(211, "foreign sender");
    foreign.from_id = Some(peer_user(77));
    let direct = saved_text(210, "direct");
    for fresh in [true, false] {
        let mut current = command.clone();
        let mut steps = vec![raw::<f::messages::GetHistory>(
            page(
                vec![indirect.clone(), foreign.clone(), direct.clone()],
                vec![],
            ),
            |r| assert_eq!((r.peer, r.max_id), (e::InputPeer::PeerSelf, 213)),
        )];
        if !fresh {
            current.via_business_bot_id = Some(77);
        }
        steps.push(reply_read(213, current, vec![]));
        if fresh {
            steps.extend([
                mark_command(&ev, "Deleting the selected messages…"),
                delete(vec![210]),
                delete(vec![213]),
                notice(42, None, "Deleted 1 / 1 messages.", None),
            ]);
        }
        assert!(run("selfprune", &ev, "1", steps).await.is_empty());
    }
}
