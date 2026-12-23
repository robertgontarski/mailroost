mod common;

use mailroost_core::db::Database;
use mailroost_core::db::accounts::{self, AccountRowId};
use mailroost_core::db::messages::{self, Address, AddressRole, Message, MessageId, MessageText};
use mailroost_core::search::{
    AccountScope, MaxResults, Results, SearchOutcome, SearchRequest, search,
};
use mailroost_core::secret_store::InMemorySecretStore;
use tempfile::TempDir;

struct Mail {
    _directory: TempDir,
    database: Database,
    account: AccountRowId,
}

impl Mail {
    fn new() -> Self {
        let directory = TempDir::new().expect("temporary directory");
        let database = Database::open(directory.path(), &InMemorySecretStore::new())
            .expect("create the database");
        let account = accounts::insert(database.connection(), &common::new_account("user"))
            .expect("insert account");
        Self {
            _directory: directory,
            database,
            account,
        }
    }

    fn message(&self, subject: &str, body: &str) -> Message {
        common::message(
            self.account,
            MessageText {
                subject: subject.to_owned(),
                body: body.to_owned(),
                ..MessageText::default()
            },
        )
    }

    fn insert(&self, message: &Message) -> MessageId {
        messages::insert(self.database.connection(), message).expect("insert message")
    }

    fn add(&self, subject: &str, body: &str) -> MessageId {
        self.insert(&self.message(subject, body))
    }

    fn outcome(&self, request: SearchRequest<'_>) -> SearchOutcome {
        search(self.database.connection(), &request, AccountScope::All)
            .unwrap_or_else(|error| panic!("searching for {:?}: {error}", request.text))
    }

    fn results(&self, request: SearchRequest<'_>) -> Results {
        match self.outcome(request) {
            SearchOutcome::Found(results) => results,
            SearchOutcome::NothingAsked => panic!("nothing asked: {:?}", request.text),
            SearchOutcome::NoWords => panic!("no words: {:?}", request.text),
        }
    }

    /// The ids found, in the order of ids.
    fn find(&self, text: &str) -> Vec<MessageId> {
        let mut ids = ids(&self.results(SearchRequest {
            text,
            ..SearchRequest::default()
        }));
        ids.sort();
        ids
    }
}

fn ids(results: &Results) -> Vec<MessageId> {
    results.hits.iter().map(|hit| hit.id).collect()
}

#[test]
fn text_that_looks_like_query_syntax_is_searched_as_words_and_never_fails() {
    let mail = Mail::new();
    let syntax = mail.add("a b", "near salt pepper and subject x");
    let plain = mail.add("dinner", "salt pepper");
    let address = mail.add("contact", "write to jan.kowalski@example.test today");

    assert_eq!(mail.find("a\"b"), [syntax]);
    assert_eq!(mail.find("AND"), [syntax]);
    assert_eq!(mail.find("NEAR(salt pepper)"), [syntax]);
    assert_eq!(mail.find("subject:x"), [syntax]);
    assert_eq!(mail.find("^salt*"), [syntax, plain]);
    assert_eq!(mail.find("salt\0pepper"), [syntax, plain]);
    assert_eq!(mail.find("salt OR today"), []);
    assert_eq!(mail.find("jan.kowalski@example.test"), [address]);
    for text in ["*", "---", "\"", "\"\"", "\"*\"", "( ) : ^ + -"] {
        let outcome = mail.outcome(SearchRequest {
            text,
            ..SearchRequest::default()
        });
        assert!(matches!(outcome, SearchOutcome::NoWords), "{text:?}");
    }
    for text in ["", "  \n "] {
        let outcome = mail.outcome(SearchRequest {
            text,
            ..SearchRequest::default()
        });
        assert!(matches!(outcome, SearchOutcome::NothingAsked), "{text:?}");
    }
}

#[test]
fn a_quoted_phrase_is_matched_as_written() {
    let mail = Mail::new();
    let in_order = mail.add("one", "zapłacona faktura za prąd");
    let reversed = mail.add("two", "faktura zapłacona wczoraj");
    let inflected = mail.add("three", "zapłacona faktury");

    assert_eq!(
        mail.find("zapłacona faktura"),
        [in_order, reversed, inflected]
    );
    assert_eq!(mail.find("\"zapłacona faktura\""), [in_order]);
    assert_eq!(mail.find("\"faktur\""), []);
    assert_eq!(mail.find("\"zapłacona faktura"), [in_order]);
}

#[test]
fn polish_letters_and_their_plain_forms_find_the_same_mail() {
    let mail = Mail::new();
    let turtle = mail.add("Żółw", "nothing here");
    let city = mail.add("trip", "pociąg do ŁODZI i Łódź");

    for text in ["zolw", "żółw", "ŻÓŁW"] {
        assert_eq!(mail.find(text), [turtle], "{text}");
    }
    for text in ["lodz", "Łódź", "łódź"] {
        assert_eq!(mail.find(text), [city], "{text}");
    }
}

#[test]
fn a_word_finds_its_other_endings_only_within_the_documented_rule() {
    let mail = Mail::new();
    let nominative = mail.add("one", "faktura");
    let plural = mail.add("two", "faktury");
    let genitive = mail.add("three", "faktur");
    let locative = mail.add("four", "fakturze");

    for text in ["faktura", "faktury", "faktur"] {
        let found = mail.find(text);
        for expected in [nominative, plural, genitive] {
            assert!(found.contains(&expected), "{text}: {found:?}");
        }
    }
    assert_eq!(mail.find("fakturze"), [locative]);
}

#[test]
fn from_takes_a_whole_sender_address_in_any_case_and_no_recipient() {
    let mail = Mail::new();
    let person = |address: &str| {
        vec![Address {
            name: None,
            address: address.to_owned(),
        }]
    };
    let mut sent_by_anna = mail.message("offer", "price list");
    sent_by_anna
        .addresses
        .insert(AddressRole::From, person("Anna@example.test"));
    let mut sent_to_anna = mail.message("offer", "price list");
    sent_to_anna
        .addresses
        .insert(AddressRole::From, person("joanna@example.test"));
    sent_to_anna
        .addresses
        .insert(AddressRole::To, person("anna@example.test"));
    let by_anna = mail.insert(&sent_by_anna);
    mail.insert(&sent_to_anna);
    let from = |text, address| {
        ids(&mail.results(SearchRequest {
            text,
            from: Some(address),
            ..SearchRequest::default()
        }))
    };

    assert_eq!(from("", "anna@EXAMPLE.test"), [by_anna]);
    assert_eq!(from("price", "anna@example.test"), [by_anna]);
    assert_eq!(from("missing", "anna@example.test"), []);
    assert_eq!(from("", "example.test"), []);
    assert_eq!(from("", ""), []);
}

#[test]
fn a_cut_list_keeps_the_newest_and_says_that_it_was_cut() {
    let mail = Mail::new();
    let dated = |date| {
        let mut message = mail.message("report", "weekly");
        message.internal_date = date;
        mail.insert(&message)
    };
    let middle = dated(Some(2_000));
    let undated = dated(None);
    let newest = dated(Some(3_000));
    let max = |count| {
        mail.results(SearchRequest {
            text: "report",
            max: MaxResults::new(count).expect("a count"),
            ..SearchRequest::default()
        })
    };

    let all = max(3);
    assert_eq!(ids(&all), [newest, middle, undated]);
    assert!(!all.truncated);
    let cut = max(2);
    assert_eq!(ids(&cut), [newest, middle]);
    assert!(cut.truncated);
}
