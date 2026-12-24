use pagermaid_services::restart::{Receipt, Target};
use pagermaid_user_commands::{
    complete_saved_restart, confirm_backup_command, confirm_update_command,
};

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
async fn self_peer_marker_may_differ_on_reread_but_cannot_hide_a_different_origin() -> Result<()> {
    let command = saved_text(213, ",update");
    let mut marked = command.clone();
    marked.saved_peer_id = Some(peer_user(42));
    marked.media = Some(e::MessageMedia::Empty);
    let saved = packet(&marked);
    assert!(pagermaid_user_commands::original_saved_text(&saved, 42));
    assert!(!pagermaid_user_commands::original_saved_diagnostic(
        &saved, 42
    ));
    for (original, current) in [(&command, &marked), (&marked, &command)] {
        let api = host(vec![reply_read(213, current.clone(), vec![])]);
        confirm_update_command(&packet(original), &api).await?;
        assert!(api.steps.lock().unwrap().is_empty());
    }

    let mut foreign = marked.clone();
    foreign.out = true;
    foreign.saved_peer_id = Some(peer_user(77));
    let mut delegated = marked.clone();
    delegated.via_business_bot_id = Some(77);
    let mut forwarded = marked.clone();
    forwarded.fwd_from = Some(t::MessageFwdHeader::from_bytes(&[0; 8])?.into());
    let mut caption = marked.clone();
    caption.media = Some(t::MessageMediaPhoto::from_bytes(&[0; 4])?.into());
    for other in [foreign, delegated, forwarded, caption] {
        assert!(confirm_update_command(&packet(&other), &host(vec![]))
            .await
            .is_err());
        let api = host(vec![reply_read(213, other, vec![])]);
        assert!(confirm_update_command(&saved, &api).await.is_err());
        assert!(api.steps.lock().unwrap().is_empty());
    }
    Ok(())
}

#[tokio::test]
async fn update_accepts_owner_text_in_private_chats_groups_and_forum_topics() -> Result<()> {
    for (chat_id, peer, topic) in [
        (77, peer_user(77), None),
        (-7, peer_chat(), None),
        (FORUM, peer_forum(), None),
        (FORUM, peer_forum(), Some(17)),
    ] {
        let mut message = msg(213, peer, 42, topic);
        message.message = ",update".into();
        let mut ev = packet(&message);
        ev.chat_id = chat_id;
        ev.topic_id = topic.map(i64::from);
        let steps = if chat_id == FORUM {
            let update = e::Update::from(t::UpdateNewChannelMessage {
                message: message.clone().into(),
                pts: 1,
                pts_count: 1,
            });
            ev.raw.as_mut().unwrap()["tl"] = STANDARD.encode(update.to_bytes()).into();
            vec![resolve_forum(), forum_reply(213, message)]
        } else {
            if chat_id == 77 {
                let mut contact = user(77, "Contact");
                contact.access_hash = Some(123);
                let contact = e::User::from(contact);
                ev.raw.as_mut().unwrap()["users"] = json!([STANDARD.encode(contact.to_bytes())]);
            }
            vec![reply_read(213, message, vec![])]
        };
        let api = host(steps);
        confirm_update_command(&ev, &api).await?;
        assert!(api.steps.lock().unwrap().is_empty());
        ev.outgoing = false;
        ev.sender_id = 77;
        assert!(confirm_update_command(&ev, &host(vec![])).await.is_err());
    }
    Ok(())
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
    assert!(
        confirm_backup_command(&packet(&foreign), &host(vec![]), expected)
            .await
            .is_err()
    );
    let mut wrong_update = event.clone();
    let channel = e::Update::from(t::UpdateNewChannelMessage {
        message: command.clone().into(),
        pts: 1,
        pts_count: 1,
    });
    wrong_update.raw.as_mut().unwrap()["tl"] = STANDARD.encode(channel.to_bytes()).into();
    assert!(
        confirm_backup_command(&wrong_update, &host(vec![]), expected)
            .await
            .is_err()
    );

    let mut delegated = command.clone();
    delegated.via_business_bot_id = Some(77);
    let mut changed_reply = command.clone();
    changed_reply.reply_to = None;
    for current in [delegated, changed_reply] {
        let api = host(vec![reply_read(213, current, vec![])]);
        assert!(confirm_backup_command(&event, &api, expected)
            .await
            .is_err());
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
    const DONE: &str = "Starting.\n\nRestarted.";
    let row = Receipt {
        target: Target::new(Some(42), 42, 213)?,
        notice: None,
        complete: "Restarted.".into(),
    };
    let message = saved_text(213, "Starting.");
    let api = host(vec![
        reply_read(213, message.clone(), vec![]),
        raw::<f::messages::EditMessage>(e::Updates::TooLong, |edit| {
            assert_eq!((edit.peer, edit.id), (e::InputPeer::PeerSelf, 213));
            assert_eq!(edit.message.as_deref(), Some(DONE));
            assert_eq!(
                edit.entities,
                Some(vec![t::MessageEntityBlockquote {
                    collapsed: false,
                    offset: 11,
                    length: 10,
                }
                .into()])
            );
            assert!(edit.media.is_none() && edit.rich_message.is_none());
        }),
    ]);
    complete_saved_restart(42, &row, &api).await?;
    assert!(api.steps.lock().unwrap().is_empty());
    for (text, entities) in [
        ("Starting.\n\n> Restarted.", None),
        (
            DONE,
            Some(vec![t::MessageEntityBlockquote {
                collapsed: false,
                offset: 11,
                length: 10,
            }
            .into()]),
        ),
    ] {
        let already_edited = t::Message {
            message: text.into(),
            entities,
            ..message.clone()
        };
        let api = host(vec![reply_read(213, already_edited, vec![])]);
        complete_saved_restart(42, &row, &api).await?;
        assert!(api.steps.lock().unwrap().is_empty());
    }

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
async fn restart_preserves_tl_entities_and_bounds_both_text_and_captions() -> Result<()> {
    for caption in [false, true] {
        let limit: usize = if caption { 1024 } else { 4096 };
        // The first excluded emoji would straddle the UTF-16 cutoff.
        let label = "完😀";
        let head = format!("😀**<b>{}", "x".repeat(limit - 13));
        let retained = head.encode_utf16().count() as i32;
        assert_eq!(retained, limit as i32 - 6);
        let body = format!("{head}😀z");
        let mut message = saved_text(213, &body);
        let emoji = e::MessageEntity::from(t::MessageEntityCustomEmoji {
            offset: 0,
            length: 2,
            document_id: 765,
        });
        message.entities = Some(vec![
            emoji.clone(),
            t::MessageEntityMentionName {
                offset: 2,
                length: 2,
                user_id: 17,
            }
            .into(),
            t::MessageEntityUnderline {
                offset: 4,
                length: retained - 4 + 3,
            }
            .into(),
            t::MessageEntityCustomEmoji {
                offset: retained,
                length: 2,
                document_id: 766,
            }
            .into(),
        ]);
        if caption {
            message.media = Some(t::MessageMediaPhoto::from_bytes(&[0; 4])?.into());
        }
        let expected: Vec<e::MessageEntity> = vec![
            emoji,
            t::InputMessageEntityMentionName {
                offset: 2,
                length: 2,
                user_id: t::InputUserFromMessage {
                    peer: e::InputPeer::PeerSelf,
                    msg_id: 213,
                    user_id: 17,
                }
                .into(),
            }
            .into(),
            t::MessageEntityUnderline {
                offset: 4,
                length: retained - 4,
            }
            .into(),
            t::MessageEntityBlockquote {
                collapsed: false,
                offset: retained + 2,
                length: 3,
            }
            .into(),
        ];
        let api = host(vec![
            reply_read(213, message, vec![]),
            raw::<f::messages::EditMessage>(e::Updates::TooLong, move |edit| {
                assert_eq!((edit.peer, edit.id), (e::InputPeer::PeerSelf, 213));
                assert_eq!(edit.message, Some(format!("{head}\n\n{label}")));
                assert_eq!(edit.entities, Some(expected));
                assert!(edit.no_webpage && edit.media.is_none() && edit.rich_message.is_none());
            }),
        ]);
        let row = Receipt {
            target: Target::new(Some(42), 42, 213)?,
            notice: None,
            complete: label.into(),
        };
        complete_saved_restart(42, &row, &api).await?;
        assert!(api.steps.lock().unwrap().is_empty());
    }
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

#[tokio::test]
async fn update_receipt_edit_is_bound_to_message_account_and_confirmed_commit() -> Result<()> {
    use pagermaid_services::update_receipt::UpdateReceipt;
    use pagermaid_user_commands::{
        complete_update_receipt, verify_update_notice, UpdateDisposition,
    };

    let row = UpdateReceipt {
        owner: 42,
        chat_id: 42,
        message_id: 213,
        topic_id: None,
        expected_commit: "a".repeat(40),
        notice: "Updating…".into(),
        success: "Updated!".into(),
        failure: "Update failed.".into(),
    };
    let initial = saved_text(213, ",update");
    let updating = saved_text(213, &row.notice);
    let api = host(vec![reply_read(213, updating.clone(), vec![])]);
    verify_update_notice(42, &packet(&initial), &row.notice, &api).await?;
    assert!(api.steps.lock().unwrap().is_empty());
    let api = host(vec![reply_read(213, initial.clone(), vec![])]);
    assert!(
        verify_update_notice(42, &packet(&initial), &row.notice, &api)
            .await
            .is_err()
    );
    assert!(api.steps.lock().unwrap().is_empty());

    for (commit, text) in [
        (row.expected_commit.clone(), "Updated!"),
        ("b".repeat(40), "Update failed."),
    ] {
        let api = host(vec![
            reply_read(213, updating.clone(), vec![]),
            raw::<f::messages::EditMessage>(e::Updates::TooLong, move |edit| {
                assert_eq!((edit.peer, edit.id), (e::InputPeer::PeerSelf, 213));
                assert_eq!(edit.message.as_deref(), Some(text));
                assert_eq!(edit.entities, Some(vec![]));
            }),
        ]);
        assert_eq!(
            complete_update_receipt(42, &row, &commit, &api, |_| false).await?,
            UpdateDisposition::Delivered
        );
        assert!(api.steps.lock().unwrap().is_empty());
        let api = host(vec![reply_read(213, saved_text(213, text), vec![])]);
        assert_eq!(
            complete_update_receipt(42, &row, &commit, &api, |_| false).await?,
            UpdateDisposition::Delivered
        );
        assert!(api.steps.lock().unwrap().is_empty());
    }
    let api = host(vec![reply_read(
        213,
        saved_text(213, "user changed text"),
        vec![],
    )]);
    assert_eq!(
        complete_update_receipt(42, &row, &row.expected_commit, &api, |_| false).await?,
        UpdateDisposition::Superseded
    );
    assert!(api.steps.lock().unwrap().is_empty());
    assert!(
        complete_update_receipt(77, &row, &row.expected_commit, &host(vec![]), |_| false)
            .await
            .is_err()
    );
    assert!(
        complete_update_receipt(42, &row, "unknown", &host(vec![]), |_| false)
            .await
            .is_err()
    );
    let mut foreign = updating.clone();
    foreign.from_id = Some(peer_user(77));
    let api = host(vec![reply_read(213, foreign, vec![])]);
    assert!(
        complete_update_receipt(42, &row, &row.expected_commit, &api, |_| false)
            .await
            .is_err()
    );
    assert!(api.steps.lock().unwrap().is_empty());

    let topic = UpdateReceipt {
        chat_id: FORUM,
        topic_id: Some(17),
        ..row.clone()
    };
    let mut wrong_topic = msg(213, peer_forum(), 42, Some(18));
    wrong_topic.message.clone_from(&topic.notice);
    let api = host(vec![resolve_forum(), forum_reply(213, wrong_topic)]);
    assert!(
        complete_update_receipt(42, &topic, &topic.expected_commit, &api, |_| false)
            .await
            .is_err()
    );
    assert!(api.steps.lock().unwrap().is_empty());
    let mut right_topic = msg(213, peer_forum(), 42, Some(17));
    right_topic.message.clone_from(&topic.notice);
    let api = host(vec![
        resolve_forum(),
        forum_reply(213, right_topic),
        raw::<f::messages::EditMessage>(e::Updates::TooLong, |edit| {
            assert_eq!((edit.peer, edit.id), (input_forum(), 213));
            assert_eq!(edit.message.as_deref(), Some("Updated!"));
        }),
    ]);
    assert_eq!(
        complete_update_receipt(42, &topic, &topic.expected_commit, &api, |_| false).await?,
        UpdateDisposition::Delivered
    );
    assert!(api.steps.lock().unwrap().is_empty());
    Ok(())
}
