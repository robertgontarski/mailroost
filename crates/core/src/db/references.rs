//! The identifiers that tie a message to its thread, taken from header values that anyone can write.

use std::collections::BTreeSet;

/// Identifiers kept per message.
pub(super) const MAX_IDENTIFIERS: usize = 100;

/// The longest line RFC 5322 allows. A longer identifier is left out whole, because a cut one could
/// match another.
const MAX_IDENTIFIER_BYTES: usize = 998;

/// The distinct identifiers in the stored `message_id`, `in_reply_to` and `references_header` of
/// one message, without angle brackets.
///
/// Above the limit the message's own identifier stays first, then `In-Reply-To`, then the oldest
/// entry of `References`, which names the start of the thread, then the newest entries.
pub(super) fn identifiers<'a>(
    message_id: Option<&'a str>,
    in_reply_to: Option<&'a str>,
    references: Option<&'a str>,
) -> BTreeSet<&'a str> {
    let ordered = split(message_id)
        .chain(split(in_reply_to))
        .chain(split(references).next())
        .chain(split(references).rev());
    let mut kept = BTreeSet::new();
    for identifier in ordered {
        kept.insert(identifier);
        if kept.len() == MAX_IDENTIFIERS {
            break;
        }
    }
    kept
}

// why: the stored value is a row of `<...>` groups, and the parser hands over a header without
// brackets as one group. A group with any other word is a sentence, such as "Message from
// joe@example.test of Tuesday", whose address would join unrelated mail
pub(crate) fn split(value: Option<&str>) -> impl DoubleEndedIterator<Item = &str> {
    value
        .unwrap_or_default()
        .split(['<', '>'])
        .filter(|group| words(group).all(is_identifier))
        .flat_map(words)
        .filter(|word| word.len() <= MAX_IDENTIFIER_BYTES)
}

fn words(group: &str) -> impl DoubleEndedIterator<Item = &str> {
    group
        .split(|c: char| c.is_whitespace() || c.is_control() || c == ',')
        .filter(|word| !word.is_empty())
}

// why: RFC 5322 requires the `@`, which tells an identifier from words such as "none"
fn is_identifier(word: &str) -> bool {
    word.split_once('@')
        .is_some_and(|(left, right)| !left.is_empty() && !right.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mime::parse_header;

    #[test]
    fn identifiers_are_split_on_brackets_commas_and_folding_and_kept_once() {
        let found = identifiers(
            Some("<a@x>"),
            Some("<b@x>,<c@x>"),
            Some("<a@x>\r\n\t<b@x><d@x> d@x none <> @x y@"),
        );

        assert_eq!(found, BTreeSet::from(["a@x", "b@x", "c@x", "d@x"]));
    }

    #[test]
    fn an_address_inside_a_sentence_is_not_an_identifier() {
        let found = identifiers(
            Some("<own@x>"),
            Some("<Message from joe@example.test of Tuesday>"),
            Some("<Your mail to joe@example.test, sent\r\n\tMonday>"),
        );

        assert_eq!(found, BTreeSet::from(["own@x"]));
    }

    #[test]
    fn several_identifiers_between_one_pair_of_brackets_are_all_kept() {
        let found = identifiers(None, None, Some("<a@x b@x,\r\n\tc@x, d@x>"));

        assert_eq!(found, BTreeSet::from(["a@x", "b@x", "c@x", "d@x"]));
    }

    #[test]
    fn a_parsed_header_without_brackets_gives_identifiers_but_no_address_from_a_sentence() {
        let header = parse_header(
            b"Message-ID: own@x\r\n\
              In-Reply-To: Message from joe@example.test of Tuesday\r\n\
              References: a@x b@x,\r\n\tc@x\r\n\r\n",
        );

        let found = identifiers(
            header.message_id.as_deref(),
            header.in_reply_to.as_deref(),
            header.references.as_deref(),
        );

        assert_eq!(found, BTreeSet::from(["own@x", "a@x", "b@x", "c@x"]));
    }

    #[test]
    fn above_the_limit_the_own_id_the_parent_the_first_and_the_newest_references_stay() {
        let references: String = (0..200).map(|n| format!("<r{n}@x> ")).collect();

        let found = identifiers(Some("<own@x>"), Some("<parent@x>"), Some(&references));

        assert_eq!(found.len(), MAX_IDENTIFIERS);
        for kept in ["own@x", "parent@x", "r0@x", "r199@x", "r103@x"] {
            assert!(found.contains(kept), "{kept}");
        }
        assert!(!found.contains("r102@x"));
    }

    #[test]
    fn an_identifier_longer_than_a_header_line_is_left_out_whole() {
        let longest = format!("{}@x", "a".repeat(MAX_IDENTIFIER_BYTES - 2));
        let longer = format!("a{longest}");

        let found = identifiers(Some(&longer), Some(&longest), None);

        assert_eq!(found, BTreeSet::from([longest.as_str()]));
    }
}
