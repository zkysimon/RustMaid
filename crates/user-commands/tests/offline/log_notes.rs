use super::*;

fn enabled() -> Step {
    Box::new(|action| {
        assert_eq!(action.op, "account.log_enabled");
        Ok(json!(true))
    })
}

#[tokio::test]
async fn marked_note_does_not_override_a_protected_reply_or_confirm_a_failed_send() {
    let reply = event(-7, Some(10), None);
    let mut protected = msg(10, peer_chat(), 77, None);
    protected.noforwards = true;
    let actions = run(
        "log",
        &reply,
        "**note**",
        vec![enabled(), reply_read(10, protected, vec![])],
    )
    .await;
    assert_eq!(actions, vec![reply.response("This content is protected.")]);

    let source = event(FORUM, None, Some(3));
    let actions = run(
        "log",
        &source,
        "**note**",
        vec![
            enabled(),
            Box::new(|action| {
                assert_eq!(action.op, "raw");
                let bytes = STANDARD.decode(action.extra["tl"].as_str().unwrap())?;
                let request = f::messages::SendMessage::from_boxed_bytes(&bytes)?;
                assert_eq!(request.peer, e::InputPeer::PeerSelf);
                assert!(request.reply_to.is_none());
                assert_eq!(request.message, "note");
                anyhow::bail!("FLOOD_WAIT_9");
            }),
        ],
    )
    .await;
    assert_eq!(
        actions,
        vec![source.response("Telegram rate-limited this action. Try again later.")]
    );
}

fn command(text: &str, entities: Vec<e::MessageEntity>) -> Event {
    let mut event = event(-7, None, None);
    event.text = text.into();
    let mut message = msg(event.id as i32, peer_chat(), 42, None);
    message.message = text.into();
    message.entities = Some(entities);
    let update = e::Update::from(t::UpdateNewMessage {
        message: message.into(),
        pts: 1,
        pts_count: 1,
    });
    event.raw.as_mut().unwrap()["tl"] = STANDARD.encode(update.to_bytes()).into();
    event
}

fn sorted_entities(entities: &[e::MessageEntity]) -> Vec<Vec<u8>> {
    let mut boxed: Vec<_> = entities.iter().map(|entity| entity.to_bytes()).collect();
    boxed.sort();
    boxed
}

macro_rules! entity {
    ($kind:ident, $offset:expr, $length:expr $(, $key:ident: $value:expr)*) => {
        e::MessageEntity::from(t::$kind {
            offset: $offset, length: $length, $($key: $value,)*
        })
    };
}

#[tokio::test]
async fn saved_notes_match_the_two_v1514_markdown_parsers() {
    // Visible text and TL payloads from historical-markdown.json. The SDKs
    // disagree only on the order of coextensive Bold and Blockquote entities.
    let cases = [
        (
            "**A __b😀__ Z**",
            "A b😀 Z",
            vec![
                entity!(MessageEntityBold, 0, 7),
                entity!(MessageEntityItalic, 2, 3),
            ],
        ),
        (
            "**粗体** __斜体__ --下划线-- ~~删除~~ ||剧透||",
            "粗体 斜体 下划线 删除 剧透",
            vec![
                entity!(MessageEntityBold, 0, 2),
                entity!(MessageEntityItalic, 3, 2),
                entity!(MessageEntityUnderline, 6, 3),
                entity!(MessageEntityStrike, 10, 2),
                entity!(MessageEntitySpoiler, 13, 2),
            ],
        ),
        (
            "> first\n> 😺 second",
            "first\n😺 second",
            vec![entity!(MessageEntityBlockquote, 0, 15, collapsed: false)],
        ),
        (
            "**> first\n> second||",
            "first\nsecond",
            vec![entity!(MessageEntityBlockquote, 0, 12, collapsed: true)],
        ),
        (
            "> **hello**",
            "hello",
            vec![
                entity!(MessageEntityBold, 0, 5),
                entity!(MessageEntityBlockquote, 0, 5, collapsed: false),
            ],
        ),
        (
            "`**literal**`",
            "**literal**",
            vec![entity!(MessageEntityCode, 0, 11)],
        ),
        (
            "```python\nvalue = 1\n```",
            "value = 1",
            vec![entity!(MessageEntityPre, 0, 9, language: "python".into())],
        ),
        (
            "[链接😀](https://example.org/a)",
            "链接😀",
            vec![entity!(MessageEntityTextUrl, 0, 4, url: "https://example.org/a".into())],
        ),
        (
            "[**link**](https://example.org/)",
            "**link**",
            vec![entity!(MessageEntityTextUrl, 0, 8, url: "https://example.org/".into())],
        ),
        (
            "\\**literal**",
            "\\literal",
            vec![entity!(MessageEntityBold, 1, 7)],
        ),
        (
            "![😀](tg://emoji?id=12345)",
            "😀",
            vec![entity!(MessageEntityCustomEmoji, 0, 2, document_id: 12345)],
        ),
    ];
    for (note, text, expected) in cases {
        let event = command(&format!("🪶!!存笔记 {note}"), vec![]);
        let actions = run(
            "uslog",
            &event,
            note,
            vec![
                enabled(),
                raw::<f::messages::SendMessage>(e::Updates::TooLong, move |r| {
                    assert_eq!(r.peer, e::InputPeer::PeerSelf);
                    assert_eq!(r.message, text, "source {note:?}");
                    assert_eq!(
                        sorted_entities(r.entities.as_deref().unwrap()),
                        sorted_entities(&expected),
                        "source {note:?}"
                    );
                }),
            ],
        )
        .await;
        assert_eq!(actions, vec![event.response("Logged.")]);
    }
}

#[tokio::test]
async fn quotes_keep_native_styles_and_fenced_code_is_opaque() {
    let note = "> **head** <b>x</b>\n> **literal** 😀\n```rs\n> __raw__\n\nkeep\n```\n**end**";
    let event = command(
        &format!("🪶!!存笔记 {note}"),
        vec![
            entity!(MessageEntityCode, 30, 11),
            entity!(MessageEntityCustomEmoji, 42, 2, document_id: 707),
        ],
    );
    let actions = run(
        "log",
        &event,
        note,
        vec![
            enabled(),
            raw::<f::messages::SendMessage>(e::Updates::TooLong, |r| {
                assert_eq!(r.peer, e::InputPeer::PeerSelf);
                assert_eq!(
                    r.message,
                    "head <b>x</b>\n**literal** 😀\n> __raw__\n\nkeep\nend"
                );
                let expected = [
                    entity!(MessageEntityBlockquote, 0, 28, collapsed: false),
                    entity!(MessageEntityBold, 0, 4),
                    entity!(MessageEntityCode, 14, 11),
                    entity!(MessageEntityCustomEmoji, 26, 2, document_id: 707),
                    entity!(MessageEntityPre, 29, 15, language: "rs".into()),
                    entity!(MessageEntityBold, 45, 3),
                ];
                assert_eq!(
                    sorted_entities(r.entities.as_deref().unwrap()),
                    sorted_entities(&expected)
                );
            }),
            delete(vec![213]),
        ],
    )
    .await;
    assert!(actions.is_empty());
}

#[tokio::test]
async fn a_native_quote_or_crossing_style_takes_priority_over_quote_markers() {
    let note = "> old\n> next\ntail";
    let head = ",uslog ";
    for (source, saved) in [
        (
            entity!(MessageEntityBlockquote, 9, 3, collapsed: true),
            entity!(MessageEntityBlockquote, 2, 3, collapsed: true),
        ),
        (
            entity!(MessageEntityItalic, 17, 5),
            entity!(MessageEntityItalic, 10, 5),
        ),
    ] {
        let event = command(&format!("{head}{note}"), vec![source]);
        let actions = run(
            "uslog",
            &event,
            note,
            vec![
                enabled(),
                raw::<f::messages::SendMessage>(e::Updates::TooLong, move |r| {
                    assert_eq!(r.message, note);
                    assert_eq!(r.entities.unwrap(), vec![saved]);
                }),
            ],
        )
        .await;
        assert_eq!(actions, vec![event.response("Logged.")]);
    }
}

#[tokio::test]
async fn delimiters_around_a_native_link_do_not_capture_the_next_span() {
    let note = "**x** / **yes**";
    let event = command(
        &format!(",uslog {note}"),
        vec![t::MessageEntityTextUrl {
            offset: 9,
            length: 1,
            url: "https://example.org/x".into(),
        }
        .into()],
    );
    let actions = run(
        "uslog",
        &event,
        note,
        vec![
            enabled(),
            raw::<f::messages::SendMessage>(e::Updates::TooLong, |r| {
                assert_eq!(r.message, "**x** / yes");
                assert!(matches!(r.entities.as_deref(), Some([
                e::MessageEntity::TextUrl(link), e::MessageEntity::Bold(bold),
            ]) if (link.offset, link.length) == (2, 1) && (bold.offset, bold.length) == (8, 3)));
            }),
        ],
    )
    .await;
    assert_eq!(actions, vec![event.response("Logged.")]);
}

#[tokio::test]
async fn log_rebases_native_entities_and_only_parses_unstyled_text() {
    let head = "🪶!!存笔记 ";
    let cut = head.encode_utf16().count() as i32;
    let body = "**保留** __新__ 😀\ncode() 🔗 Ada";
    let event = command(
        &format!("{head}{body}"),
        vec![
            t::MessageEntityBotCommand {
                offset: 0,
                length: cut - 1,
            }
            .into(),
            t::MessageEntityBold {
                offset: cut - 1,
                length: 7,
            }
            .into(),
            t::MessageEntityCustomEmoji {
                offset: cut + 13,
                length: 2,
                document_id: 707,
            }
            .into(),
            t::MessageEntityPre {
                offset: cut + 16,
                length: 6,
                language: "rust".into(),
            }
            .into(),
            t::MessageEntityTextUrl {
                offset: cut + 23,
                length: 2,
                url: "https://example.org/🪶".into(),
            }
            .into(),
            t::MessageEntityMentionName {
                offset: cut + 26,
                length: 3,
                user_id: 77,
            }
            .into(),
        ],
    );
    let random_ids = Arc::new(Mutex::new(Vec::new()));
    for _ in 0..2 {
        let ids = random_ids.clone();
        let actions = run(
            "log",
            &event,
            body,
            vec![
                enabled(),
                raw::<f::messages::SendMessage>(e::Updates::TooLong, move |r| {
                    assert_eq!(r.peer, e::InputPeer::PeerSelf);
                    assert!(r.reply_to.is_none());
                    ids.lock().unwrap().push(r.random_id);
                    assert_eq!(r.message, "**保留** 新 😀\ncode() 🔗 Ada");
                    assert_eq!(
                        r.entities.unwrap(),
                        vec![
                            e::MessageEntity::from(t::MessageEntityBold {
                                offset: 0,
                                length: 6
                            }),
                            t::MessageEntityItalic {
                                offset: 7,
                                length: 1
                            }
                            .into(),
                            t::MessageEntityCustomEmoji {
                                offset: 9,
                                length: 2,
                                document_id: 707
                            }
                            .into(),
                            t::MessageEntityPre {
                                offset: 12,
                                length: 6,
                                language: "rust".into()
                            }
                            .into(),
                            t::MessageEntityTextUrl {
                                offset: 19,
                                length: 2,
                                url: "https://example.org/🪶".into()
                            }
                            .into(),
                            t::InputMessageEntityMentionName {
                                offset: 22,
                                length: 3,
                                user_id: t::InputUserFromMessage {
                                    peer: input_chat(),
                                    msg_id: 213,
                                    user_id: 77
                                }
                                .into(),
                            }
                            .into(),
                        ]
                    );
                }),
                delete(vec![213]),
            ],
        )
        .await;
        assert!(actions.is_empty());
    }
    let ids = random_ids.lock().unwrap();
    assert_eq!(ids[0], ids[1]);
}

#[tokio::test]
async fn uslog_formats_legacy_markup_and_preserves_a_literal_link_destination() {
    let head = "::Archive ";
    let body = "  **A😀** __B__ --C-- ~~D~~ ||E|| `**literal**`\n```rs\nx < y\n```\n[site](https://example.org/a_(b)) ![😀](tg://emoji?id=987) **open  ";
    let text = format!("{head}{body}");
    let url = "https://example.org/a_(b)";
    let offset = text[..text.find(url).unwrap()].encode_utf16().count() as i32;
    let event = command(
        &text,
        vec![t::MessageEntityUrl {
            offset,
            length: url.len() as i32,
        }
        .into()],
    );
    let actions = run("uslog", &event, body, vec![
        enabled(),
        raw::<f::messages::SendMessage>(e::Updates::TooLong, |r| {
            assert_eq!(r.peer, e::InputPeer::PeerSelf);
            assert!(r.reply_to.is_none());
            assert_eq!(r.message, "  A😀 B C D E **literal**\nx < y\nsite 😀 **open  ");
            let entities = r.entities.unwrap();
            let utf16: Vec<_> = r.message.encode_utf16().collect();
            let slices: Vec<_> = entities.iter().map(|e| {
                let start = e.offset() as usize;
                String::from_utf16(&utf16[start..start + e.length() as usize]).unwrap()
            }).collect();
            assert_eq!(slices, ["A😀", "B", "C", "D", "E", "**literal**", "x < y", "site", "😀"]);
            assert!(matches!(entities.as_slice(), [
                e::MessageEntity::Bold(_), e::MessageEntity::Italic(_), e::MessageEntity::Underline(_),
                e::MessageEntity::Strike(_), e::MessageEntity::Spoiler(_), e::MessageEntity::Code(_),
                e::MessageEntity::Pre(pre), e::MessageEntity::TextUrl(link), e::MessageEntity::CustomEmoji(emoji),
            ] if pre.language == "rs" && link.url == "https://example.org/a_(b)" && emoji.document_id == 987));
        }),
    ]).await;
    assert_eq!(actions, vec![event.response("Logged.")]);
}

#[tokio::test]
async fn native_code_is_opaque_and_command_only_or_invalid_spans_do_not_claim_the_note() {
    // The alias itself also appears in the note. Only the router's final argument slice counts.
    let head = "🎵!!保留 ";
    let cut = head.encode_utf16().count() as i32;
    let body = "保留 **a [x](https://example.org)** 😀 **new** ~~ ~~";
    let code = "**a [x](https://example.org)**";
    let emoji = "保留 ".encode_utf16().count() as i32 + code.len() as i32 + 1;
    let event = command(
        &format!("{head}{body}"),
        vec![
            t::MessageEntityBold {
                offset: 0,
                length: cut,
            }
            .into(),
            t::MessageEntityCode {
                offset: cut + 3,
                length: code.len() as i32,
            }
            .into(),
            // Bad captured/replayed offsets must not split an emoji or overflow a TL range.
            t::MessageEntityItalic {
                offset: cut + emoji + 1,
                length: 1,
            }
            .into(),
            t::MessageEntityUnderline {
                offset: i32::MAX,
                length: 2,
            }
            .into(),
        ],
    );
    let actions = run(
        "uslog",
        &event,
        body,
        vec![
            enabled(),
            raw::<f::messages::SendMessage>(e::Updates::TooLong, move |r| {
                assert_eq!(r.peer, e::InputPeer::PeerSelf);
                assert_eq!(r.message, format!("保留 {code} 😀 new ~~ ~~"));
                assert_eq!(
                    r.entities.unwrap(),
                    vec![
                        e::MessageEntity::from(t::MessageEntityCode {
                            offset: 3,
                            length: code.len() as i32
                        }),
                        t::MessageEntityBold {
                            offset: emoji + 3,
                            length: 3
                        }
                        .into(),
                    ]
                );
            }),
        ],
    )
    .await;
    assert_eq!(actions, vec![event.response("Logged.")]);
}
