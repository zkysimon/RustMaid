use super::*;

fn forwarded(origin: Option<i64>) -> t::MessageFwdHeader {
    let mut bytes = vec![0; 4];
    bytes.extend(10i32.to_le_bytes());
    let mut header = t::MessageFwdHeader::from_bytes(&bytes).unwrap();
    header.from_id = origin.map(peer_user);
    header.from_name = origin.is_none().then(|| "Private Hidden Name".to_owned());
    // Re-forwarded metadata is not authoritative about the original author.
    header.saved_from_id = Some(peer_user(66));
    header
}

async fn id(ev: &Event, steps: Vec<Step>) -> Vec<Action> {
    id_with_language(ev, steps, Catalog::default()).await
}

async fn id_with_language(ev: &Event, steps: Vec<Step>, language: Catalog) -> Vec<Action> {
    let host = Offline {
        language,
        steps: Mutex::new(steps.into()),
    };
    let reg = json!({"plugin": pagermaid_user_commands::PLUGIN, "handler":"id"});
    let result = invoke(&reg, ev, "", &host).await.unwrap().unwrap();
    assert!(host.steps.lock().unwrap().is_empty());
    result
}

#[tokio::test]
async fn identity_lists_visible_origins_but_never_hidden_names_or_reference_tokens() {
    let ev = event(-7, Some(190), None);
    let mut response = msg(190, peer_chat(), 77, None);
    response.fwd_from = Some(forwarded(Some(91)).into());
    let actions = id(
        &ev,
        vec![reply_read(190, response, vec![group(false, false)])],
    )
    .await;
    let text = &actions[0].text;
    assert!(text.contains("Reply message: 190"));
    assert!(text.contains("Reply sender: 77"));
    assert!(text.contains("Forward source: 91"));
    assert!(!text.contains("Forward source: 66"));
    let mut response = msg(190, peer_chat(), 77, None);
    response.fwd_from = Some(forwarded(None).into());
    let actions = id(
        &ev,
        vec![reply_read(190, response, vec![group(false, false)])],
    )
    .await;
    assert!(actions[0].text.contains("Forward source: Hidden"));
    assert!(!actions[0].text.contains("Private Hidden Name"));
    assert!(!actions[0].text.contains("Forward source: 66"));
}

#[tokio::test]
async fn identity_rejects_cross_topic_and_omits_protected_details() {
    let ev = event(FORUM, Some(190), Some(3));
    let actions = id(
        &ev,
        vec![
            resolve_forum(),
            forum_reply(190, msg(190, peer_forum(), 77, Some(4))),
        ],
    )
    .await;
    assert_eq!(actions[0].extra["topic_id"], json!(3));
    assert!(!actions[0].text.contains("Reply sender: 77"));
    let ev = event(-7, Some(190), None);
    let mut response = msg(190, peer_chat(), 77, None);
    response.fwd_from = Some(forwarded(Some(91)).into());
    let actions = id(
        &ev,
        vec![reply_read(190, response, vec![group(false, true)])],
    )
    .await;
    assert!(actions[0].text.contains("Reply message: 190"));
    assert!(!actions[0].text.contains("Reply sender"));
    assert!(!actions[0].text.contains("Forward source"));
}

#[tokio::test]
async fn profile_uses_visible_original_not_intermediate_and_refuses_hidden_origin() {
    let ev = event(-7, Some(190), None);
    let mut reply = msg(190, peer_chat(), 77, None);
    reply.fwd_from = Some(forwarded(Some(91)).into());
    let actions = run(
        "profile",
        &ev,
        "",
        vec![
            reply_read(190, reply, vec![group(false, false)]),
            raw::<f::users::GetFullUser>(full_user(91, None, false), |request| {
                let e::InputUser::FromMessage(from) = request.id else {
                    panic!("wrong source");
                };
                assert_eq!(from.user_id, 91);
                assert_eq!(from.msg_id, 190);
            }),
        ],
    )
    .await;
    assert!(actions[0].text.contains("ID: 91"));
    let mut reply = msg(190, peer_chat(), 77, None);
    reply.fwd_from = Some(forwarded(None).into());
    let actions = run(
        "profile",
        &ev,
        "",
        vec![reply_read(190, reply, vec![group(false, false)])],
    )
    .await;
    assert!(actions[0].text.contains("hidden"));
    assert!(!actions[0].text.contains("Private Hidden Name"));
}

fn topic_lookup(id: i32, peer: e::Peer, hidden: bool) -> Step {
    let topic = t::ForumTopic {
        my: false,
        closed: false,
        pinned: false,
        short: false,
        hidden,
        title_missing: false,
        id,
        date: 1,
        peer,
        title: "Fixture topic".into(),
        icon_color: 0,
        icon_emoji_id: None,
        top_message: 200,
        read_inbox_max_id: 0,
        read_outbox_max_id: 0,
        unread_count: 0,
        unread_mentions_count: 0,
        unread_reactions_count: 0,
        unread_poll_votes_count: 0,
        from_id: peer_user(42),
        notify_settings: t::PeerNotifySettings::from_bytes(&[0; 4]).unwrap().into(),
        draft: None,
    };
    raw::<f::messages::GetForumTopicsById>(
        t::messages::ForumTopics {
            order_by_create_date: false,
            count: 1,
            topics: vec![topic.into()],
            messages: vec![],
            chats: vec![],
            users: vec![],
            pts: 0,
        }
        .into(),
        |r| {
            assert_eq!(r.peer, input_forum());
            assert_eq!(r.topics, [3]);
        },
    )
}

#[tokio::test]
async fn identity_topic_title_only_for_current_visible_topic_and_peer() {
    let ev = event(FORUM, None, Some(3));
    let result = id(
        &ev,
        vec![resolve_forum(), topic_lookup(3, peer_forum(), false)],
    )
    .await;
    assert!(result[0].text.contains("Topic: 3"));
    assert!(result[0].text.contains("Topic title: Fixture topic"));
    assert_eq!(result[0].extra["topic_id"], json!(3));
    for (id_num, peer, hidden) in [
        (4, peer_forum(), false),
        (3, peer_chat(), false),
        (3, peer_forum(), true),
    ] {
        let result = id(
            &ev,
            vec![resolve_forum(), topic_lookup(id_num, peer, hidden)],
        )
        .await;
        assert!(result[0].text.contains("Topic: 3"));
        assert!(!result[0].text.contains("Fixture topic"));
    }
    let result = id(
        &ev,
        vec![
            resolve_forum(),
            Box::new(|_| anyhow::bail!("fixture error")),
        ],
    )
    .await;
    assert!(result[0].text.contains("Topic: 3"));
    assert!(!result[0].text.contains("fixture error"));
}

#[tokio::test]
async fn identity_localized_hidden_source_is_plain_text_and_does_not_reveal_name() -> Result<()> {
    let root = tempfile::tempdir()?;
    let lang = Catalog::load(root.path(), Some("zh-cn"));
    let ev = event(-7, Some(190), None);
    let mut response = msg(190, peer_chat(), 77, None);
    response.fwd_from = Some(forwarded(None).into());
    let actions = id_with_language(
        &ev,
        vec![reply_read(190, response, vec![group(false, false)])],
        lang,
    )
    .await;
    assert!(actions[0]
        .text
        .starts_with("对话: -7\n发送者: 42\n消息: 213"));
    assert!(actions[0].text.contains("转发来源: 已隐藏"));
    assert!(!actions[0].text.contains("Private Hidden Name"));
    let styles = styled_parts(&actions[0]);
    assert!(styles
        .iter()
        .any(|(style, text)| *style == "code" && text == "已隐藏"));
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn slow_identity_and_profile_have_one_owner_progress_before_final() -> Result<()> {
    struct DelayedReply {
        response: Value,
        calls: Mutex<Vec<&'static str>>,
    }

    #[async_trait]
    impl Host for DelayedReply {
        async fn invoke(&self, action: Action) -> Result<Value> {
            match action.op.as_str() {
                "raw" => {
                    self.calls.lock().unwrap().push("read started");
                    tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
                    self.calls.lock().unwrap().push("read completed");
                    Ok(self.response.clone())
                }
                "edit" => {
                    assert_eq!(action.chat_id, -7);
                    assert_eq!(action.message_id, Some(213));
                    assert_eq!(action.text, "Getting Telegram information…");
                    self.calls.lock().unwrap().push("progress");
                    Ok(Value::Null)
                }
                other => panic!("unexpected action {other}"),
            }
        }
    }

    for handler in ["id", "profile"] {
        let ev = event(-7, Some(190), None);
        let mut message = msg(190, peer_chat(), 77, None);
        message.fwd_from = Some(forwarded(None).into());
        let host = DelayedReply {
            response: boxed(page(vec![message], vec![group(false, false)])),
            calls: Mutex::new(vec![]),
        };
        let reg = json!({"plugin":pagermaid_user_commands::PLUGIN,"handler":handler});
        let actions = invoke(&reg, &ev, "", &host).await?.unwrap();
        assert_eq!(
            *host.calls.lock().unwrap(),
            ["read started", "progress", "read completed"]
        );
        let [final_edit] = actions.as_slice() else {
            panic!("expected one final edit")
        };
        assert_eq!(final_edit.message_id, Some(213));
        assert_eq!(final_edit.chat_id, -7);
        assert!(final_edit.text.to_ascii_lowercase().contains("hidden"));
        assert!(!final_edit.text.contains("Private Hidden Name"));
        assert!(!final_edit.text.contains("Getting Telegram information"));
    }
    Ok(())
}

#[tokio::test]
async fn id_does_not_fetch_media_permissions_for_a_text_reply() {
    let ev = event(-7, Some(190), None);
    let result = id(
        &ev,
        vec![reply_read(190, msg(190, peer_chat(), 77, None), vec![])],
    )
    .await;
    assert!(result[0].text.contains("Reply sender: 77"));
}
