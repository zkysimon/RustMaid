use super::*;

#[tokio::test]
async fn plugin_document_download_reads_only_the_selected_unprotected_reply() {
    for protected in [false, true] {
        let bytes = b"# fixture\n";
        let mut reply = msg(111, peer_chat(), 9, None);
        reply.media = Some(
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
                        size: bytes.len() as i64,
                        thumbs: None,
                        video_thumbs: None,
                        dc_id: 3,
                        attributes: vec![t::DocumentAttributeFilename {
                            file_name: "sample.py".into(),
                        }
                        .into()],
                    }
                    .into(),
                ),
            }
            .into(),
        );
        let mut requests = vec![reply_read(111, reply, vec![group(false, protected)])];
        if !protected {
            requests.push(Box::new(move |action| {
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
            }));
        }
        let host = Offline {
            steps: Mutex::new(requests.into()),
            enable_log_fixture: false,
            language: Catalog::default(),
        };
        let result =
            pagermaid_user_commands::read_plugin_document(&event(-7, Some(111), None), &host).await;
        if protected {
            assert!(result.is_err());
        } else {
            assert_eq!(result.unwrap(), Some(("sample".to_owned(), bytes.to_vec())));
        }
        assert!(host.steps.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn system_log_document_sends_only_public_records_in_the_original_topic() {
    let public = b"[7] Restart confirmation is pending\n";
    let host = Offline {
        steps: Mutex::new(
            vec![
                resolve_forum(),
                raw::<f::upload::SaveFilePart>(true, move |part| assert_eq!(part.bytes, public)),
                raw::<f::messages::SendMedia>(e::Updates::TooLong, |req| {
                    assert_eq!(req.peer, input_forum());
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
                }),
                raw::<f::channels::DeleteMessages>(affected(), |req| assert_eq!(req.id, [213])),
            ]
            .into(),
        ),
        enable_log_fixture: false,
        language: Catalog::default(),
    };
    let source = event(FORUM, Some(120), Some(17));
    let chat =
        pagermaid_user_commands::LogChat::from_command(&source, &host, Some(&FORUM.to_string()))
            .await
            .unwrap();
    chat.send("[7] Restart confirmation is pending\n[8] synthetic_private_data\n[9] Restart confirmation is pending: secret\n[token] Restart confirmation is pending\n", &Catalog::default()).await.unwrap();
    assert!(host.steps.lock().unwrap().is_empty());
}

#[tokio::test]
async fn plugin_upload_sends_snapshot_to_original_forum_reply_and_deletes_only_the_command() {
    let bytes = b"# inert package\n";
    let host = Offline {
        steps: Mutex::new(
            vec![
                resolve_forum(),
                raw::<f::upload::SaveFilePart>(true, move |part| {
                    assert_eq!(part.file_part, 0);
                    assert_eq!(part.bytes, bytes);
                }),
                raw::<f::messages::SendMedia>(e::Updates::TooLong, |req| {
                    assert_eq!(req.peer, input_forum());
                    let Some(e::InputReplyTo::Message(reply)) = req.reply_to else {
                        panic!("missing reply");
                    };
                    assert_eq!((reply.reply_to_msg_id, reply.top_msg_id), (120, Some(17)));
                    let e::InputMedia::UploadedDocument(doc) = req.media else {
                        panic!("not a document");
                    };
                    assert_eq!(
                        doc.attributes,
                        vec![e::DocumentAttribute::from(t::DocumentAttributeFilename {
                            file_name: "sample.py".into()
                        })]
                    );
                    let e::InputFile::File(file) = doc.file else {
                        panic!("missing upload");
                    };
                    assert_eq!(file.name, "sample.py");
                    assert_eq!(file.parts, 1);
                    assert_eq!(req.message, "caption");
                }),
                raw::<f::channels::DeleteMessages>(affected(), |req| {
                    assert_eq!(req.channel, channel());
                    assert_eq!(req.id, [213]);
                }),
            ]
            .into(),
        ),
        enable_log_fixture: false,
        language: Catalog::default(),
    };
    pagermaid_user_commands::send_plugin_document(
        &event(FORUM, Some(120), Some(17)),
        &host,
        "sample",
        bytes,
        "caption",
    )
    .await
    .unwrap();
    assert!(host.steps.lock().unwrap().is_empty());
}
