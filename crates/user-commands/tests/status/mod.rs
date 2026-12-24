use super::*;
use std::time::Duration;

fn dialog(peer: e::Peer, top: i32, pinned: bool) -> e::Dialog {
    t::Dialog {
        pinned,
        unread_mark: false,
        view_forum_as_messages: false,
        peer,
        top_message: top,
        read_inbox_max_id: 0,
        read_outbox_max_id: 0,
        unread_count: 0,
        unread_mentions_count: 0,
        unread_reactions_count: 0,
        unread_poll_votes_count: 0,
        notify_settings: t::PeerNotifySettings::from_bytes(&[0; 4]).unwrap().into(),
        pts: None,
        draft: None,
        folder_id: None,
        ttl_period: None,
    }
    .into()
}

fn folder() -> e::Dialog {
    t::DialogFolder {
        pinned: true,
        folder: t::Folder {
            autofill_new_broadcasts: false,
            autofill_public_groups: false,
            autofill_new_correspondents: false,
            id: 1,
            title: "Archive".into(),
            photo: None,
        }
        .into(),
        peer: peer_user(55),
        top_message: 1,
        unread_muted_peers_count: 0,
        unread_unmuted_peers_count: 0,
        unread_muted_messages_count: 0,
        unread_unmuted_messages_count: 0,
    }
    .into()
}

fn empty_dialogs() -> e::messages::Dialogs {
    t::messages::Dialogs {
        dialogs: vec![],
        messages: vec![],
        chats: vec![],
        users: vec![],
    }
    .into()
}

#[tokio::test]
async fn stats_pages_by_the_last_peers_top_message_and_counts_unique_conversations() {
    let ev = event(FORUM, None, Some(3));
    let mut bot = user(7, "Bot");
    bot.bot = true;
    bot.bot_info_version = Some(1);
    let mut private = user(8, "Private");
    private.access_hash = Some(444);
    let mut top = msg(16, peer_user(8), 8, None);
    top.date = 1234;
    let mut other = msg(16, peer_forum(), 88, Some(3));
    other.date = 999;
    let first = t::messages::DialogsSlice {
        count: 6,
        dialogs: vec![
            folder(),
            dialog(peer_user(7), 15, true),
            dialog(peer_chat(), 12, false),
            dialog(peer_user(8), 16, false),
        ],
        messages: vec![other.into(), top.into()],
        users: vec![bot.into(), private.into(), user(77, "Incidental").into()],
        chats: vec![group(false, false)],
    }
    .into();
    let e::Chat::Channel(mut broadcast) = forum(false) else {
        unreachable!()
    };
    broadcast.id = 33;
    broadcast.megagroup = false;
    broadcast.forum = false;
    broadcast.broadcast = true;
    let last = t::messages::Dialogs {
        dialogs: vec![
            dialog(peer_chat(), 12, false),
            dialog(peer_forum(), 14, false),
            dialog(t::PeerChannel { channel_id: 33 }.into(), 11, false),
            dialog(peer_user(9), 10, false),
        ],
        messages: vec![],
        users: vec![t::UserEmpty { id: 9 }.into()],
        chats: vec![forum(false), broadcast.into()],
    }
    .into();
    let result = run(
        "stats",
        &ev,
        "",
        vec![
            raw::<f::messages::GetDialogs>(first, |r| {
                assert_eq!(
                    (
                        r.exclude_pinned,
                        r.folder_id,
                        r.offset_id,
                        r.offset_date,
                        r.offset_peer,
                        r.limit,
                        r.hash
                    ),
                    (false, None, 0, 0, e::InputPeer::Empty, 100, 0)
                );
            }),
            raw::<f::messages::GetDialogs>(last, |r| {
                assert!(r.exclude_pinned);
                assert_eq!(
                    (r.folder_id, r.offset_id, r.offset_date, r.offset_peer),
                    (
                        None,
                        16,
                        1234,
                        e::InputPeer::from(t::InputPeerUser {
                            user_id: 8,
                            access_hash: 444
                        })
                    )
                );
            }),
        ],
    )
    .await;
    assert_styled_reply(
        &result, &ev, "Conversation statistics\nTotal: 5\nPrivate chats: 1\nGroups: 1\nSupergroups: 1\nChannels: 1\nBots: 1",
        &[("bold", "Conversation statistics"), ("code", "5"), ("code", "1"), ("code", "1"), ("code", "1"), ("code", "1"), ("code", "1")],
    );
}

#[tokio::test]
async fn stats_advances_past_a_pinned_page_and_rejects_an_incomplete_page() {
    let ev = event(-7, None, None);
    let pin = t::messages::DialogsSlice {
        count: 2,
        dialogs: vec![dialog(peer_chat(), 11, true)],
        messages: vec![],
        chats: vec![],
        users: vec![],
    }
    .into();
    let archived = t::messages::Dialogs {
        dialogs: vec![dialog(peer_forum(), 18, false)],
        messages: vec![],
        chats: vec![forum(false)],
        users: vec![],
    }
    .into();
    let root = tempfile::tempdir().unwrap();
    let lang = Catalog::load(root.path(), Some("zh-cn"));
    let result = localized(
        "stats",
        &ev,
        "",
        vec![
            raw::<f::messages::GetDialogs>(pin, |_| {}),
            raw::<f::messages::GetDialogs>(archived, |r| {
                assert_eq!(
                    (r.exclude_pinned, r.offset_date, r.offset_peer),
                    (true, 0, e::InputPeer::Empty)
                )
            }),
        ],
        lang.clone(),
    )
    .await;
    assert!(result[0]
        .text
        .contains(&format!("{}: 2", lang.text("stats_dialogs", ""))));
    assert!(result[0]
        .text
        .contains(&format!("{}: 1", lang.text("stats_supergroup", ""))));
    let broken = t::messages::DialogsSlice {
        count: 5,
        dialogs: vec![dialog(peer_chat(), 5, false)],
        messages: vec![],
        users: vec![],
        chats: vec![],
    }
    .into();
    let failed = run(
        "stats",
        &ev,
        "",
        vec![raw::<f::messages::GetDialogs>(broken, |_| {})],
    )
    .await;
    assert_eq!(
        failed,
        vec![ev.response("Telegram returned an incomplete dialog list.")]
    );
}

fn nearest(country: &str, here: i32, near: i32) -> e::NearestDc {
    t::NearestDc {
        country: country.into(),
        this_dc: here,
        nearest_dc: near,
    }
    .into()
}
fn endpoint(id: i32) -> t::DcOption {
    t::DcOption {
        ipv6: false,
        media_only: false,
        tcpo_only: false,
        cdn: false,
        r#static: true,
        this_port_only: false,
        id,
        ip_address: "192.0.2.45".into(),
        port: 443,
        secret: None,
    }
}
fn config(options: Vec<t::DcOption>) -> e::Config {
    t::Config {
        default_p2p_contacts: false,
        preload_featured_stickers: false,
        revoke_pm_inbox: false,
        blocked_mode: false,
        force_try_ipv6: false,
        date: 1,
        expires: 100,
        test_mode: true,
        this_dc: 2,
        dc_options: options.into_iter().map(Into::into).collect(),
        dc_txt_domain_name: String::new(),
        chat_size_max: 0,
        megagroup_size_max: 0,
        forwarded_count_max: 0,
        online_update_period_ms: 0,
        offline_blur_timeout_ms: 0,
        offline_idle_timeout_ms: 0,
        online_cloud_timeout_ms: 0,
        notify_cloud_delay_ms: 0,
        notify_default_delay_ms: 0,
        push_chat_period_ms: 0,
        push_chat_limit: 0,
        edit_time_limit: 0,
        revoke_time_limit: 0,
        revoke_pm_time_limit: 0,
        rating_e_decay: 0,
        stickers_recent_limit: 0,
        channels_read_media_period: 0,
        tmp_sessions: None,
        call_receive_timeout_ms: 0,
        call_ring_timeout_ms: 0,
        call_connect_timeout_ms: 0,
        call_packet_timeout_ms: 0,
        me_url_prefix: String::new(),
        autoupdate_url_prefix: None,
        gif_search_username: None,
        venue_search_username: None,
        img_search_username: None,
        static_maps_provider: None,
        caption_length_max: 0,
        message_length_max: 0,
        webfile_dc_id: 0,
        suggested_lang_code: None,
        lang_pack_version: None,
        base_lang_pack_version: None,
        reactions_default: None,
        autologin_token: None,
    }
    .into()
}
fn dc_call(id: Option<i32>, config: bool, result: Result<Value>) -> Step {
    Box::new(move |a| {
        assert_eq!(a.op, "raw");
        assert_eq!(
            a.extra.get("dc_id").and_then(Value::as_i64),
            id.map(i64::from)
        );
        let expected = if config {
            [0x6b, 0x18, 0xf9, 0xc4]
        } else {
            [0x26, 0x30, 0xb3, 0x1f]
        };
        assert_eq!(STANDARD.decode(a.extra["tl"].as_str().unwrap())?, expected);
        result
    })
}

#[tokio::test]
async fn connection_renders_home_nearest_and_country_and_propagates_errors() {
    let ev = event(FORUM, None, Some(7));
    let root = tempfile::tempdir().unwrap();
    let lang = Catalog::load(root.path(), Some("zh-cn"));
    let actions = localized(
        "connection",
        &ev,
        "",
        vec![dc_call(None, false, Ok(boxed(nearest("US", 2, 4))))],
        lang.clone(),
    )
    .await;
    let heading = lang.text("connection_hint", "");
    assert_styled_reply(
        &actions,
        &ev,
        &format!(
            "{heading}\n{}: US\n{}: 2\n{}: 4",
            lang.text("connection_country", ""),
            lang.text("connection_dc", ""),
            lang.text("connection_nearest_dc", "")
        ),
        &[
            ("bold", heading),
            ("code", "US"),
            ("code", "2"),
            ("code", "4"),
        ],
    );
    for (result, message) in [
        (Err(anyhow::anyhow!("FLOOD_WAIT_17")), "FLOOD_WAIT (17 s)"),
        (
            Err(anyhow::anyhow!("session disconnected")),
            "Telegram connection failed.",
        ),
        (Ok(json!({"tl":"AAAAAA=="})), "Telegram connection failed."),
    ] {
        assert_eq!(
            run("connection", &ev, "", vec![dc_call(None, false, result)]).await,
            vec![ev.response(message)]
        );
    }
    assert!(run("pingdc", &ev, "192.0.2.70", vec![]).await[0]
        .text
        .contains("no arguments"));
}

struct TimedDc {
    script: Offline,
}

#[async_trait]
impl Host for TimedDc {
    async fn invoke(&self, action: Action) -> Result<Value> {
        let dc = action.extra.get("dc_id").and_then(Value::as_i64);
        let response = self.script.invoke(action).await?;
        match dc {
            Some(1) => tokio::time::sleep(Duration::from_millis(13)).await,
            Some(4) => tokio::time::sleep(Duration::from_secs(90)).await,
            _ => {}
        }
        Ok(response)
    }
}

#[tokio::test(start_paused = true)]
async fn pingdc_times_only_successful_confirmed_advertised_dcs_and_marks_failures() {
    let ev = event(-7, None, None);
    let mut ipv6 = endpoint(1);
    ipv6.ipv6 = true;
    ipv6.ip_address = "2001:db8::5".into();
    let mut cdn = endpoint(5);
    cdn.cdn = true;
    let mut media = endpoint(6);
    media.media_only = true;
    let mut tcpo = endpoint(7);
    tcpo.tcpo_only = true;
    let mut invalid = endpoint(8);
    invalid.port = 0;
    let options = vec![
        endpoint(3),
        endpoint(1),
        endpoint(2),
        ipv6,
        cdn,
        media,
        tcpo,
        invalid,
        endpoint(4),
    ];
    let steps = vec![
        dc_call(None, true, Ok(boxed(config(options)))),
        dc_call(Some(1), false, Ok(boxed(nearest("US", 1, 2)))),
        dc_call(Some(2), false, Err(anyhow::anyhow!("unreachable"))),
        dc_call(Some(3), false, Ok(boxed(nearest("US", 2, 2)))),
        dc_call(Some(4), false, Ok(boxed(nearest("US", 4, 2)))),
        Box::new({
            let expected = ev.response("Getting Telegram information…");
            move |action| {
                assert_eq!(action, expected);
                Ok(Value::Null)
            }
        }),
    ];
    let host = TimedDc {
        script: Offline {
            steps: Mutex::new(steps.into()),
            language: Catalog::default(),
        },
    };
    let actions = invoke(&registration("pingdc"), &ev, "", &host)
        .await
        .unwrap()
        .unwrap();
    assert_styled_reply(
        &actions, &ev, "Telegram RPC\nDC1: 13.000 ms\nDC2: Telegram connection failed.\nDC3: Telegram connection failed.\nDC4: Telegram request timed out.",
        &[("bold", "Telegram RPC"), ("code", "13.000 ms"), ("code", "Telegram connection failed."), ("code", "Telegram connection failed."), ("code", "Telegram request timed out.")],
    );
    assert!(host.script.steps.lock().unwrap().is_empty());
}

#[tokio::test]
async fn flood_wait_stops_dc_fanout_and_dialog_pagination_without_retry() {
    let ev = event(-7, None, None);
    let config = dc_call(
        None,
        true,
        Ok(boxed(config(vec![endpoint(3), endpoint(2)]))),
    );
    let flood = dc_call(
        Some(2),
        false,
        Err(anyhow::anyhow!(
            "rpc error 420: FLOOD_WAIT caused by help.getNearestDc (value: 31)"
        )),
    );
    assert_styled_reply(
        &run("pingdc", &ev, "", vec![config, flood]).await,
        &ev,
        "Telegram RPC\nDC2: FLOOD_WAIT (31 s)",
        &[("bold", "Telegram RPC"), ("code", "FLOOD_WAIT (31 s)")],
    );
    assert_eq!(
        run(
            "pingdc",
            &ev,
            "",
            vec![dc_call(None, true, Err(anyhow::anyhow!("disconnected")))]
        )
        .await,
        vec![ev.response("Telegram connection failed.")]
    );
    let mut m = msg(3, peer_chat(), 77, None);
    m.date = 22;
    let first = t::messages::DialogsSlice {
        count: 5,
        dialogs: vec![dialog(peer_chat(), 3, false)],
        users: vec![],
        chats: vec![],
        messages: vec![m.into()],
    }
    .into();
    let failed: Step = Box::new(|a| {
        let req = f::messages::GetDialogs::from_boxed_bytes(
            &STANDARD.decode(a.extra["tl"].as_str().unwrap())?,
        )?;
        assert_eq!((req.offset_id, req.offset_date), (3, 22));
        anyhow::bail!("FLOOD_WAIT_26")
    });
    assert_eq!(
        run(
            "stats",
            &ev,
            "",
            vec![raw::<f::messages::GetDialogs>(first, |_| {}), failed]
        )
        .await,
        vec![ev.response("FLOOD_WAIT (26 s)")]
    );
    assert!(run(
        "stats",
        &ev,
        "",
        vec![raw::<f::messages::GetDialogs>(empty_dialogs(), |_| {})]
    )
    .await[0]
        .text
        .contains("Total: 0"));
}

/// End-to-end time gate on an actual owner command, including the topic,
/// edit target, failure/receipt fallback and the exact boundary.
#[tokio::test(start_paused = true)]
async fn slow_owner_connection_adds_one_edit_only_after_a_second() {
    struct Wait {
        wait: Duration,
        start: tokio::time::Instant,
        edits: Mutex<Vec<(Duration, Action)>>,
        fail: bool,
    }
    #[async_trait]
    impl Host for Wait {
        async fn invoke(&self, action: Action) -> Result<Value> {
            match action.op.as_str() {
                "raw" => {
                    tokio::time::sleep(self.wait).await;
                    if self.fail {
                        anyhow::bail!("disconnected");
                    }
                    Ok(boxed(nearest("US", 1, 2)))
                }
                "edit" => {
                    self.edits
                        .lock()
                        .unwrap()
                        .push((self.start.elapsed(), action));
                    // Cosmetic edit failure leaves the command result alone.
                    anyhow::bail!("synthetic cosmetic write failure");
                }
                other => panic!("unexpected {other}"),
            }
        }
    }
    let ev = event(-7, None, Some(9));
    for (ms, expected, fail) in [
        (990, 0, false),
        (1000, 0, false),
        (1010, 1, false),
        (1050, 1, true),
    ] {
        let host = Wait {
            wait: Duration::from_millis(ms),
            start: tokio::time::Instant::now(),
            edits: Mutex::default(),
            fail,
        };
        let actions = invoke(&registration("connection"), &ev, "", &host)
            .await
            .unwrap()
            .unwrap();
        let [final_edit] = actions.as_slice() else {
            panic!("expected single result")
        };
        assert_eq!(final_edit.op, "edit");
        assert_eq!(final_edit.message_id, Some(ev.id));
        assert_eq!(final_edit.extra["topic_id"], 9);
        assert!(final_edit.text.contains(if fail {
            "Telegram connection failed"
        } else {
            "US"
        }));
        let edits = host.edits.lock().unwrap();
        assert_eq!(edits.len(), expected);
        if let Some((elapsed, action)) = edits.first() {
            assert!(*elapsed >= Duration::from_secs(1));
            assert_eq!(action, &ev.response("Getting Telegram information…"));
        }
    }
}

/// Optional real-clock replay; no Telegram connection and no mocked clock.
/// Use --ignored --nocapture to report the measured handler/notice times.
#[tokio::test]
#[ignore = "uses wall time for an offline latency probe"]
async fn measure_owner_command_progress_on_the_wall_clock() {
    use std::time::Instant;
    struct Measured {
        start: Instant,
        latency: Duration,
        notices: Mutex<Vec<Duration>>,
    }
    #[async_trait]
    impl Host for Measured {
        async fn invoke(&self, action: Action) -> Result<Value> {
            match action.op.as_str() {
                "raw" => {
                    tokio::time::sleep(self.latency).await;
                    Ok(boxed(nearest("US", 1, 2)))
                }
                "edit" => {
                    self.notices.lock().unwrap().push(self.start.elapsed());
                    Ok(Value::Null)
                }
                other => panic!("unexpected {other}"),
            }
        }
    }
    for (ms, count) in [(40, 0), (1250, 1)] {
        let host = Measured {
            start: Instant::now(),
            latency: Duration::from_millis(ms),
            notices: Mutex::default(),
        };
        let ev = event(-7, None, Some(9));
        let outcome = invoke(&registration("connection"), &ev, "", &host)
            .await
            .unwrap()
            .unwrap();
        assert!(outcome[0].text.contains("US"));
        let elapsed = host.start.elapsed();
        let edits = host.notices.lock().unwrap();
        assert_eq!(edits.len(), count);
        if let Some(&notice) = edits.first() {
            assert!(notice >= Duration::from_secs(1) && notice <= elapsed);
        }
        eprintln!(
            "connection: simulated RPC {}ms; command {:?}; progress {:?}",
            ms, elapsed, *edits
        );
    }
}
