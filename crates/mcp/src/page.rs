//! Parts of messages that are too long for one result.
//!
//! The content of a message is one row of units: a unit for each character of its values, and one
//! for an entry of a list that has none. A page is a run of units, so it never ends inside a
//! character, the pages put together are the whole content, and a position is a number. An entry of
//! a list is split only when it is longer than [`WHOLE_ENTRY`].

use mailroost_daemon::protocol::{BodyState, File, MessageContent, Person, ShownMessage};
use serde::Serialize;

use crate::result::{self, LIMIT};

// why: less than what the fields around the content of one message take in the JSON, so that no
// message is loaded that could not be on the page
const SMALLEST_ENTRY: usize = 80;

// why: a page cannot tell a cut between two entries from a cut inside one, so entries stay whole
// unless one could take a page of its own; this many characters fit one however they are escaped
const WHOLE_ENTRY: usize = 2000;

/// A message on a page.
#[derive(Serialize)]
pub(crate) struct Entry {
    /// The place in the thread, from 1.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) position: Option<usize>,
    pub(crate) id: i64,
    pub(crate) received: Option<String>,
    pub(crate) size: u64,
    pub(crate) state: BodyState,
    /// The field whose start was on the page before.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) continued: Option<&'static str>,
    /// The first entry of the `continued` list is the rest of the last one on the page before.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(crate) continued_entry: bool,
    /// The field whose rest is on the next page.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) continues: Option<&'static str>,
    pub(crate) untrusted_content: Content,
}

/// [`MessageContent`] with only what is on the page.
#[derive(Serialize)]
pub(crate) struct Content {
    #[serde(skip_serializing_if = "Option::is_none")]
    subject: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    date: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    from: Option<Vec<PersonPart>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sender: Option<Vec<PersonPart>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reply_to: Option<Vec<PersonPart>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    to: Option<Vec<PersonPart>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cc: Option<Vec<PersonPart>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bcc: Option<Vec<PersonPart>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    message_id: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    in_reply_to: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    references: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    labels: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    attachments: Option<Vec<FilePart>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    body: Option<String>,
}

#[derive(Serialize)]
struct PersonPart {
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    address: Option<String>,
}

#[derive(Serialize)]
struct FilePart {
    #[serde(skip_serializing_if = "Option::is_none")]
    part: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<Option<String>>,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    mime_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    size: Option<Option<u64>>,
}

/// The part of the row of units that is being cut out.
struct Cut {
    skip: usize,
    take: usize,
    continued: Option<&'static str>,
    continues: Option<&'static str>,
    continued_entry: bool,
    /// Units left over because the next entry of a list did not fit whole.
    unused: usize,
}

impl Cut {
    fn text(&mut self, text: &str) -> Option<String> {
        let length = length(text);
        if length == 0 {
            return (self.skip == 0).then(String::new);
        }
        if self.skip >= length {
            self.skip -= length;
            return None;
        }
        if self.take == 0 {
            return None;
        }
        let taken = self.take.min(length - self.skip);
        let part = text.chars().skip(self.skip).take(taken).collect();
        self.take -= taken;
        self.skip = 0;
        Some(part)
    }

    /// An absent value takes no unit and is shown as `null` where the page has reached it.
    fn optional(&mut self, value: Option<&str>) -> Option<Option<String>> {
        match value {
            Some(text) => self.text(text).map(Some),
            None => (self.skip == 0).then_some(None),
        }
    }

    /// Whether a field of this many units is on the page; marks it when the page cuts it.
    fn enters(&mut self, name: &'static str, units: usize) -> bool {
        if units == 0 {
            return self.skip == 0;
        }
        if self.skip >= units {
            self.skip -= units;
            return false;
        }
        if self.take == 0 {
            return false;
        }
        if self.skip > 0 {
            self.continued = Some(name);
        }
        if self.skip + self.take < units {
            self.continues = Some(name);
        }
        true
    }

    fn string(&mut self, name: &'static str, value: &str) -> Option<String> {
        self.enters(name, length(value))
            .then(|| self.text(value))
            .flatten()
    }

    fn maybe(&mut self, name: &'static str, value: Option<&str>) -> Option<Option<String>> {
        self.enters(name, value.map_or(0, length))
            .then(|| self.optional(value))
            .flatten()
    }

    fn list<T, P>(
        &mut self,
        name: &'static str,
        entries: &[T],
        units: impl Fn(&T) -> usize,
        part: impl Fn(&mut Self, &T) -> P,
    ) -> Option<Vec<P>> {
        let total = entries.iter().map(&units).sum();
        if !self.enters(name, total) {
            return None;
        }
        let mut parts = Vec::new();
        for entry in entries {
            let length = units(entry);
            if self.skip >= length {
                self.skip -= length;
            } else if self.take == 0 {
                break;
            } else if self.skip == 0 && length > self.take && length <= WHOLE_ENTRY {
                self.unused = self.take;
                self.take = 0;
                break;
            } else {
                self.continued_entry |= self.skip > 0;
                let before = self.skip + self.take;
                parts.push(part(self, entry));
                // why: an entry with no character still takes its one unit
                if before == self.skip + self.take {
                    self.take -= 1;
                }
            }
        }
        if parts.is_empty() && total > 0 {
            self.continues = None;
            return None;
        }
        Some(parts)
    }
}

fn length(text: &str) -> usize {
    text.chars().count()
}

fn person_units(person: &Person) -> usize {
    (person.name.as_deref().map_or(0, length) + length(&person.address)).max(1)
}

fn person(cut: &mut Cut, person: &Person) -> PersonPart {
    PersonPart {
        name: cut.optional(person.name.as_deref()),
        address: cut.text(&person.address),
    }
}

fn file_units(file: &File) -> usize {
    (length(&file.part) + file.name.as_deref().map_or(0, length) + length(&file.mime_type)).max(1)
}

fn file(cut: &mut Cut, file: &File) -> FilePart {
    let part = cut.text(&file.part);
    let name = cut.optional(file.name.as_deref());
    // why: the size goes with the end of the entry
    let last = length(&file.mime_type);
    let ends = cut.skip < last && cut.take >= last - cut.skip;
    let size = (ends || (last == 0 && cut.skip == 0)).then_some(file.size);
    let mime_type = cut.text(&file.mime_type);
    FilePart {
        part,
        name,
        mime_type,
        size,
    }
}

fn people_units(people: &[Person]) -> usize {
    people.iter().map(person_units).sum()
}

/// The length of the row of units of a message.
pub(crate) fn units(content: &MessageContent) -> usize {
    let people = [
        &content.from,
        &content.sender,
        &content.reply_to,
        &content.to,
        &content.cc,
        &content.bcc,
    ];
    let optional = [
        &content.date,
        &content.message_id,
        &content.in_reply_to,
        &content.references,
    ];
    length(&content.subject)
        + length(&content.body)
        + people.iter().map(|list| people_units(list)).sum::<usize>()
        + optional
            .iter()
            .map(|value| value.as_deref().map_or(0, length))
            .sum::<usize>()
        + content
            .labels
            .iter()
            .map(|label| length(label).max(1))
            .sum::<usize>()
        + content.attachments.iter().map(file_units).sum::<usize>()
}

/// The message with `take` units from `skip` on, and how many of them it could use.
fn entry(
    message: &ShownMessage,
    position: Option<usize>,
    skip: usize,
    take: usize,
) -> (Entry, usize) {
    let content = &message.untrusted_content;
    let cut = &mut Cut {
        skip,
        take,
        continued: None,
        continues: None,
        continued_entry: false,
        unused: 0,
    };
    // why: the order of these statements is the order of the units, and the body comes before the
    // lists that can be very long, while `Content` keeps the order of the command line's JSON
    let subject = cut.string("subject", &content.subject);
    let date = cut.maybe("date", content.date.as_deref());
    let from = cut.list("from", &content.from, person_units, person);
    let sender = cut.list("sender", &content.sender, person_units, person);
    let reply_to = cut.list("reply_to", &content.reply_to, person_units, person);
    let body = cut.string("body", &content.body);
    let to = cut.list("to", &content.to, person_units, person);
    let cc = cut.list("cc", &content.cc, person_units, person);
    let bcc = cut.list("bcc", &content.bcc, person_units, person);
    let message_id = cut.maybe("message_id", content.message_id.as_deref());
    let in_reply_to = cut.maybe("in_reply_to", content.in_reply_to.as_deref());
    let references = cut.maybe("references", content.references.as_deref());
    let labels = cut.list(
        "labels",
        &content.labels,
        |label| length(label).max(1),
        |cut, label| cut.text(label).unwrap_or_default(),
    );
    let attachments = cut.list("attachments", &content.attachments, file_units, file);
    let used = take - cut.unused;
    let entry = Entry {
        position,
        id: message.id,
        received: message.received.clone(),
        size: message.size,
        state: message.state,
        continued: cut.continued,
        continued_entry: cut.continued_entry,
        continues: cut.continues,
        untrusted_content: Content {
            subject,
            date,
            from,
            sender,
            reply_to,
            to,
            cc,
            bcc,
            message_id,
            in_reply_to,
            references,
            labels,
            attachments,
            body,
        },
    };
    (entry, used)
}

/// Where the next page starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Position {
    /// Among all the messages that are being read.
    pub(crate) message: usize,
    pub(crate) unit: usize,
}

/// Collects the messages of one page. The first is at `start` and the others follow it.
pub(crate) struct Pages {
    start: Position,
    /// How many messages are being read, loaded or not.
    count: usize,
    numbered: bool,
    loaded: Vec<ShownMessage>,
    room: usize,
}

impl Pages {
    pub(crate) fn new(start: Position, count: usize, numbered: bool) -> Self {
        Self {
            start,
            count,
            numbered,
            loaded: Vec::new(),
            room: 0,
        }
    }

    /// The message to load next; `None` when the page cannot take more.
    pub(crate) fn wanted(&self) -> Option<usize> {
        let next = self.start.message + self.loaded.len();
        (next < self.count && self.room < LIMIT).then_some(next)
    }

    pub(crate) fn add(&mut self, message: ShownMessage) {
        let skipped = if self.loaded.is_empty() {
            self.start.unit
        } else {
            0
        };
        self.room += units(&message.untrusted_content).saturating_sub(skipped) + SMALLEST_ENTRY;
        self.loaded.push(message);
    }

    fn cut(&self, mut units_left: usize) -> (Vec<Entry>, Option<Position>) {
        let mut entries = Vec::new();
        for (index, message) in self.loaded.iter().enumerate() {
            let number = self.start.message + index;
            let skip = if index == 0 { self.start.unit } else { 0 };
            if index > 0 && units_left == 0 {
                return (
                    entries,
                    Some(Position {
                        message: number,
                        unit: 0,
                    }),
                );
            }
            let total = units(&message.untrusted_content);
            let take = units_left.min(total.saturating_sub(skip));
            let position = self.numbered.then_some(number + 1);
            let (entry, used) = entry(message, position, skip, take);
            entries.push(entry);
            units_left -= used;
            if skip + used < total {
                let unit = skip + used;
                return (
                    entries,
                    Some(Position {
                        message: number,
                        unit,
                    }),
                );
            }
        }
        let next = self.start.message + self.loaded.len();
        let next = (next < self.count).then_some(Position {
            message: next,
            unit: 0,
        });
        (entries, next)
    }

    /// The longest page that fits, written by `write`, which gets the messages on it and where the
    /// next one starts.
    pub(crate) fn fit(
        &self,
        write: impl Fn(
            Vec<Entry>,
            Option<(Position, Option<&ShownMessage>)>,
        ) -> Result<Option<String>, String>,
    ) -> Result<String, String> {
        let page = |take: usize| {
            let (entries, next) = self.cut(take);
            let next = next.map(|next| (next, self.loaded.get(next.message - self.start.message)));
            write(entries, next)
        };
        // why: a unit takes at least one character, so no page holds more than `LIMIT` of them
        let largest = self
            .loaded
            .iter()
            .map(|message| units(&message.untrusted_content))
            .sum::<usize>()
            .saturating_sub(self.start.unit)
            .min(LIMIT);
        if let Some(text) = page(largest)? {
            return Ok(text);
        }
        let (mut fitting, mut low, mut high) = (None, 1, largest);
        while low < high {
            let middle = low.midpoint(high);
            match page(middle)? {
                Some(text) => {
                    fitting = Some((middle, text));
                    low = middle + 1;
                }
                None => high = middle,
            }
        }
        let Some((take, text)) = fitting else {
            return Err(result::too_large());
        };
        // why: a short message that would be split is better left whole for the next page
        if let (entries, Some(next)) = self.cut(take) {
            let index = next.message - self.start.message;
            if index > 0
                && entries.len() > index
                && units(&self.loaded[index].untrusted_content) < LIMIT / 2
                && let Some(shorter) = page(
                    self.loaded[..index]
                        .iter()
                        .map(|message| units(&message.untrusted_content))
                        .sum::<usize>()
                        - self.start.unit,
                )?
            {
                return Ok(shorter);
            }
        }
        Ok(text)
    }
}
