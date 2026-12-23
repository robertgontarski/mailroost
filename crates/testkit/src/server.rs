//! The listener, the sessions and the answer to every command.

use std::collections::BTreeSet;
use std::io;
use std::net::{Ipv4Addr, TcpListener as StdListener};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};

use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::server::TlsStream;

use crate::certificate::{CertificateKind, Identity};
use crate::command::{self, Token};
use crate::fault::{Action, Fault, Plan};
use crate::fetch::{self, Item, Reply};
use crate::mime::string;
use crate::store::{Folder, Store};

const MAX_COMMAND: usize = 16 * 1024 * 1024;

/// One command as it arrived, without its tag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Received {
    /// Counted from zero in the order the connections were accepted.
    pub connection: usize,
    /// The password of `LOGIN` and the content of `APPEND` are never kept.
    pub line: String,
}

struct Shared {
    store: Store,
    faults: Plan,
    commands: Vec<Received>,
}

fn lock(shared: &Mutex<Shared>) -> MutexGuard<'_, Shared> {
    // why: a test that panics inside `update` must not hide its own message behind a second panic
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

/// An IMAP server that runs until it is stopped or dropped.
pub struct FakeServer {
    port: u16,
    identity: Identity,
    shared: Arc<Mutex<Shared>>,
    running: Option<(oneshot::Sender<()>, JoinHandle<()>)>,
}

impl FakeServer {
    pub fn start(store: Store) -> Self {
        Self::start_with(store, CertificateKind::Valid)
    }

    pub fn start_with(store: Store, certificate: CertificateKind) -> Self {
        let identity = Identity::new(certificate);
        let acceptor = acceptor(&identity);
        let listener =
            StdListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("a local port can be opened");
        listener
            .set_nonblocking(true)
            .expect("the listener can be made non-blocking");
        let port = listener
            .local_addr()
            .expect("the listener has a port")
            .port();
        let shared = Arc::new(Mutex::new(Shared {
            store,
            faults: Plan::default(),
            commands: Vec::new(),
        }));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a runtime can be built");
        let (stop, stopped) = oneshot::channel();
        let served = Arc::clone(&shared);
        let thread = thread::spawn(move || {
            runtime.spawn(async move {
                let listener = TcpListener::from_std(listener).expect("the listener is usable");
                let mut connection = 0;
                while let Ok((tcp, _)) = listener.accept().await {
                    tokio::spawn(serve(
                        tcp,
                        acceptor.clone(),
                        Arc::clone(&served),
                        connection,
                    ));
                    connection += 1;
                }
            });
            // why: dropping the runtime afterwards closes the listener and every session
            runtime.block_on(stopped).ok();
        });
        Self {
            port,
            identity,
            shared,
            running: Some((stop, thread)),
        }
    }

    pub fn host(&self) -> &'static str {
        "localhost"
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// The authority to trust, which did not sign an [`UnknownAuthority`] certificate.
    ///
    /// [`UnknownAuthority`]: CertificateKind::UnknownAuthority
    pub fn ca_der(&self) -> Vec<u8> {
        self.identity.ca_der.clone()
    }

    /// Reads or changes the mailbox; the change holds for the next command.
    pub fn update<T>(&self, change: impl FnOnce(&mut Store) -> T) -> T {
        change(&mut lock(&self.shared).store)
    }

    pub fn inject(&self, fault: Fault) {
        lock(&self.shared).faults.0.push(fault);
    }

    /// Faults that have not fired as often as planned, endless ones included.
    pub fn pending_faults(&self) -> usize {
        lock(&self.shared).faults.0.len()
    }

    pub fn clear_faults(&self) {
        lock(&self.shared).faults.0.clear();
    }

    pub fn commands(&self) -> Vec<Received> {
        lock(&self.shared).commands.clone()
    }

    pub fn clear_commands(&self) {
        lock(&self.shared).commands.clear();
    }

    /// Closes the port and every open session.
    pub fn stop(&mut self) {
        if let Some((stop, thread)) = self.running.take() {
            stop.send(()).ok();
            thread.join().ok();
        }
    }
}

impl Drop for FakeServer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn acceptor(identity: &Identity) -> TlsAcceptor {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("the provider has the default protocols")
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from(identity.certificate_der.clone())],
            PrivateKeyDer::Pkcs8(identity.key_der.clone().into()),
        )
        .expect("the key belongs to the certificate");
    TlsAcceptor::from(Arc::new(config))
}

type Stream = BufReader<TlsStream<TcpStream>>;

#[derive(Default)]
struct Session {
    authenticated: bool,
    /// The open folder and whether it was opened with `SELECT`.
    folder: Option<(String, bool)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Status {
    Ok,
    No,
    Bad,
}

struct Answer {
    replies: Vec<Reply>,
    status: Status,
    code: Option<String>,
    /// UIDs the command reaches, for faults aimed at some of them.
    uids: BTreeSet<u32>,
    close: bool,
}

impl Answer {
    fn new(status: Status) -> Self {
        Self {
            replies: Vec::new(),
            status,
            code: None,
            uids: BTreeSet::new(),
            close: false,
        }
    }

    fn ok(replies: Vec<Reply>) -> Self {
        Self {
            replies,
            ..Self::new(Status::Ok)
        }
    }

    fn refused(code: &str) -> Self {
        Self {
            code: Some(code.to_owned()),
            ..Self::new(Status::No)
        }
    }

    fn tagged(&self, tag: &str) -> Vec<u8> {
        let status = match self.status {
            Status::Ok => "OK",
            Status::No => "NO",
            Status::Bad => "BAD",
        };
        let code = self
            .code
            .as_ref()
            .map_or_else(String::new, |code| format!(" [{code}]"));
        format!("{tag} {status}{code} done\r\n").into_bytes()
    }
}

/// The bytes of one command, asking for each literal it announces.
async fn read_command(stream: &mut Stream) -> io::Result<Option<Vec<u8>>> {
    let mut command = Vec::new();
    loop {
        let start = command.len();
        let room = (MAX_COMMAND - start) as u64;
        (&mut *stream)
            .take(room)
            .read_until(b'\n', &mut command)
            .await?;
        if !command.ends_with(b"\n") {
            return Ok(None);
        }
        let Some(length) = command::literal_length(&command[start..]) else {
            return Ok(Some(command));
        };
        if length > MAX_COMMAND - command.len() {
            return Ok(None);
        }
        send(stream, b"+ go on\r\n").await?;
        let start = command.len();
        command.resize(start + length, 0);
        stream.read_exact(&mut command[start..]).await?;
    }
}

async fn send(stream: &mut Stream, bytes: &[u8]) -> io::Result<()> {
    stream.get_mut().write_all(bytes).await?;
    stream.get_mut().flush().await
}

async fn serve(
    tcp: TcpStream,
    acceptor: TlsAcceptor,
    shared: Arc<Mutex<Shared>>,
    connection: usize,
) {
    let Ok(tls) = acceptor.accept(tcp).await else {
        return;
    };
    let mut stream = BufReader::new(tls);
    // why: a client that goes away is what the tests are about, not a failure of the server
    session(&mut stream, &shared, connection).await.ok();
    stream.get_mut().shutdown().await.ok();
}

async fn session(stream: &mut Stream, shared: &Mutex<Shared>, connection: usize) -> io::Result<()> {
    let greeting = format!(
        "* OK [CAPABILITY {}] ready\r\n",
        capabilities(&lock(shared).store, false)
    );
    send(stream, greeting.as_bytes()).await?;
    let mut session = Session::default();
    while let Some(input) = read_command(stream).await? {
        let end = input.trim_ascii_end().len();
        let space = input[..end].iter().position(|&byte| byte == b' ');
        let Some(space) = space else {
            send(stream, b"* BAD no command\r\n").await?;
            continue;
        };
        let tag = String::from_utf8_lossy(&input[..space]).into_owned();
        let rest = &input[space + 1..end];
        let tokens = command::tokens(rest);
        let line = recorded(rest, &tokens);
        let (answer, fault) = {
            let mut shared = lock(shared);
            shared.commands.push(Received {
                connection,
                line: line.clone(),
            });
            // why: a refused command must change nothing, so the answer is built from a copy
            let mut store = shared.store.clone();
            let mut next = Session {
                authenticated: session.authenticated,
                folder: session.folder.clone(),
            };
            let answer = respond(&mut store, &mut next, &tokens);
            let has_literal = answer.replies.iter().any(|reply| reply.literal.is_some());
            let fault = shared.faults.take(&line, &answer.uids, has_literal);
            let refused = matches!(
                fault.as_ref().map(|fault| &fault.action),
                Some(Action::No(_) | Action::Bad | Action::Bye(_) | Action::Drop | Action::Silence)
            );
            if !refused {
                shared.store = store;
                session = next;
            }
            (answer, fault)
        };
        match fault {
            Some(fault) => {
                if !fail(stream, &tag, answer, fault).await? {
                    return Ok(());
                }
            }
            None => {
                let mut out: Vec<u8> = Vec::new();
                for reply in &answer.replies {
                    out.extend_from_slice(&reply.bytes);
                }
                out.extend(answer.tagged(&tag));
                send(stream, &out).await?;
                if answer.close {
                    return Ok(());
                }
            }
        }
    }
    Ok(())
}

/// Answers the way the fault says; `false` ends the connection.
async fn fail(
    stream: &mut Stream,
    tag: &str,
    mut answer: Answer,
    fault: Fault,
) -> io::Result<bool> {
    let chosen = |reply: &Reply| {
        reply
            .uid
            .is_some_and(|uid| fault.uids.is_empty() || fault.uids.contains(&uid))
    };
    let joined = |replies: &[Reply]| -> Vec<u8> {
        replies
            .iter()
            .flat_map(|reply| reply.bytes.iter().copied())
            .collect()
    };
    match fault.action {
        Action::DropInLiteral => {
            let mut out = Vec::new();
            for reply in &answer.replies {
                if let Some(literal) = &reply.literal {
                    let middle = literal.start + literal.len() / 2;
                    out.extend_from_slice(&reply.bytes[..middle]);
                    break;
                }
                out.extend_from_slice(&reply.bytes);
            }
            send(stream, &out).await?;
        }
        Action::DropAfter(count) => {
            let count = count.min(answer.replies.len());
            send(stream, &joined(&answer.replies[..count])).await?;
        }
        Action::DropBeforeOk => send(stream, &joined(&answer.replies)).await?,
        Action::DropAfterOk => {
            let mut out = joined(&answer.replies);
            out.extend(answer.tagged(tag));
            send(stream, &out).await?;
        }
        Action::Drop => {}
        Action::No(code) => {
            let others: Vec<u8> = if fault.uids.is_empty() {
                Vec::new()
            } else {
                answer
                    .replies
                    .retain(|reply| reply.uid.is_some() && !chosen(reply));
                joined(&answer.replies)
            };
            let mut refusal = Answer::new(Status::No);
            refusal.code = code.map(str::to_owned);
            send(stream, &[others, refusal.tagged(tag)].concat()).await?;
            return Ok(true);
        }
        Action::Bad => {
            send(stream, &Answer::new(Status::Bad).tagged(tag)).await?;
            return Ok(true);
        }
        Action::Bye(code) => {
            let code = code.map_or_else(String::new, |code| format!("[{code}] "));
            send(stream, format!("* BYE {code}closing\r\n").as_bytes()).await?;
        }
        Action::Silence => {
            let mut ignored = [0; 1024];
            while stream.read(&mut ignored).await? > 0 {}
        }
        Action::Omit => {
            answer.replies.retain(|reply| !chosen(reply));
            for reply in &mut answer.replies {
                if let Some(found) = reply.bytes.strip_prefix(b"* SEARCH") {
                    let kept: String = String::from_utf8_lossy(found)
                        .split_ascii_whitespace()
                        .filter(|uid| {
                            !fault.uids.is_empty()
                                && uid.parse().is_ok_and(|uid| !fault.uids.contains(&uid))
                        })
                        .map(|uid| format!(" {uid}"))
                        .collect();
                    *reply = Reply::line(format!("* SEARCH{kept}"));
                }
            }
            let mut out = joined(&answer.replies);
            out.extend(answer.tagged(tag));
            send(stream, &out).await?;
            return Ok(true);
        }
    }
    Ok(false)
}

/// What the command log keeps: nothing secret and no message content.
fn recorded(command: &[u8], tokens: &[Token]) -> String {
    let verb = tokens.first().map(Token::text).unwrap_or_default();
    match verb.to_ascii_uppercase().as_str() {
        "LOGIN" | "AUTHENTICATE" => format!("{} <redacted>", verb.to_ascii_uppercase()),
        "APPEND" => {
            let mailbox = tokens.get(1).map(Token::text).unwrap_or_default();
            format!("APPEND \"{mailbox}\" <content>")
        }
        _ => String::from_utf8_lossy(command).into_owned(),
    }
}

fn capabilities(store: &Store, authenticated: bool) -> String {
    let mut names = vec!["IMAP4rev1"];
    if !authenticated {
        names.push("AUTH=PLAIN");
    }
    if store.condstore {
        names.extend(["CONDSTORE", "ENABLE"]);
    }
    if store.gmail {
        names.push("X-GM-EXT-1");
    }
    names.join(" ")
}

fn respond(store: &mut Store, session: &mut Session, tokens: &[Token]) -> Answer {
    let mut verb = tokens.first().map(Token::text).unwrap_or_default();
    verb.make_ascii_uppercase();
    let mut arguments = tokens.get(1..).unwrap_or_default();
    if verb == "UID" {
        let name = arguments.first().map(Token::text).unwrap_or_default();
        verb = format!("UID {}", name.to_ascii_uppercase());
        arguments = arguments.get(1..).unwrap_or_default();
    }
    match verb.as_str() {
        "CAPABILITY" => Answer::ok(vec![Reply::line(format!(
            "* CAPABILITY {}",
            capabilities(store, session.authenticated)
        ))]),
        "NOOP" => Answer::ok(Vec::new()),
        "LOGOUT" => Answer {
            close: true,
            ..Answer::ok(vec![Reply::line("* BYE logging out")])
        },
        "LOGIN" => {
            let given: Vec<String> = arguments.iter().map(Token::text).collect();
            if given == [store.user.clone(), store.password.clone()] {
                session.authenticated = true;
                Answer::ok(Vec::new())
            } else {
                Answer::refused("AUTHENTICATIONFAILED")
            }
        }
        _ if !session.authenticated => Answer::new(Status::Bad),
        "ENABLE" if store.condstore => Answer::ok(vec![Reply::line("* ENABLED CONDSTORE")]),
        "LIST" => list(store, arguments),
        "SELECT" | "EXAMINE" => open(store, session, arguments, verb == "SELECT"),
        "UID SEARCH" => search(store, session, arguments),
        "UID FETCH" => fetch_messages(store, session, arguments),
        "STORE" | "UID STORE" => change_flags(store, session, &verb, arguments),
        // why: recorded so that a test can see them, without any effect on the mailbox
        "APPEND" | "EXPUNGE" | "UID EXPUNGE" | "COPY" | "UID COPY" | "MOVE" | "UID MOVE" => {
            Answer::ok(Vec::new())
        }
        _ => Answer::new(Status::Bad),
    }
}

fn list(store: &Store, arguments: &[Token]) -> Answer {
    if arguments
        .get(1)
        .is_some_and(|pattern| pattern.text().is_empty())
    {
        return Answer::ok(vec![Reply::line("* LIST (\\Noselect) \"/\" \"\"")]);
    }
    let replies = store
        .folders
        .iter()
        .map(|folder| {
            let delimiter = folder.delimiter.map_or_else(
                || b"NIL".to_vec(),
                |delimiter| string(delimiter.to_string().as_bytes()),
            );
            let start = format!("* LIST ({}) ", folder.attributes.join(" "));
            let name = string(folder.name.as_bytes());
            Reply::line([start.as_bytes(), &delimiter, b" ", &name].concat())
        })
        .collect();
    Answer::ok(replies)
}

fn open(store: &Store, session: &mut Session, arguments: &[Token], writable: bool) -> Answer {
    session.folder = None;
    let name = arguments.first().map(Token::text).unwrap_or_default();
    let Some(folder) = store.find(&name).filter(|folder| folder.selectable()) else {
        return Answer::refused("NONEXISTENT");
    };
    session.folder = Some((name, writable));
    let mut replies = vec![
        Reply::line("* FLAGS (\\Answered \\Flagged \\Deleted \\Seen \\Draft)"),
        Reply::line(format!("* {} EXISTS", folder.messages.len())),
        Reply::line("* 0 RECENT"),
        Reply::line(format!("* OK [UIDVALIDITY {}] valid", folder.uid_validity)),
        Reply::line(format!("* OK [UIDNEXT {}] next", folder.uid_next)),
    ];
    if store.condstore {
        replies.push(Reply::line(format!(
            "* OK [HIGHESTMODSEQ {}] highest",
            folder.highest_modseq
        )));
    }
    let mode = if writable { "READ-WRITE" } else { "READ-ONLY" };
    Answer {
        code: Some(mode.to_owned()),
        ..Answer::ok(replies)
    }
}

fn opened<'a>(store: &'a Store, session: &Session) -> Result<&'a Folder, Answer> {
    let Some((name, _)) = &session.folder else {
        return Err(Answer::new(Status::Bad));
    };
    store
        .find(name)
        .ok_or_else(|| Answer::refused("NONEXISTENT"))
}

fn largest_uid(folder: &Folder) -> u32 {
    folder.messages.last().map_or(0, |message| message.uid)
}

fn search(store: &Store, session: &Session, arguments: &[Token]) -> Answer {
    let folder = match opened(store, session) {
        Ok(folder) => folder,
        Err(answer) => return answer,
    };
    let words: Vec<String> = arguments.iter().map(Token::text).collect();
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    let set = match words.as_slice() {
        [all] if all.eq_ignore_ascii_case("ALL") => None,
        [uid, set] if uid.eq_ignore_ascii_case("UID") => Some(*set),
        _ => return Answer::new(Status::Bad),
    };
    let largest = largest_uid(folder);
    let uids: BTreeSet<u32> = folder
        .messages
        .iter()
        .map(|message| message.uid)
        .filter(|&uid| set.is_none_or(|set| command::in_set(set, uid, largest)))
        .collect();
    let found: String = uids.iter().map(|uid| format!(" {uid}")).collect();
    Answer {
        uids,
        ..Answer::ok(vec![Reply::line(format!("* SEARCH{found}"))])
    }
}

fn fetch_messages(store: &mut Store, session: &Session, arguments: &[Token]) -> Answer {
    let folder = match opened(store, session) {
        Ok(folder) => folder,
        Err(answer) => return answer,
    };
    let Some((Token::Atom(set), rest)) = arguments.split_first() else {
        return Answer::new(Status::Bad);
    };
    let (wanted, modifiers) = match rest.split_first() {
        Some((Token::Open, rest)) => {
            let close = rest.iter().position(|token| *token == Token::Close);
            let Some(close) = close else {
                return Answer::new(Status::Bad);
            };
            (&rest[..close], &rest[close + 1..])
        }
        Some(_) => (&rest[..1], &rest[1..]),
        None => return Answer::new(Status::Bad),
    };
    let changed_since: Option<u64> = match modifiers {
        [] => None,
        [
            Token::Open,
            Token::Atom(name),
            Token::Atom(value),
            Token::Close,
        ] if store.condstore && name.eq_ignore_ascii_case("CHANGEDSINCE") => match value.parse() {
            Ok(value) => Some(value),
            Err(_) => return Answer::new(Status::Bad),
        },
        _ => return Answer::new(Status::Bad),
    };
    let items: Option<Vec<Item>> = wanted
        .iter()
        .map(|token| fetch::item(token, store))
        .collect();
    let Some(mut items) = items else {
        return Answer::new(Status::Bad);
    };
    if !items.contains(&Item::Uid) {
        items.insert(0, Item::Uid);
    }
    if changed_since.is_some() && !items.contains(&Item::ModSeq) {
        items.push(Item::ModSeq);
    }
    let writable = session
        .folder
        .as_ref()
        .is_some_and(|(_, writable)| *writable);
    let sets_seen = writable
        && items
            .iter()
            .any(|item| matches!(item, Item::Section { peek: false, .. }));
    if sets_seen && !items.contains(&Item::Flags) {
        items.push(Item::Flags);
    }
    let largest = largest_uid(folder);
    let chosen: Vec<(usize, u32)> = folder
        .messages
        .iter()
        .enumerate()
        .filter(|(_, message)| command::in_set(set, message.uid, largest))
        .filter(|(_, message)| changed_since.is_none_or(|since| message.modseq > since))
        .map(|(index, message)| (index, message.uid))
        .collect();
    let name = folder.name.clone();
    if sets_seen {
        for &(_, uid) in &chosen {
            if !store.message(&name, uid).flags.contains("\\Seen") {
                let mut flags = store.message(&name, uid).flags.clone();
                flags.insert("\\Seen".to_owned());
                let flags: Vec<&str> = flags.iter().map(String::as_str).collect();
                store.set_flags(&name, uid, &flags);
            }
        }
    }
    let folder = store.folder(&name);
    let replies = chosen
        .iter()
        .map(|&(index, _)| fetch::reply(index + 1, &folder.messages[index], &items, store))
        .collect();
    Answer {
        uids: chosen.iter().map(|&(_, uid)| uid).collect(),
        ..Answer::ok(replies)
    }
}

/// `STORE`, which a client that only reads never sends.
fn change_flags(store: &mut Store, session: &Session, verb: &str, arguments: &[Token]) -> Answer {
    let folder = match opened(store, session) {
        Ok(folder) => folder,
        Err(answer) => return answer,
    };
    if !session
        .folder
        .as_ref()
        .is_some_and(|(_, writable)| *writable)
    {
        return Answer::refused("CANNOT");
    }
    let [Token::Atom(set), Token::Atom(mode), flags @ ..] = arguments else {
        return Answer::new(Status::Bad);
    };
    let by_uid = verb.starts_with("UID");
    let largest = if by_uid {
        largest_uid(folder)
    } else {
        u32::try_from(folder.messages.len()).unwrap_or(u32::MAX)
    };
    let chosen: Vec<u32> = (1u32..)
        .zip(&folder.messages)
        .filter(|(sequence, message)| {
            let number = if by_uid { message.uid } else { *sequence };
            command::in_set(set, number, largest)
        })
        .map(|(_, message)| message.uid)
        .collect();
    let flags: Vec<String> = flags
        .iter()
        .filter(|token| matches!(token, Token::Atom(_)))
        .map(Token::text)
        .collect();
    let name = folder.name.clone();
    for uid in chosen {
        let mut updated = store.message(&name, uid).flags.clone();
        match mode.chars().next() {
            Some('+') => updated.extend(flags.iter().cloned()),
            Some('-') => updated.retain(|flag| !flags.contains(flag)),
            _ => updated = flags.iter().cloned().collect(),
        }
        let updated: Vec<&str> = updated.iter().map(String::as_str).collect();
        store.set_flags(&name, uid, &updated);
    }
    Answer::ok(Vec::new())
}
