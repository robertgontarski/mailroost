use std::num::NonZeroU32;

use super::{Body, BodyPlan, PartData, RawMessage, parse_header, parse_raw_message};
use crate::db::messages::AddressRole;
use crate::imap::{BodyPart, PartNumber, TransferEncoding};

const LATIN2: &[u8] = include_bytes!("../../tests/fixtures/polish-iso-8859-2.eml");
const WINDOWS: &[u8] = include_bytes!("../../tests/fixtures/polish-windows-1250.eml");
const UTF8: &[u8] = include_bytes!("../../tests/fixtures/polish-utf-8.eml");
const NESTED: &[u8] = include_bytes!("../../tests/fixtures/nested.eml");
const UNTERMINATED: &[u8] = include_bytes!("../../tests/fixtures/unterminated-multipart.eml");
const NO_BOUNDARY: &[u8] = include_bytes!("../../tests/fixtures/missing-boundary.eml");

const POLISH: &str = "Może mały żółw zje źdźbło. Zażółć gęślą jaźń, ŚWIĘTO w Łodzi.";

fn read(message: &[u8]) -> RawMessage {
    parse_raw_message(message, Some(message.len() as u64))
}

/// The fixture with its `charset=` parameter replaced by `parameter`, every other byte kept.
fn relabelled(message: &[u8], parameter: &str) -> Vec<u8> {
    let start = message
        .windows(10)
        .position(|window| window == b"; charset=")
        .expect("the fixture declares a charset");
    let end = start
        + message[start..]
            .iter()
            .position(|&b| b == b'\n')
            .expect("a line");
    [&message[..start], parameter.as_bytes(), &message[end..]].concat()
}

fn decodes(fixture: &[u8], parameters: &[&str]) {
    for parameter in parameters {
        let body = read(&relabelled(fixture, parameter)).body;
        assert_eq!(body.text.trim_end(), POLISH, "declared as {parameter:?}");
    }
}

#[test]
fn iso_8859_2_text_is_read_with_a_correct_a_missing_and_a_wrong_declaration() {
    decodes(
        LATIN2,
        &[
            "; charset=iso-8859-2",
            "",
            "; charset=utf-8",
            "; charset=us-ascii",
            "; charset=iso-8859-1",
            "; charset=no-such-charset",
        ],
    );
}

#[test]
fn windows_1250_text_is_read_with_a_correct_a_missing_and_a_wrong_declaration() {
    decodes(
        WINDOWS,
        &[
            "; charset=windows-1250",
            "",
            "; charset=utf-8",
            "; charset=iso-8859-2",
            "; charset=iso-8859-1",
            "; charset=no-such-charset",
        ],
    );
}

#[test]
fn utf_8_text_is_read_with_a_correct_a_missing_and_a_wrong_declaration() {
    decodes(
        UTF8,
        &[
            "; charset=utf-8",
            "",
            "; charset=us-ascii",
            "; charset=iso-8859-1",
            "; charset=windows-1252",
            "; charset=iso-8859-2",
            "; charset=no-such-charset",
        ],
    );
}

#[test]
fn an_unknown_charset_is_reported_as_a_decoding_problem() {
    assert!(!read(UTF8).body.problems.any());
    assert!(
        read(&relabelled(UTF8, "; charset=no-such-charset"))
            .body
            .problems
            .decoding
    );
}

#[test]
fn raw_8_bit_header_text_is_read_in_every_encoding() {
    for fixture in [LATIN2, WINDOWS, UTF8] {
        let header = parse_header(fixture);
        assert_eq!(header.subject, "Żółw i łódź");
        let from = &header.addresses[&AddressRole::From][0];
        assert_eq!(from.name.as_deref(), Some("Zofia Przykład"));
        assert_eq!(from.address, "zofia@example.com");
    }
}

fn number(numbers: &[u32]) -> PartNumber {
    let numbers = numbers.iter().filter_map(|&n| NonZeroU32::new(n)).collect();
    PartNumber::new(numbers).expect("a part number")
}

fn leaf(numbers: &[u32], mime_type: &str, size: u64) -> BodyPart {
    BodyPart {
        number: Some(number(numbers)),
        mime_type: mime_type.to_owned(),
        charset: Some("utf-8".to_owned()),
        encoding: None,
        size,
        disposition: None,
        file_name: None,
        children: Vec::new(),
    }
}

/// One text part of which the server sent `content`, though it announced `size` bytes.
fn decode_part(content: &[u8], size: usize, encoding: Option<TransferEncoding>) -> Body {
    let mut part = leaf(&[1], "text/plain", size as u64);
    part.encoding = encoding;
    BodyPlan::new(&part).decode(|_| {
        Some(PartData {
            mime_headers: b"",
            content,
        })
    })
}

#[test]
fn text_cut_in_the_middle_of_a_letter_loses_only_that_letter_and_is_marked() {
    let whole = "Żółw zażółć";
    let cut = &whole.as_bytes()[..whole.len() - 1];

    let body = decode_part(cut, whole.len(), None);

    assert_eq!(body.text, "Żółw zażół");
    assert!(body.problems.truncated);
}

#[test]
fn base64_cut_in_the_middle_of_a_letter_keeps_the_whole_letters() {
    // "Żółw zażółć" in UTF-8, cut inside the last letter
    let encoded = b"xbvDs8WCdyB6YcW8w7PFgsQ";

    let body = decode_part(encoded, encoded.len() + 4, Some(TransferEncoding::Base64));

    assert!(body.text.starts_with("Żółw zażó"), "{}", body.text);
    assert!(
        !body.text.contains(char::REPLACEMENT_CHARACTER),
        "{}",
        body.text
    );
    assert!(body.problems.truncated);
}

fn attachment_name(mime_headers: &[u8], structure_name: Option<&str>) -> Option<String> {
    let mut part = leaf(&[1], "application/pdf", 10);
    part.disposition = Some("attachment".to_owned());
    part.file_name = structure_name.map(str::to_owned);
    let mut attachments =
        BodyPlan::new(&part).attachments(|_| (!mime_headers.is_empty()).then_some(mime_headers));
    assert_eq!(attachments.len(), 1);
    attachments.remove(0).name
}

#[test]
fn attachment_names_in_rfc_2047_and_rfc_2231_forms_are_decoded() {
    let cases: [(&str, &str); 6] = [
        (
            "Content-Disposition: attachment; filename=\"=?utf-8?B?xbzDs8WCdy5wZGY=?=\"\r\n",
            "żółw.pdf",
        ),
        (
            "Content-Type: application/pdf; name=\"=?iso-8859-2?Q?=BF=F3=B3w.pdf?=\"\r\n",
            "żółw.pdf",
        ),
        (
            "Content-Disposition: attachment; filename*=utf-8''%C5%BC%C3%B3%C5%82w.pdf\r\n",
            "żółw.pdf",
        ),
        (
            "Content-Disposition: attachment;\r\n filename*0*=iso-8859-2''%BF%F3;\r\n \
             filename*1*=%B3w;\r\n filename*2=\".pdf\"\r\n",
            "żółw.pdf",
        ),
        // why: the plain parameter is the ASCII stand-in and loses, wherever it stands
        (
            "Content-Disposition: attachment; filename=\"zolw.pdf\"; \
             filename*=utf-8''%C5%BC%C3%B3%C5%82w.pdf\r\n",
            "żółw.pdf",
        ),
        (
            "Content-Disposition: attachment; filename*=utf-8''%C5%BC%C3%B3%C5%82w.pdf; \
             filename=\"zolw.pdf\"\r\n",
            "żółw.pdf",
        ),
    ];
    for (headers, expected) in cases {
        let name = attachment_name(headers.as_bytes(), None);
        assert_eq!(name.as_deref(), Some(expected), "{headers}");
    }
}

#[test]
fn the_name_from_the_structure_is_decoded_when_the_part_has_no_header() {
    let name = attachment_name(b"", Some("=?utf-8?B?xbzDs8WCdy5wZGY=?="));

    assert_eq!(name.as_deref(), Some("żółw.pdf"));
}

#[test]
fn a_nested_message_keeps_one_text_version_and_lists_the_rest_as_attachments() {
    let message = read(NESTED);

    assert_eq!(
        message.body.text.trim_end(),
        "Wersja tekstowa o żółwiu.\nStopka listy."
    );
    assert!(message.body.html.expect("the HTML").contains("<b>HTML</b>"));
    let listed: Vec<_> = message
        .attachments
        .iter()
        .map(|a| (a.part_number.as_str(), a.name.as_deref()))
        .collect();
    assert_eq!(
        listed,
        [
            ("1.2.2", Some("logo.png")),
            ("3", Some("faktura.pdf")),
            ("4", Some("przekazana.eml")),
        ]
    );
}

#[test]
fn a_multipart_without_its_end_is_still_read() {
    let message = read(UNTERMINATED);

    assert_eq!(message.body.text.trim_end(), "Pierwsza część jest cała.");
    assert_eq!(message.attachments.len(), 1);
    assert_eq!(message.attachments[0].name.as_deref(), Some("dane.bin"));
}

#[test]
fn a_multipart_whose_boundary_never_appears_is_read_as_text_and_marked() {
    let message = read(NO_BOUNDARY);

    assert_eq!(
        message.body.text.trim_end(),
        "Ten tekst nadal da się przeczytać."
    );
    assert!(message.body.problems.decoding);
}

#[test]
fn a_message_cut_off_by_the_server_size_is_marked_and_its_last_attachment_has_no_size() {
    let message = parse_raw_message(UNTERMINATED, Some(UNTERMINATED.len() as u64 + 1000));

    assert!(message.body.problems.truncated);
    assert_eq!(message.attachments[0].size, None);
}

#[test]
fn absurdly_deep_nesting_is_cut_and_marked() {
    let mut message = String::from("MIME-Version: 1.0\r\n");
    for level in 0..200 {
        message.push_str(&format!(
            "Content-Type: multipart/mixed; boundary=b{level}\r\n\r\n--b{level}\r\n"
        ));
    }
    message.push_str("Content-Type: text/plain\r\n\r\ndeep\r\n");

    assert!(read(message.as_bytes()).body.problems.limit);
}

#[test]
fn bytes_that_are_no_message_do_not_panic() {
    let noise: Vec<u8> = (0..=255).cycle().take(4096).collect();
    for input in [
        b"".as_slice(),
        b"\r\n\r\n",
        b"Content-Type: multipart/mixed; boundary=\r\n\r\n--\r\n--",
        b"=?utf-8?B?!!!?=: =?\r\n",
        &noise,
    ] {
        read(input);
        parse_header(input);
    }
}

/// What is indexed and shown for a part that holds only this HTML.
fn html_text(html: &str) -> String {
    let mut part = leaf(&[1], "text/html", html.len() as u64);
    part.encoding = None;
    let body = BodyPlan::new(&part).decode(|_| {
        Some(PartData {
            mime_headers: b"",
            content: html.as_bytes(),
        })
    });
    body.text
}

#[test]
fn html_becomes_readable_text_without_scripts_styles_comments_or_tags() {
    let html = "<!DOCTYPE html><html><head><title>karta</title>\
        <STYLE type=\"text/css\">p { color: red }</STYLE></head><body>\
        <!-- <p>komentarz</p> --><h1>Faktura</h1>\
        <p>Za&#380;&oacute;&#322;&#263; g&#x119;&#347;l&#261; &amp; ceny &lt; 5 z&#322;, a < b</p>\
        <script>document.write(\"</p>skrypt\");</script >\
        <p title=\"a > b\">Koniec<br/>listu</p></body></html>";

    assert_eq!(
        html_text(html),
        "Faktura\nZażółć gęślą & ceny < 5 zł, a < b\nKoniec\nlistu"
    );
}

#[test]
fn hostile_html_keeps_the_text_before_it_and_neither_panics_nor_hangs() {
    // why: large enough that work growing with the square of the input would never end
    const TIMES: usize = 200_000;
    for tail in [
        "<div>".repeat(TIMES),
        "</div>".repeat(TIMES),
        "<pre>".repeat(TIMES),
        "<p <p ".repeat(TIMES),
        "<a href=\"".repeat(TIMES),
        "<script>".repeat(TIMES),
        format!("<style>{}", "</".repeat(TIMES)),
        "<!--".repeat(TIMES),
        "<!x".repeat(TIMES),
        "</ ".repeat(TIMES),
        "< ".repeat(TIMES),
        "&".repeat(TIMES),
        "&#99999999999;&#xZZ;&nosuch;".repeat(TIMES / 10),
    ] {
        let start: String = tail.chars().take(12).collect();

        let text = html_text(&format!("<p>przed</p>{tail}"));

        assert!(text.starts_with("przed"), "{start}");
    }
}
