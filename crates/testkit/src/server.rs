//! The listener, the sessions and the answer to every command.

use std::collections::BTreeSet;
use std::io;
use std::net::{Ipv4Addr, TcpListener as StdListener};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};

use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{oneshot, watch};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::server::TlsStream;

use crate::certificate::{CertificateKind, Identity};
use crate::command::{self, Token};
use crate::fault::{Action, Fault, Plan};
use crate::fetch::{self, Item, Reply};
use crate::mime::{Entity, string};
use crate::store::{Folder, Message, Store};
use crate::view::View;
use crate::write;

const MAX_COMMAND: usize = 16 * 1024 * 1024;

/// One command as it arrived, without its tag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Received {
    /// Counted from zero in the order the connections were accepted.
    pub connection: usize,
    /// The password of `LOGIN` and the content of `APPEND` are never kept. The `DONE` that ends
    /// `IDLE` is a line of its own.
    pub line: String,
}

struct Shared {
    store: Store,
    faults: Plan,
    commands: Vec<Received>,
    /// Wakes the sessions in `IDLE`.
    changes: watch::Sender<()>,
    idling: usize,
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
            changes: watch::Sender::new(()),
            idling: 0,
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

    /// Reads or changes the mailbox; the change holds for the next command, and a session in
    /// `IDLE` is told about it at once.
    pub fn update<T>(&self, change: impl FnOnce(&mut Store) -> T) -> T {
        let mut shared = lock(&self.shared);
        let result = change(&mut shared.store);
        shared.changes.send_replace(());
        result
    }

    /// Connections that are waiting in `IDLE` now.
    pub fn idling(&self) -> usize {
        lock(&self.shared).idling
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

#[derive(Default, Clone)]
struct Session {
    authenticated: bool,
    folder: Option<Opened>,
}

#[derive(Clone)]
struct Opened {
    name: String,
    /// Opened with `SELECT`.
    writable: bool,
    view: View,
}

impl Session {
    fn writable(&self) -> bool {
        self.folder.as_ref().is_some_and(|opened| opened.writable)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Status {
    Ok,
    No,
    Bad,
}

pub(crate) struct Answer {
    replies: Vec<Reply>,
    status: Status,
    pub(crate) code: Option<String>,
    /// UIDs the command reaches, for faults aimed at some of them.
    uids: BTreeSet<u32>,
    close: bool,
}

impl Answer {
    pub(crate) fn new(status: Status) -> Self {
        Self {
            replies: Vec::new(),
            status,
            code: None,
            uids: BTreeSet::new(),
            close: false,
        }
    }

    pub(crate) fn ok(replies: Vec<Reply>) -> Self {
        Self {
            replies,
            ..Self::new(Status::Ok)
        }
    }

    pub(crate) fn refused(code: &str) -> Self {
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

enum Incoming {
    Command {
        bytes: Vec<u8>,
        /// Where the last literal ends.
        literal_end: Option<usize>,
        /// Bytes of a literal arrived before they were asked for.
        early: bool,
        /// Set when the fault for this command was already looked up.
        fault: Option<Option<Fault>>,
    },
    /// Refused before its content was asked for.
    Answered,
    Closed,
}

/// One command, asking for each literal it announces.
async fn read_command(
    stream: &mut Stream,
    shared: &Mutex<Shared>,
    connection: usize,
    authenticated: bool,
) -> io::Result<Incoming> {
    let mut command = Vec::new();
    let mut literal_end = None;
    let mut early = false;
    let mut taken = None;
    loop {
        let start = command.len();
        let room = (MAX_COMMAND - start) as u64;
        (&mut *stream)
            .take(room)
            .read_until(b'\n', &mut command)
            .await?;
        if !command.ends_with(b"\n") {
            return Ok(Incoming::Closed);
        }
        let Some(length) = command::literal_length(&command[start..]) else {
            return Ok(Incoming::Command {
                bytes: command,
                literal_end,
                early,
                fault: taken,
            });
        };
        if length > MAX_COMMAND - command.len() {
            return Ok(Incoming::Closed);
        }
        let tokens = command::tokens(&command);
        let content = tokens.len() >= 4 && tokens[1].text().eq_ignore_ascii_case("APPEND");
        if content && taken.is_none() {
            let tag = tokens[0].text();
            let line = recorded(&command[tag.len() + 1..], &tokens[1..]);
            let (fault, refusal) = {
                let mut shared = lock(shared);
                let fault = shared.faults.take(&line, &BTreeSet::new(), false);
                let refusal = if authenticated {
                    write::destination(&shared.store, &tokens[2].text()).err()
                } else {
                    Some(Answer::new(Status::Bad))
                };
                let stops = fault
                    .as_ref()
                    .is_some_and(|fault| !fault.takes_effect() || refusal.is_some());
                if stops || refusal.is_some() {
                    shared.commands.push(Received { connection, line });
                }
                (fault, refusal)
            };
            match fault {
                Some(fault) if fault.action == Action::DropInContent => {
                    send(stream, b"+ go on\r\n").await?;
                    let mut half = vec![0; length / 2];
                    stream.read_exact(&mut half).await?;
                    return Ok(Incoming::Closed);
                }
                Some(fault) if !fault.takes_effect() => {
                    let kept = fail(stream, &tag, Answer::ok(Vec::new()), fault, false).await?;
                    return Ok(if kept {
                        Incoming::Answered
                    } else {
                        Incoming::Closed
                    });
                }
                fault => {
                    if let Some(refusal) = refusal {
                        send(stream, &refusal.tagged(&tag)).await?;
                        return Ok(Incoming::Answered);
                    }
                    taken = Some(fault);
                }
            }
        }
        // why: a client has to wait for `+`, or a refusal leaves it sending content as commands
        early |= !stream.buffer().is_empty();
        send(stream, b"+ go on\r\n").await?;
        let start = command.len();
        command.resize(start + length, 0);
        stream.read_exact(&mut command[start..]).await?;
        literal_end = Some(command.len());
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
    loop {
        let (input, literal_end, early, taken) =
            match read_command(stream, shared, connection, session.authenticated).await? {
                Incoming::Command {
                    bytes,
                    literal_end,
                    early,
                    fault,
                } => (bytes, literal_end, early, fault),
                Incoming::Answered => continue,
                Incoming::Closed => return Ok(()),
            };
        // why: the content of a literal may end in the white space that is trimmed here
        let end = input.trim_ascii_end().len().max(literal_end.unwrap_or(0));
        let space = input[..end].iter().position(|&byte| byte == b' ');
        let Some(space) = space else {
            send(stream, b"* BAD no command\r\n").await?;
            continue;
        };
        let tag = String::from_utf8_lossy(&input[..space]).into_owned();
        let rest = &input[space + 1..end];
        let tokens = command::tokens(rest);
        let line = recorded(rest, &tokens);
        if early {
            lock(shared).commands.push(Received { connection, line });
            send(stream, &Answer::new(Status::Bad).tagged(&tag)).await?;
            continue;
        }
        if line.eq_ignore_ascii_case("IDLE") && session.authenticated && lock(shared).store.idle {
            if !idle(stream, shared, connection, &tag, &mut session).await? {
                return Ok(());
            }
            continue;
        }
        let ends_in_literal = literal_end == Some(end);
        let (answer, fault, applied) = {
            let mut shared = lock(shared);
            shared.commands.push(Received {
                connection,
                line: line.clone(),
            });
            // why: a refused command must change nothing, so the answer is built from a copy
            let attempt = |spared: &BTreeSet<u32>| {
                let mut store = shared.store.clone();
                let mut next = session.clone();
                let answer = respond(&mut store, &mut next, &tokens, ends_in_literal, spared);
                (answer, store, next)
            };
            let (mut answer, mut store, mut next) = attempt(&BTreeSet::new());
            let fault = match taken {
                Some(fault) => fault,
                None => {
                    let has_literal = answer.replies.iter().any(|reply| reply.literal.is_some());
                    shared.faults.take(&line, &answer.uids, has_literal)
                }
            };
            let split = fault.as_ref().filter(|fault| fault.splits_move(&line));
            if let Some(fault) = split {
                let mut store_of_others = shared.store.clone();
                let mut next_of_others = session.clone();
                answer = respond(
                    &mut store_of_others,
                    &mut next_of_others,
                    &tokens,
                    ends_in_literal,
                    &fault.uids,
                );
                (store, next) = (store_of_others, next_of_others);
            }
            let applied = split.is_some() || fault.as_ref().is_none_or(Fault::takes_effect);
            if applied {
                shared.store = store;
                session = next;
                shared.changes.send_replace(());
            }
            (answer, fault, applied)
        };
        match fault {
            Some(fault) => {
                if !fail(stream, &tag, answer, fault, applied).await? {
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
}

/// Counts a session among those in `IDLE` for as long as it lives.
struct Waiting<'a>(&'a Mutex<Shared>);

impl<'a> Waiting<'a> {
    fn new(shared: &'a Mutex<Shared>) -> Self {
        lock(shared).idling += 1;
        Self(shared)
    }
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        lock(self.0).idling -= 1;
    }
}

/// What happened to the open folder since the session last heard of it.
fn news(shared: &Mutex<Shared>, session: &mut Session) -> Vec<Reply> {
    match &mut session.folder {
        Some(opened) => lock(shared)
            .store
            .find(&opened.name)
            .map_or_else(Vec::new, |folder| opened.view.catch_up(folder)),
        None => Vec::new(),
    }
}

/// `IDLE` up to its tagged answer; `false` ends the connection.
async fn idle(
    stream: &mut Stream,
    shared: &Mutex<Shared>,
    connection: usize,
    tag: &str,
    session: &mut Session,
) -> io::Result<bool> {
    let record = |line: String| {
        lock(shared).commands.push(Received { connection, line });
    };
    record("IDLE".to_owned());
    let (mut fault, mut changes) = {
        let mut shared = lock(shared);
        let fault = shared.faults.take("IDLE", &BTreeSet::new(), false);
        (fault, shared.changes.subscribe())
    };
    if let Some(fault) = fault.take_if(|fault| !fault.takes_effect()) {
        return fail(stream, tag, Answer::ok(Vec::new()), fault, false).await;
    }
    send(stream, b"+ idling\r\n").await?;
    let at_once = |fault: &mut Fault| {
        matches!(
            fault.action,
            Action::Drop
                | Action::Bye(_)
                | Action::Silence
                | Action::DropAfter(0)
                | Action::NoAfter(0)
        )
    };
    if let Some(fault) = fault.take_if(at_once) {
        return fail(stream, tag, Answer::ok(Vec::new()), fault, true).await;
    }
    let _waiting = Waiting::new(shared);
    let mut line = Vec::new();
    loop {
        let replies = news(shared, session);
        if let Some(planned) = &mut fault
            && let Action::DropAfter(left) | Action::NoAfter(left) = &mut planned.action
        {
            if replies.len() >= *left {
                let planned = planned.clone();
                return fail(stream, tag, Answer::ok(replies), planned, true).await;
            }
            *left -= replies.len();
        }
        for reply in &replies {
            send(stream, &reply.bytes).await?;
        }
        let room = (MAX_COMMAND - line.len()) as u64;
        let mut limited = (&mut *stream).take(room);
        // why: a read that loses the race keeps what it got in `line`
        tokio::select! {
            read = limited.read_until(b'\n', &mut line) => {
                read?;
                break;
            }
            changed = changes.changed() => {
                if changed.is_err() {
                    return Ok(false);
                }
            }
        }
    }
    if !line.ends_with(b"\n") {
        return Ok(false);
    }
    let done = line.trim_ascii_end().eq_ignore_ascii_case(b"DONE");
    if !done {
        // why: not recorded as it arrived, it could be a `LOGIN` with its password
        let tokens = command::tokens(&line);
        record(recorded(&line, tokens.get(1..).unwrap_or_default()));
        send(stream, &Answer::new(Status::Bad).tagged(tag)).await?;
        return Ok(false);
    }
    record("DONE".to_owned());
    let replies = news(shared, session);
    let answer = Answer::ok(replies);
    match fault {
        Some(fault) => fail(stream, tag, answer, fault, true).await,
        None => {
            let mut out = joined(&answer.replies);
            out.extend(answer.tagged(tag));
            send(stream, &out).await?;
            Ok(true)
        }
    }
}

fn joined(replies: &[Reply]) -> Vec<u8> {
    replies
        .iter()
        .flat_map(|reply| reply.bytes.iter().copied())
        .collect()
}

/// Answers the way the fault says; `false` ends the connection.
async fn fail(
    stream: &mut Stream,
    tag: &str,
    mut answer: Answer,
    fault: Fault,
    applied: bool,
) -> io::Result<bool> {
    let chosen = |reply: &Reply| {
        reply
            .uid
            .is_some_and(|uid| fault.uids.is_empty() || fault.uids.contains(&uid))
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
        Action::Drop | Action::DropInContent => {}
        Action::No(code) => {
            let others: Vec<u8> = if applied {
                joined(&answer.replies)
            } else if fault.uids.is_empty() {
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
        Action::NoAfter(count) => {
            let count = count.min(answer.replies.len());
            let mut out = joined(&answer.replies[..count]);
            out.extend(Answer::new(Status::No).tagged(tag));
            send(stream, &out).await?;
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
    for (offered, name) in [
        (store.idle, "IDLE"),
        (store.uidplus, "UIDPLUS"),
        (store.uid_move, "MOVE"),
    ] {
        if offered {
            names.push(name);
        }
    }
    names.join(" ")
}

fn respond(
    store: &mut Store,
    session: &mut Session,
    tokens: &[Token],
    ends_in_literal: bool,
    spared: &BTreeSet<u32>,
) -> Answer {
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
        "NOOP" => Answer::ok(match &mut session.folder {
            Some(opened) => store
                .find(&opened.name)
                .map_or_else(Vec::new, |folder| opened.view.catch_up(folder)),
            None => Vec::new(),
        }),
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
        "APPEND" if ends_in_literal => write::append(store, arguments),
        "UID MOVE" if store.uid_move => move_messages(store, session, arguments, spared),
        // why: recorded so that a test can see them, without any effect on the mailbox
        "COPY" | "UID COPY" => Answer::ok(Vec::new()),
        "EXPUNGE" | "UID EXPUNGE" => changing(session),
        "MOVE" if store.uid_move => changing(session),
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
    session.folder = Some(Opened {
        name,
        writable,
        view: View::of(folder),
    });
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
    let Some(opened) = &session.folder else {
        return Err(Answer::new(Status::Bad));
    };
    store
        .find(&opened.name)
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
    let largest = largest_uid(folder);
    let matches: Box<dyn Fn(&Message) -> bool + '_> = match words.as_slice() {
        [all] if all.eq_ignore_ascii_case("ALL") => Box::new(|_| true),
        [uid, set] if uid.eq_ignore_ascii_case("UID") => {
            Box::new(move |message| command::in_set(set, message.uid, largest))
        }
        // why: a real server matches any part of the value, whatever its case
        [header, name, value] if header.eq_ignore_ascii_case("HEADER") => {
            let value = value.to_ascii_lowercase();
            Box::new(move |message| {
                Entity::parse(&message.content)
                    .field(name)
                    .is_some_and(|field| {
                        String::from_utf8_lossy(&field)
                            .to_ascii_lowercase()
                            .contains(&value)
                    })
            })
        }
        [item, id] if item.eq_ignore_ascii_case("X-GM-MSGID") && store.gmail => {
            let id: Option<u64> = id.parse().ok();
            Box::new(move |message| Some(message.gmail_message_id) == id)
        }
        _ => return Answer::new(Status::Bad),
    };
    let uids: BTreeSet<u32> = folder
        .messages
        .iter()
        .filter(|message| matches(message))
        .map(|message| message.uid)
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
    let sets_seen = session.writable()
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

/// A command that needs the folder to be open with `SELECT` and has no effect here.
fn changing(session: &Session) -> Answer {
    match &session.folder {
        None => Answer::new(Status::Bad),
        Some(opened) if !opened.writable => Answer::refused("CANNOT"),
        Some(_) => Answer::ok(Vec::new()),
    }
}

/// `UID MOVE`, leaving the `spared` messages where they are.
fn move_messages(
    store: &mut Store,
    session: &mut Session,
    arguments: &[Token],
    spared: &BTreeSet<u32>,
) -> Answer {
    let writable = session.writable();
    let Some(opened) = &mut session.folder else {
        return Answer::new(Status::Bad);
    };
    if !writable {
        return Answer::refused("CANNOT");
    }
    let [Token::Atom(set), destination] = arguments else {
        return Answer::new(Status::Bad);
    };
    let destination = destination.text();
    if let Err(refusal) = write::destination(store, &destination) {
        return refusal;
    }
    let Some(source) = store.find(&opened.name) else {
        return Answer::refused("NONEXISTENT");
    };
    let largest = largest_uid(source);
    let chosen: BTreeSet<u32> = source
        .messages
        .iter()
        .map(|message| message.uid)
        .filter(|&uid| command::in_set(set, uid, largest))
        .collect();
    let mut replies = opened.view.catch_up(source);
    let moved: Vec<u32> = chosen.difference(spared).copied().collect();
    let copied = write::move_messages(store, &opened.name, &destination, &moved);
    if store.uidplus && !moved.is_empty() {
        let list = |uids: &[u32]| {
            let uids: Vec<String> = uids.iter().map(u32::to_string).collect();
            uids.join(",")
        };
        replies.push(Reply::line(format!(
            "* OK [COPYUID {} {} {}] moved",
            store.folder(&destination).uid_validity,
            list(&moved),
            list(&copied)
        )));
    }
    replies.extend(opened.view.catch_up(store.folder(&opened.name)));
    Answer {
        uids: chosen,
        ..Answer::ok(replies)
    }
}

/// `STORE`, which a client that only reads never sends.
fn change_flags(store: &mut Store, session: &Session, verb: &str, arguments: &[Token]) -> Answer {
    let folder = match opened(store, session) {
        Ok(folder) => folder,
        Err(answer) => return answer,
    };
    if !session.writable() {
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
