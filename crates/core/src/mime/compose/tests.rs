use super::*;

fn person(name: Option<&str>, address: &str) -> Address {
    Address {
        name: name.map(str::to_owned),
        address: address.to_owned(),
    }
}

fn fields() -> DraftFields {
    DraftFields {
        from: Some(person(Some("Zażółć Gęślą"), "user@example.test")),
        to: vec![person(Some("Łucja Święć"), "lucja@example.com")],
        subject: "Źródło: pchnąć w tę łódź jeża".to_owned(),
        text: "Cześć,\nzażółć gęślą jaźń. ŻÓŁĆ\n".to_owned(),
        ..DraftFields::default()
    }
}

fn composed(fields: DraftFields) -> Composed {
    let draft = Draft::new(fields, ThreadHeaders::default())
        .unwrap_or_else(|error| panic!("a valid draft: {error}"));
    compose(&draft).unwrap_or_else(|error| panic!("a composed draft: {error}"))
}

fn refusal(change: impl FnOnce(&mut DraftFields)) -> Option<ComposeError> {
    let mut fields = fields();
    change(&mut fields);
    Draft::new(fields, ThreadHeaders::default()).err()
}

/// The names of the header fields, in the order they are written.
fn header_names(content: &[u8]) -> Vec<String> {
    let content = String::from_utf8(content.to_vec()).expect("an ASCII message");
    let (header, _) = content.split_once("\r\n\r\n").expect("a header and a body");
    header
        .split("\r\n")
        .filter(|line| !line.starts_with([' ', '\t']))
        .map(|line| {
            let (name, _) = line.split_once(':').expect("a header field");
            name.to_owned()
        })
        .collect()
}

#[test]
fn polish_letters_of_subject_names_and_text_come_back_unchanged() {
    let composed = composed(fields());

    let read = read_draft(&composed.content).unwrap_or_else(|error| panic!("{error}"));

    let expected = fields();
    assert!(composed.content.is_ascii());
    assert_eq!(read.fields.subject, expected.subject);
    assert!(read.fields.from == expected.from);
    assert!(read.fields.to == expected.to);
    assert_eq!(read.fields.text, expected.text.replace('\n', "\r\n"));
}

#[test]
fn a_value_that_would_add_a_header_or_a_recipient_is_refused_by_the_name_of_its_field() {
    let injected = "sentinel\r\nBcc: eve@example.com";
    let cases = [
        (
            Field::Subject,
            refusal(|fields| fields.subject = injected.to_owned()),
        ),
        (
            Field::From,
            refusal(|fields| fields.from = Some(person(Some(injected), "a@example.com"))),
        ),
        (
            Field::To,
            refusal(|fields| fields.to = vec![person(Some(injected), "a@example.com")]),
        ),
        (
            Field::To,
            refusal(|fields| fields.to = vec![person(None, "a@example.com>, <eve@example.com")]),
        ),
        (
            Field::Cc,
            refusal(|fields| fields.cc = vec![person(None, "a@example.com\r\nX-Evil:1")]),
        ),
        (
            Field::Bcc,
            refusal(|fields| fields.bcc = vec![person(None, "a@example.com,eve@example.com")]),
        ),
        (
            Field::ReplyTo,
            refusal(|fields| fields.reply_to = vec![person(None, "eve @example.com")]),
        ),
        (
            Field::Text,
            refusal(|fields| fields.text = "a\0b".to_owned()),
        ),
    ];

    for (field, error) in cases {
        let error = error.unwrap_or_else(|| panic!("{field} was accepted"));
        assert_eq!(error, ComposeError::Invalid(field), "{field}");
        assert!(!error.to_string().contains("eve"), "{error}");
        assert!(!error.to_string().contains("sentinel"), "{error}");
    }
}

#[test]
fn a_text_that_looks_like_headers_stays_text() {
    let mut given = fields();
    given.text = "\nBcc: eve@example.com\n.\n".to_owned();

    let composed = composed(given);

    let read = read_draft(&composed.content).unwrap_or_else(|error| panic!("{error}"));
    assert!(read.fields.bcc.is_empty());
    assert_eq!(read.fields.text, "\r\nBcc: eve@example.com\r\n.\r\n");
}

#[test]
fn nothing_of_the_computer_or_the_program_is_written_into_a_draft() {
    let with_sender = composed(fields());
    let mut anonymous = fields();
    anonymous.from = None;
    let without_sender = composed(anonymous);

    let mut names = header_names(&with_sender.content);
    names.sort();
    assert_eq!(
        names,
        [
            "Content-Transfer-Encoding",
            "Content-Type",
            "Date",
            "From",
            "MIME-Version",
            "Message-ID",
            "Subject",
            "To",
        ]
    );
    assert!(with_sender.message_id.ends_with("@example.test>"));
    assert!(without_sender.message_id.ends_with("@draft.invalid>"));
    assert!(!header_names(&without_sender.content).contains(&"From".to_owned()));
    assert!(with_sender.message_id != composed(fields()).message_id);
}

#[test]
fn the_text_takes_one_mebibyte_with_each_line_end_counted_once() {
    let lines = "a\r\n".repeat(MAX_TEXT_BYTES / 2);

    assert_eq!(refusal(|fields| fields.text.clone_from(&lines)), None);
    assert_eq!(
        refusal(|fields| fields.text = "a".repeat(MAX_TEXT_BYTES)),
        None
    );
    assert_eq!(
        refusal(|fields| fields.text = "a".repeat(MAX_TEXT_BYTES + 1)),
        Some(ComposeError::TooLong(Field::Text))
    );
    assert_eq!(
        refusal(|fields| fields.text = format!("{lines}a")),
        Some(ComposeError::TooLong(Field::Text))
    );
}

#[test]
fn a_draft_takes_a_hundred_recipients_in_all_three_fields_together() {
    let many = |count: usize| -> Vec<Address> {
        (0..count)
            .map(|n| person(None, &format!("r{n}@example.com")))
            .collect()
    };
    let split = |bcc: usize| {
        refusal(|fields| {
            fields.to = many(40);
            fields.cc = many(40);
            fields.bcc = many(bcc);
        })
    };

    assert_eq!(split(20), None);
    assert_eq!(split(21), Some(ComposeError::TooManyRecipients));
}

#[test]
fn a_subject_over_its_limit_is_refused() {
    assert_eq!(
        refusal(|fields| fields.subject = "a".repeat(MAX_SUBJECT_BYTES)),
        None
    );
    assert_eq!(
        refusal(|fields| fields.subject = "a".repeat(MAX_SUBJECT_BYTES + 1)),
        Some(ComposeError::TooLong(Field::Subject))
    );
}

#[test]
fn a_character_that_fakes_output_is_refused_in_addresses_names_and_the_subject() {
    for hidden in ['\u{202e}', '\u{200b}', '\u{2066}', '\u{feff}'] {
        let address = format!("an{hidden}na@example.com");
        let value = format!("in{hidden}voice");
        let cases = [
            (
                Field::To,
                refusal(|fields| fields.to = vec![person(None, &address)]),
            ),
            (
                Field::Cc,
                refusal(|fields| fields.cc = vec![person(Some(&value), "a@example.com")]),
            ),
            (
                Field::From,
                refusal(|fields| fields.from = Some(person(Some(&value), "a@example.com"))),
            ),
            (
                Field::Subject,
                refusal(|fields| fields.subject.clone_from(&value)),
            ),
        ];

        for (field, error) in cases {
            assert_eq!(
                error,
                Some(ComposeError::Invalid(field)),
                "{field} {hidden:?}"
            );
        }
    }
}

#[test]
fn the_text_of_a_draft_keeps_the_characters_that_no_header_takes() {
    let mut given = fields();
    given.text = "in\u{202e}voice\u{200b}".to_owned();

    let composed = composed(given);

    let read = read_draft(&composed.content).unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(read.fields.text, "in\u{202e}voice\u{200b}");
}

#[test]
fn a_draft_whose_x_mozilla_draft_info_asks_for_a_receipt_or_dsn_cannot_be_rebuilt() {
    let read = |field: &str| {
        let draft = format!("From: a@example.com\r\nSubject: s\r\n{field}\r\n\r\nbody\r\n");
        read_draft(draft.as_bytes()).err()
    };

    for field in [
        "X-Mozilla-Draft-Info: internal/draft; receipt=1; DSN=0",
        "X-Mozilla-Draft-Info: internal/draft; receipt=0; DSN=1",
        "X-Mozilla-Draft-Info: internal/draft; receipt=0;\r\n DSN=1",
        "x-mozilla-draft-info: internal/draft; receipt=2",
        "x-mozilla-draft-info: internal/draft;\r\n\tdsn=1",
    ] {
        assert_eq!(read(field), Some(NotRebuildable::Headers), "{field}");
    }
    for field in [
        "X-Mozilla-Draft-Info: internal/draft; vcard=1; receipt=0; DSN=0",
        "x-mozilla-draft-info: internal/draft; receipt=0;\r\n dsn=0",
    ] {
        assert_eq!(read(field), None, "{field}");
    }
}
