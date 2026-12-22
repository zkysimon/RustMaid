use grammers_client::tl::{
    enums::{PageBlock, PageListItem},
    Deserializable, Serializable,
};

use super::*;

fn native(text: &str, entities: &[MessageEntity]) -> Vec<PageBlock> {
    let input = from_formatted(text, entities).expect("representable rich message");
    let packet = input.to_bytes();
    assert_eq!(&packet[..4], &0xe4c449fc_u32.to_le_bytes());
    let InputRichMessage::Message(decoded) = InputRichMessage::from_bytes(&packet).unwrap() else {
        panic!("expected the layer-233 block constructor");
    };
    assert!(!decoded.rtl && !decoded.noautolink);
    assert!(decoded.photos.is_none() && decoded.documents.is_none() && decoded.users.is_none());
    decoded.blocks
}

fn plain(text: &str) -> RichText {
    types::TextPlain { text: text.into() }.into()
}

fn bold(text: &str) -> RichText {
    types::TextBold { text: plain(text) }.into()
}

fn fixed(text: &str) -> RichText {
    types::TextFixed { text: plain(text) }.into()
}

fn concat(texts: Vec<RichText>) -> RichText {
    types::TextConcat { texts }.into()
}

fn bounds(text: &str, fragment: &str) -> (i32, i32) {
    let prefix = &text[..text.find(fragment).unwrap()];
    (
        prefix.encode_utf16().count() as i32,
        fragment.encode_utf16().count() as i32,
    )
}

fn code(text: &str, fragment: &str) -> MessageEntity {
    let (offset, length) = bounds(text, fragment);
    types::MessageEntityCode { offset, length }.into()
}

fn strong(text: &str, fragment: &str) -> MessageEntity {
    let (offset, length) = bounds(text, fragment);
    types::MessageEntityBold { offset, length }.into()
}

fn quote(text: &str, fragment: &str, collapsed: bool) -> MessageEntity {
    let (offset, length) = bounds(text, fragment);
    types::MessageEntityBlockquote {
        offset,
        length,
        collapsed,
    }
    .into()
}

#[test]
fn help_keeps_names_delimiters_and_an_explicit_link() {
    let title = "📚 Commands:";
    let body = "A😀, b_[1]";
    let label = "<Source> & more";
    let url = "https://example.org/?a=1&b=2";
    let text = format!("{title}\n{body}\n{label}");
    let (offset, length) = bounds(&text, label);
    let blocks = native(
        &text,
        &[
            types::MessageEntityTextUrl {
                offset,
                length,
                url: url.into(),
            }
            .into(),
            code(&text, "b_[1]"),
            strong(&text, title),
            code(&text, "A😀"),
        ],
    );
    let [PageBlock::Heading1(heading), PageBlock::Paragraph(names), PageBlock::Paragraph(source)] =
        blocks.as_slice()
    else {
        panic!("expected a heading and two paragraphs")
    };
    assert_eq!(heading.text, bold(title));
    assert_eq!(
        names.text,
        concat(vec![fixed("A😀"), plain(", "), fixed("b_[1]")])
    );
    let RichText::TextUrl(link) = &source.text else {
        panic!("expected a link")
    };
    assert_eq!(link.text, plain(label));
    assert_eq!(link.url, url);
    assert_eq!(link.webpage_id, 0);
}

#[test]
fn literal_markup_and_partial_emphasis_are_prose() {
    let text = "Note the <b>literal</b>\n# not a heading\n- [click](tg://user?id=1)";
    let blocks = native(text, &[strong(text, "Note")]);
    let [PageBlock::Paragraph(first), PageBlock::Paragraph(second), PageBlock::Paragraph(third)] =
        blocks.as_slice()
    else {
        panic!("unexpected structural interpretation")
    };
    assert_eq!(
        first.text,
        concat(vec![bold("Note"), plain(" the <b>literal</b>")])
    );
    assert_eq!(second.text, plain("# not a heading"));
    assert_eq!(third.text, plain("- [click](tg://user?id=1)"));
}

#[test]
fn status_fields_form_one_list_without_losing_labels_or_value_styles() {
    let text = "RustMaid v2\nUptime: 9 s\n平台：Linux";
    let blocks = native(
        text,
        &[
            strong(text, "RustMaid"),
            code(text, "v2"),
            code(text, "9 s"),
            code(text, "Linux"),
        ],
    );
    let [PageBlock::Heading1(heading), PageBlock::List(list)] = blocks.as_slice() else {
        panic!("expected a heading and one native list");
    };
    assert_eq!(
        heading.text,
        concat(vec![bold("RustMaid"), plain(" "), fixed("v2")])
    );
    let [PageListItem::Text(uptime), PageListItem::Text(platform)] = list.items.as_slice() else {
        panic!("expected two text items in source order");
    };
    assert!(!uptime.checked && !uptime.checkbox && !platform.checked && !platform.checkbox);
    assert_eq!(uptime.text, concat(vec![plain("Uptime: "), fixed("9 s")]));
    assert_eq!(platform.text, concat(vec![plain("平台："), fixed("Linux")]));
}

#[test]
fn plugin_quote_keeps_blank_lines_literals_and_nested_entities() {
    let heading = "Plugins (1/2)";
    let name = "plug😀";
    let description = "\n  │ ## [literal](tg://user?id=1) <b> & `code`\n\n🟢: running.";
    let listing = format!("🟢 {name}{description}");
    let text = format!("{heading}\n\n{listing}\nNext page");
    for collapsed in [false, true] {
        let blocks = native(
            &text,
            &[
                code(&text, name),
                quote(&text, &listing, collapsed),
                strong(&text, heading),
            ],
        );
        let [PageBlock::Heading1(title), PageBlock::Paragraph(gap), PageBlock::Blockquote(q), PageBlock::Paragraph(next)] =
            blocks.as_slice()
        else {
            panic!("unexpected plugin listing")
        };
        assert_eq!(title.text, bold(heading));
        assert_eq!(gap.text, RichText::TextEmpty);
        assert_eq!(q.collapsed, collapsed);
        assert_eq!(q.caption, RichText::TextEmpty);
        assert_eq!(
            q.text,
            concat(vec![plain("🟢 "), fixed(name), plain(description)])
        );
        assert_eq!(next.text, plain("Next page"));
    }
}

#[test]
fn nested_multiline_link_keeps_one_click_target_across_an_astral_character() {
    let text = "😀(A\n🚀B)!";
    let target = "https://example.org/?q=%5B";
    let entities = [
        types::MessageEntityItalic {
            offset: 5,
            length: 2,
        }
        .into(), // 🚀
        types::MessageEntityTextUrl {
            offset: 3,
            length: 5,
            url: target.into(),
        }
        .into(),
        types::MessageEntityBold {
            offset: 2,
            length: 7,
        }
        .into(), // (A\n🚀B)
    ];
    let blocks = native(text, &entities);
    let [PageBlock::Paragraph(p)] = blocks.as_slice() else {
        panic!("split multiline span")
    };
    let label = concat(vec![
        plain("A\n"),
        types::TextItalic {
            text: plain("🚀")
        }
        .into(),
        plain("B"),
    ]);
    let link = types::TextUrl {
        text: label,
        url: target.into(),
        webpage_id: 0,
    }
    .into();
    let parentheses = types::TextBold {
        text: concat(vec![plain("("), link, plain(")")]),
    }
    .into();
    assert_eq!(p.text, concat(vec![plain("😀"), parentheses, plain("!")]));
}

#[test]
fn pre_language_indentation_and_multiline_code_survive() {
    let body = "  <tag>\n\n\t😀```";
    let text = format!("Data\n{body}\nEnd");
    let (offset, length) = bounds(&text, body);
    for (entity, language) in [
        (
            types::MessageEntityPre {
                offset,
                length,
                language: "xml".into(),
            }
            .into(),
            "xml",
        ),
        (code(&text, body), ""),
    ] {
        let blocks = native(&text, &[entity]);
        let [PageBlock::Paragraph(before), PageBlock::Preformatted(pre), PageBlock::Paragraph(after)] =
            blocks.as_slice()
        else {
            panic!("expected an isolated code block")
        };
        assert_eq!(before.text, plain("Data"));
        assert_eq!(pre.text, plain(body));
        assert_eq!(pre.language, language);
        assert_eq!(after.text, plain("End"));
    }
}

#[test]
fn a_block_entity_can_include_its_line_terminator() {
    let text = "😀\nnext";
    let blocks = native(text, &[strong(text, "😀"), quote(text, "😀\n", true)]);
    let [PageBlock::Blockquote(q), PageBlock::Paragraph(next)] = blocks.as_slice() else {
        panic!("the unquoted line was consumed");
    };
    assert_eq!(q.text, bold("😀"));
    assert_eq!(next.text, plain("next"));
}

#[test]
fn unrepresentable_or_malformed_spans_fall_back_as_a_whole() {
    let text = "😀abcd";
    for entities in [
        vec![types::MessageEntityItalic {
            offset: 1,
            length: 1,
        }
        .into()],
        vec![types::MessageEntityCode {
            offset: -1,
            length: 1,
        }
        .into()],
        vec![types::MessageEntityBold {
            offset: 2,
            length: i32::MAX,
        }
        .into()],
        vec![types::MessageEntityBold {
            offset: 2,
            length: 0,
        }
        .into()],
        vec![strong(text, "abc"), code(text, "bcd")],
        vec![
            types::MessageEntityTextUrl {
                offset: 2,
                length: 3,
                url: "https://a.example/".into(),
            }
            .into(),
            types::MessageEntityTextUrl {
                offset: 3,
                length: 1,
                url: "https://b.example/".into(),
            }
            .into(),
        ],
        vec![strong(text, "abc"), quote(text, "b", false)],
        vec![
            strong(text, "abc"),
            types::MessageEntityMentionName {
                offset: 2,
                length: 1,
                user_id: 7,
            }
            .into(),
        ],
        vec![types::MessageEntityCustomEmoji {
            offset: 0,
            length: 2,
            document_id: 42,
        }
        .into()],
    ] {
        assert!(from_formatted(text, &entities).is_none());
    }
    assert!(from_formatted("  \n\t", &[]).is_none());
}

#[test]
fn limits_count_scalars_nested_items_and_actual_tl_depth() {
    let text = "😀".repeat(MAX_CHARS);
    assert!(from_formatted(&text, &[]).is_some());
    assert!(from_formatted(&(text + "x"), &[]).is_none());

    // One list and 499 text items exactly fill the block budget.
    let lines = vec!["k: x"; MAX_BLOCKS].join("\n");
    let values: Vec<_> = lines
        .match_indices('x')
        .map(|(i, _)| {
            types::MessageEntityCode {
                offset: i as i32,
                length: 1,
            }
            .into()
        })
        .collect();
    assert!(from_formatted(&lines, &values).is_none());
    let shorter = lines.strip_suffix("\nk: x").unwrap();
    assert!(from_formatted(shorter, &values[..values.len() - 1]).is_some());

    // Paragraph + wrappers + plain, with an extra concat for a partial span.
    let wrappers = vec![strong("x", "x"); MAX_DEPTH - 2];
    assert!(from_formatted("x", &wrappers).is_some());
    assert!(from_formatted("xy", &wrappers).is_none());
    assert!(from_formatted("xy", &wrappers[1..]).is_some());
}
