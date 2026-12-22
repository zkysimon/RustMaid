use super::*;

fn package_media(filename: &str, size: i64) -> e::MessageMedia {
    t::MessageMediaDocument {
        nopremium: false,
        spoiler: false,
        video: false,
        round: false,
        voice: false,
        alt_documents: None,
        video_cover: None,
        video_timestamp: None,
        ttl_seconds: None,
        document: Some(
            t::Document {
                id: 71,
                access_hash: 72,
                file_reference: vec![73],
                date: 0,
                mime_type: "text/plain".into(),
                size,
                thumbs: None,
                video_thumbs: None,
                dc_id: 3,
                attributes: vec![t::DocumentAttributeFilename {
                    file_name: filename.into(),
                }
                .into()],
            }
            .into(),
        ),
    }
    .into()
}

fn download_part(bytes: &'static [u8]) -> Step {
    Box::new(move |action| {
        assert_eq!(action.op, "raw");
        assert_eq!(action.extra["dc_id"], 3);
        let body = STANDARD.decode(action.extra["tl"].as_str().unwrap())?;
        let req = f::upload::GetFile::from_boxed_bytes(&body)?;
        let e::InputFileLocation::InputDocumentFileLocation(location) = req.location else {
            panic!("wrong file request");
        };
        assert_eq!(
            (location.id, location.access_hash, location.file_reference),
            (71, 72, vec![73])
        );
        assert_eq!(req.offset, 0);
        Ok(boxed(e::upload::File::from(t::upload::File {
            r#type: e::storage::FileType::FileUnknown,
            mtime: 0,
            bytes: bytes.to_vec(),
        })))
    })
}

#[tokio::test]
async fn plugin_document_download_reads_only_the_selected_unprotected_reply() {
    for (filename, protected, legacy_reader) in [
        ("sample.py", false, true),
        ("sample.py", false, false),
        ("sample.tar.gz", false, false),
        ("sample.tar.gz", true, false),
    ] {
        let bytes = b"# fixture\n";
        let mut reply = msg(111, peer_chat(), 9, None);
        reply.media = Some(package_media(filename, bytes.len() as i64));
        let mut requests = vec![reply_read(111, reply, vec![group(false, protected)])];
        if !protected {
            requests.push(download_part(bytes));
        }
        let host = Offline {
            steps: Mutex::new(requests.into()),
            language: Catalog::default(),
        };
        let ev = event(-7, Some(111), None);
        let result = if legacy_reader {
            pagermaid_user_commands::read_plugin_document(&ev, &host).await
        } else {
            pagermaid_user_commands::read_package_document(&ev, &host).await
        };
        if protected {
            assert!(result.is_err());
        } else {
            let expected = if legacy_reader { "sample" } else { filename };
            assert_eq!(result.unwrap(), Some((expected.to_owned(), bytes.to_vec())));
        }
        assert!(host.steps.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn original_archive_requires_matching_message_id_and_valid_unprotected_media() {
    let bytes = b"original";
    for (id, size, protected) in [
        (213, 8, false),
        (214, 8, false),
        (213, 8, true),
        (213, 16 * 1024 * 1024 + 1, false),
    ] {
        let mut ev = event(-7, None, None);
        let mut message = msg(id, peer_chat(), 42, None);
        message.media = Some(package_media("library.tar.gz", size));
        message.noforwards = protected;
        let update: e::Update = t::UpdateNewMessage {
            message: message.into(),
            pts: 1,
            pts_count: 1,
        }
        .into();
        ev.raw.as_mut().unwrap()["tl"] = STANDARD.encode(update.to_bytes()).into();
        let mut requests = vec![];
        if id == 213 && size == 8 && !protected {
            requests.push(raw::<f::messages::GetChats>(
                t::messages::Chats {
                    chats: vec![group(false, false)],
                }
                .into(),
                |request| assert_eq!(request.id, [7]),
            ));
            requests.push(download_part(bytes));
        }
        let host = Offline {
            steps: Mutex::new(requests.into()),
            language: Catalog::default(),
        };
        let selected = pagermaid_user_commands::read_package_document(&ev, &host).await;
        if id != 213 {
            assert!(selected.unwrap().is_none());
        } else if size != 8 || protected {
            assert!(selected.is_err());
        } else {
            assert_eq!(
                selected.unwrap(),
                Some(("library.tar.gz".into(), bytes.to_vec()))
            );
        }
        assert!(host.steps.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn system_log_document_sends_only_public_records_to_saved_messages() {
    let public = b"[7] Restart confirmation is pending\n";
    let host = Offline {
        steps: Mutex::new(
            vec![
                raw::<f::upload::SaveFilePart>(true, move |part| assert_eq!(part.bytes, public)),
                raw::<f::messages::SendMedia>(e::Updates::TooLong, |req| {
                    assert_eq!(req.peer, e::InputPeer::PeerSelf);
                    let Some(e::InputReplyTo::Message(reply)) = req.reply_to else {
                        panic!("missing reply")
                    };
                    assert_eq!((reply.reply_to_msg_id, reply.top_msg_id), (120, Some(17)));
                    let e::InputMedia::UploadedDocument(doc) = req.media else {
                        panic!("missing document")
                    };
                    assert_eq!(doc.mime_type, "text/plain");
                    let e::InputFile::File(file) = doc.file else {
                        panic!("missing file")
                    };
                    assert_eq!(file.name, "pagermaid.log.txt");
                    assert_eq!(req.message, "Log file of RustMaid.");
                    assert!(req.entities.is_none());
                }),
                delete(vec![213]),
            ]
            .into(),
        ),
        language: Catalog::default(),
    };
    for ev in [
        event(FORUM, None, None),
        event(77, None, None),
        Event {
            outgoing: false,
            ..event(42, None, None)
        },
        Event {
            sender_id: 77,
            ..event(42, None, None)
        },
        Event {
            raw: None,
            ..event(42, None, None)
        },
    ] {
        assert!(pagermaid_user_commands::LogChat::from_command(&ev, &host).is_err());
    }
    let source = event(42, Some(120), Some(17));
    let chat = pagermaid_user_commands::LogChat::from_command(&source, &host).unwrap();
    chat.send("[7] Restart confirmation is pending\n[8] synthetic_private_data\n[9] Restart confirmation is pending: secret\n[token] Restart confirmation is pending\n", &Catalog::default()).await.unwrap();
    assert!(host.steps.lock().unwrap().is_empty());
}

#[tokio::test]
async fn plugin_upload_sends_snapshot_to_original_forum_reply_and_deletes_only_the_command() {
    const TITLE: &str = "📦 管理器";
    const ARCHIVE: &str = "🧩`name`.tar.gz";
    const PLAIN: &str = "**caption** `literal`";
    let archive_id = Arc::new(std::sync::OnceLock::new());
    for (filename, mime, titled) in [
        ("sample.py", "text/x-python", false),
        (ARCHIVE, "application/gzip", false),
        (ARCHIVE, "application/gzip", true),
    ] {
        let bytes = b"# inert package\n";
        let archive_id = archive_id.clone();
        let host = Offline {
            steps: Mutex::new(
                vec![
                    resolve_forum(),
                    raw::<f::upload::SaveFilePart>(true, move |part| {
                        assert_eq!(part.file_part, 0);
                        assert_eq!(part.bytes, bytes);
                    }),
                    raw::<f::messages::SendMedia>(e::Updates::TooLong, move |req| {
                        assert_eq!(req.peer, input_forum());
                        let Some(e::InputReplyTo::Message(reply)) = req.reply_to else {
                            panic!("missing reply");
                        };
                        assert_eq!((reply.reply_to_msg_id, reply.top_msg_id), (120, Some(17)));
                        let e::InputMedia::UploadedDocument(doc) = req.media else {
                            panic!("not a document");
                        };
                        assert_eq!(doc.mime_type, mime);
                        assert_eq!(
                            doc.attributes,
                            vec![e::DocumentAttribute::from(t::DocumentAttributeFilename {
                                file_name: filename.into()
                            })]
                        );
                        let e::InputFile::File(file) = doc.file else {
                            panic!("missing upload");
                        };
                        assert_eq!(file.name, filename);
                        assert_eq!(file.parts, 1);
                        if filename == ARCHIVE {
                            assert_eq!(req.random_id, *archive_id.get_or_init(|| req.random_id));
                        }
                        if titled {
                            assert_eq!(req.message, format!("{TITLE}\n\n{filename}"));
                            // Each emoji occupies two UTF-16 units on the wire.
                            let expected: Vec<e::MessageEntity> = vec![
                                t::MessageEntityBold {
                                    offset: 0,
                                    length: 6,
                                }
                                .into(),
                                t::MessageEntityCode {
                                    offset: 8,
                                    length: 15,
                                }
                                .into(),
                            ];
                            assert_eq!(req.entities, Some(expected));
                        } else {
                            assert_eq!(req.message, PLAIN);
                            assert!(req.entities.is_none());
                        }
                    }),
                    raw::<f::channels::DeleteMessages>(affected(), |req| {
                        assert_eq!(req.channel, channel());
                        assert_eq!(req.id, [213]);
                    }),
                ]
                .into(),
            ),
            language: Catalog::default(),
        };
        let ev = event(FORUM, Some(120), Some(17));
        if titled {
            pagermaid_user_commands::send_titled_package_document(
                &ev, &host, filename, bytes, TITLE,
            )
            .await
            .unwrap();
        } else if let Some(name) = filename.strip_suffix(".py") {
            pagermaid_user_commands::send_plugin_document(&ev, &host, name, bytes, PLAIN)
                .await
                .unwrap();
        } else {
            pagermaid_user_commands::send_package_document(&ev, &host, filename, bytes, PLAIN)
                .await
                .unwrap();
        }
        assert!(host.steps.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn package_transport_rejects_paths_unsupported_formats_and_nonowner_commands_before_rpc() {
    let host = Offline {
        steps: Mutex::default(),
        language: Catalog::default(),
    };
    let ev = event(-7, None, None);
    for invalid in [
        "../a.py",
        "AUX.tar.gz",
        "dir\\a.py",
        "a:secret.py",
        ".tar.gz",
        ".hidden.py",
        "sample.zip",
    ] {
        assert!(
            pagermaid_user_commands::send_package_document(&ev, &host, invalid, b"data", "")
                .await
                .is_err()
        );
    }
    let incoming = Event {
        outgoing: false,
        ..ev
    };
    assert!(pagermaid_user_commands::send_package_document(
        &incoming,
        &host,
        "sample.tar.gz",
        b"data",
        ""
    )
    .await
    .is_err());
    assert!(pagermaid_user_commands::send_titled_package_document(
        &incoming,
        &host,
        "sample.tar.gz",
        b"data",
        "Title"
    )
    .await
    .is_err());
    assert!(
        pagermaid_user_commands::read_package_document(&incoming, &host)
            .await
            .is_err()
    );
    let mut cross_chat = event(-7, Some(111), None);
    cross_chat.raw.as_mut().unwrap()["reply_to_peer_id"] = json!(-8);
    assert!(
        pagermaid_user_commands::read_package_document(&cross_chat, &host)
            .await
            .is_err()
    );
}
