//! A filter between TLS and the IMAP library. It hands the library one complete response at a time,
//! after bounding its size and nesting and rewriting the forms `imap-proto` cannot read.

use std::error::Error;
use std::fmt;
use std::future::Future as _;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::time::{Sleep, sleep};

use super::error::ServerCode;

// why: `imap-proto` parses nested lists by recursion without a limit, and a stack overflow ends the
// whole process instead of one task
const MAX_DEPTH: usize = 48;

#[derive(Debug, Clone, Copy)]
pub(super) enum GuardError {
    TooLarge,
    Malformed,
}

impl fmt::Display for GuardError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::TooLarge => "the response is too large",
            Self::Malformed => "the response cannot be framed",
        })
    }
}

impl Error for GuardError {}

impl From<GuardError> for io::Error {
    fn from(error: GuardError) -> Self {
        io::Error::other(error)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// A status or continuation line, whose free text may hold anything that looks like syntax.
    Text,
    Fetch,
    List,
    Data,
}

#[derive(Debug, Clone, Copy, Default)]
enum Mode {
    #[default]
    Normal,
    Quoted {
        start: usize,
        escaped: bool,
    },
    Escape {
        start: usize,
    },
    Literal(usize),
}

#[derive(Default)]
struct Scan {
    position: usize,
    kind: Option<Kind>,
    mode: Mode,
    depth: usize,
    /// Where an attribute of a `FETCH` may begin.
    attributes: Vec<usize>,
    /// Quoted strings that hold escapes, quotes included.
    escaped: Vec<(usize, usize)>,
}

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Status {
    pub bye: Option<Option<ServerCode>>,
    /// The code of the last tagged status line.
    pub code: Option<ServerCode>,
}

pub(super) struct Guarded<S> {
    inner: S,
    idle: Duration,
    timer: Option<Pin<Box<Sleep>>>,
    max_response: usize,
    max_command: usize,
    command_bytes: usize,
    input: Vec<u8>,
    scan: Scan,
    output: Vec<u8>,
    delivered: usize,
    status: Status,
}

// why: the buffers hold mail content and, for no longer than the login, what the server echoes
impl<S> fmt::Debug for Guarded<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Guarded")
    }
}

impl<S> Guarded<S> {
    pub(super) fn new(inner: S, idle: Duration, max_response: usize, max_command: usize) -> Self {
        Self {
            inner,
            idle,
            timer: None,
            max_response,
            max_command,
            command_bytes: 0,
            input: Vec::new(),
            scan: Scan::default(),
            output: Vec::new(),
            delivered: 0,
            status: Status::default(),
        }
    }

    /// Replaces the silence limit and starts counting anew.
    pub(super) fn set_idle(&mut self, idle: Duration) {
        self.idle = idle;
        self.timer = None;
    }

    pub(super) fn status(&self) -> Status {
        self.status
    }

    /// Moves the next complete response to the output. `false` means more bytes are needed.
    fn release(&mut self) -> Result<bool, GuardError> {
        let Some(length) = self.scan.advance(&self.input, self.max_response)? else {
            return Ok(false);
        };
        if length > self.max_response {
            return Err(GuardError::TooLarge);
        }
        let scan = std::mem::take(&mut self.scan);
        let response = &self.input[..length];

        let tagged = !response.starts_with(b"*") && !response.starts_with(b"+");
        if tagged {
            self.status.code = response_code(response);
            self.command_bytes = 0;
        } else {
            if word(response, 1).eq_ignore_ascii_case(b"BYE") {
                self.status.bye = Some(response_code(response));
            }
            self.command_bytes = self.command_bytes.saturating_add(length);
            if self.command_bytes > self.max_command {
                return Err(GuardError::TooLarge);
            }
        }

        self.output = rewrite(response, &scan);
        self.delivered = 0;
        self.input.drain(..length);
        // why: one large response must not keep its memory for the rest of the session
        self.input.shrink_to(64 * 1024);
        Ok(true)
    }
}

impl Scan {
    /// The length of the first response in `input`, once all of it is there.
    fn advance(&mut self, input: &[u8], limit: usize) -> Result<Option<usize>, GuardError> {
        if self.kind.is_none() {
            self.kind = classify(input);
        }
        let Some(kind) = self.kind else {
            return within(input.len(), limit);
        };

        while self.position < input.len() {
            let at = self.position;
            let byte = input[at];
            let ends_line = byte == b'\n' && at > 0 && input[at - 1] == b'\r';

            if kind == Kind::Text {
                self.position += 1;
                if ends_line {
                    return Ok(Some(at + 1));
                }
                continue;
            }

            match self.mode {
                Mode::Literal(remaining) => {
                    let taken = remaining.min(input.len() - at);
                    self.position += taken;
                    self.mode = match remaining - taken {
                        0 => Mode::Normal,
                        left => Mode::Literal(left),
                    };
                    continue;
                }
                Mode::Quoted { start, escaped } => match byte {
                    b'\\' => self.mode = Mode::Escape { start },
                    b'"' => {
                        if escaped {
                            self.escaped.push((start, at + 1));
                        }
                        self.mode = Mode::Normal;
                    }
                    b'\r' | b'\n' => return Err(GuardError::Malformed),
                    _ => {}
                },
                Mode::Escape { start } => {
                    self.mode = Mode::Quoted {
                        start,
                        escaped: true,
                    };
                }
                Mode::Normal => match byte {
                    b'"' => {
                        self.mode = Mode::Quoted {
                            start: at,
                            escaped: false,
                        };
                    }
                    b'(' => {
                        self.depth += 1;
                        if self.depth > MAX_DEPTH {
                            return Err(GuardError::Malformed);
                        }
                    }
                    b')' => self.depth = self.depth.saturating_sub(1),
                    b'{' => match literal_header(&input[at..])? {
                        Header::Incomplete => break,
                        Header::NotOne => {}
                        Header::Literal { header, length } => {
                            if at.saturating_add(header).saturating_add(length) > limit {
                                return Err(GuardError::TooLarge);
                            }
                            self.position += header;
                            if length > 0 {
                                self.mode = Mode::Literal(length);
                            }
                            continue;
                        }
                    },
                    b'x' | b'X' | b'i' | b'I'
                        if kind == Kind::Fetch
                            && self.depth == 1
                            && at > 0
                            && matches!(input[at - 1], b' ' | b'(') =>
                    {
                        self.attributes.push(at);
                    }
                    _ if ends_line => {
                        self.position += 1;
                        return Ok(Some(at + 1));
                    }
                    _ => {}
                },
            }
            self.position += 1;
        }
        within(input.len(), limit)
    }
}

fn within(length: usize, limit: usize) -> Result<Option<usize>, GuardError> {
    if length > limit {
        Err(GuardError::TooLarge)
    } else {
        Ok(None)
    }
}

/// `None` until enough of the first line has arrived to tell.
fn classify(input: &[u8]) -> Option<Kind> {
    let first = *input.first()?;
    if first != b'*' {
        return Some(Kind::Text);
    }
    let mut words = input
        .get(2..)?
        .splitn(3, |&byte| byte == b' ' || byte == b'\r');
    let name = words.next()?;
    let second = words.next()?;
    let is = |word: &[u8], text: &str| word.eq_ignore_ascii_case(text.as_bytes());
    if ["OK", "NO", "BAD", "BYE", "PREAUTH"]
        .iter()
        .any(|status| is(name, status))
    {
        Some(Kind::Text)
    } else if is(name, "LIST") {
        Some(Kind::List)
    } else if !name.is_empty() && name.iter().all(u8::is_ascii_digit) {
        // why: the second word is only known once something follows it
        words.next()?;
        Some(if is(second, "FETCH") {
            Kind::Fetch
        } else {
            Kind::Data
        })
    } else {
        Some(Kind::Data)
    }
}

enum Header {
    Incomplete,
    NotOne,
    Literal { header: usize, length: usize },
}

/// Reads `{length}CRLF` at the start of `bytes`.
fn literal_header(bytes: &[u8]) -> Result<Header, GuardError> {
    let digits = bytes[1..].iter().take_while(|b| b.is_ascii_digit()).count();
    // why: more digits than any limit needs, so the number cannot overflow below
    if digits > 12 {
        return Err(GuardError::TooLarge);
    }
    let after = &bytes[1 + digits..];
    let end = b"}\r\n";
    if after.len() < end.len() {
        return Ok(if end.starts_with(after) {
            Header::Incomplete
        } else {
            Header::NotOne
        });
    }
    if digits == 0 || !after.starts_with(end) {
        return Ok(Header::NotOne);
    }
    let length = bytes[1..1 + digits]
        .iter()
        .try_fold(0usize, |total, digit| {
            total
                .checked_mul(10)?
                .checked_add(usize::from(digit - b'0'))
        })
        .ok_or(GuardError::TooLarge)?;
    Ok(Header::Literal {
        header: 1 + digits + end.len(),
        length,
    })
}

fn word(line: &[u8], index: usize) -> &[u8] {
    line.split(|&byte| byte == b' ' || byte == b'\r')
        .nth(index)
        .unwrap_or_default()
}

fn response_code(line: &[u8]) -> Option<ServerCode> {
    let code = word(line, 2).strip_prefix(b"[")?;
    let end = code.iter().position(|&byte| byte == b']');
    ServerCode::from_token(&code[..end.unwrap_or(code.len())])
}

struct Edit {
    start: usize,
    end: usize,
    with: Vec<u8>,
}

fn rewrite(response: &[u8], scan: &Scan) -> Vec<u8> {
    let mut edits = Vec::new();
    match scan.kind {
        Some(Kind::Fetch) => {
            for &at in &scan.attributes {
                edits.extend(labels(response, at).or_else(|| nil_date(response, at)));
            }
            // why: the parser returns quoted strings with their escapes, and a literal as it is
            edits.extend(
                scan.escaped
                    .iter()
                    .map(|&(start, end)| as_literal(response, start, end)),
            );
        }
        Some(Kind::List) => {
            // why: only the mailbox name ends the line; the delimiter has to stay quoted
            let last = response.trim_ascii_end().len();
            edits.extend(
                scan.escaped
                    .iter()
                    .filter(|&&(_, end)| end == last)
                    .map(|&(start, end)| as_literal(response, start, end)),
            );
        }
        _ => {}
    }
    edits.sort_by_key(|edit| edit.start);

    let mut output = Vec::with_capacity(response.len());
    let mut copied = 0;
    for edit in edits {
        // why: a quoted label lies inside the label list that was already rewritten as a whole
        if edit.start < copied {
            continue;
        }
        output.extend_from_slice(&response[copied..edit.start]);
        output.extend_from_slice(&edit.with);
        copied = edit.end;
    }
    output.extend_from_slice(&response[copied..]);
    output
}

fn unescape(quoted: &[u8]) -> Vec<u8> {
    let mut plain = Vec::with_capacity(quoted.len());
    let mut bytes = quoted.iter();
    while let Some(&byte) = bytes.next() {
        match byte {
            b'\\' => plain.extend(bytes.next()),
            _ => plain.push(byte),
        }
    }
    plain
}

fn as_literal(response: &[u8], start: usize, end: usize) -> Edit {
    let plain = unescape(&response[start + 1..end - 1]);
    let mut with = format!("{{{}}}\r\n", plain.len()).into_bytes();
    with.extend(plain);
    Edit { start, end, with }
}

fn value_after(response: &[u8], at: usize, name: &str) -> Option<usize> {
    let end = at + name.len();
    response
        .get(at..end)?
        .eq_ignore_ascii_case(name.as_bytes())
        .then_some(end)
}

fn is_nil(response: &[u8], at: usize) -> bool {
    value_after(response, at, "NIL")
        .is_some_and(|end| matches!(response.get(end), Some(b' ' | b')')))
}

// why: `imap-proto` 0.17.0 panics on `INTERNALDATE NIL`
fn nil_date(response: &[u8], at: usize) -> Option<Edit> {
    let start = value_after(response, at, "INTERNALDATE ")?;
    is_nil(response, start).then(|| Edit {
        start,
        end: start + 3,
        with: b"\"\"".to_vec(),
    })
}

/// Sends every label to the parser as quoted hexadecimal, which it reads whatever the label holds.
/// `imap-proto` 0.17.0 reads neither a literal label nor `NIL`.
fn labels(response: &[u8], at: usize) -> Option<Edit> {
    let start = value_after(response, at, "X-GM-LABELS ")?;
    if is_nil(response, start) {
        return Some(Edit {
            start,
            end: start + 3,
            with: b"()".to_vec(),
        });
    }
    if response.get(start) != Some(&b'(') {
        return None;
    }
    if let Some((end, with)) = hex_labels(response, start) {
        return Some(Edit { start, end, with });
    }
    // why: `NIL` is skipped by the parser, so a list in a form not understood here fails its
    // message and not the whole response
    Some(Edit {
        start,
        end: list_end(response, start)?,
        with: b"NIL".to_vec(),
    })
}

/// Where the list that opens at `start` ends, and what replaces it.
fn hex_labels(response: &[u8], start: usize) -> Option<(usize, Vec<u8>)> {
    let mut position = start + 1;
    let mut with = b"(".to_vec();
    loop {
        while response.get(position) == Some(&b' ') {
            position += 1;
        }
        let label = match *response.get(position)? {
            b')' => break,
            b'"' => {
                let end = quoted_end(response, position)?;
                let label = unescape(&response[position + 1..end - 1]);
                position = end;
                label
            }
            b'{' => {
                let (content, end) = literal_span(response, position)?;
                position = end;
                response[content..end].to_vec()
            }
            b'(' => return None,
            _ => {
                let length = response[position..]
                    .iter()
                    .position(|&byte| matches!(byte, b' ' | b')' | b'(' | b'"' | b'{' | b'\r'))?;
                if length == 0 {
                    return None;
                }
                let label = response[position..position + length].to_vec();
                position += length;
                label
            }
        };
        if with.len() > 1 {
            with.push(b' ');
        }
        with.push(b'"');
        for byte in label {
            with.extend(format!("{byte:02x}").into_bytes());
        }
        with.push(b'"');
    }
    with.push(b')');
    Some((position + 1, with))
}

/// The index after the closing quote of the string that opens at `start`.
fn quoted_end(response: &[u8], start: usize) -> Option<usize> {
    let mut at = start + 1;
    loop {
        match *response.get(at)? {
            b'"' => return Some(at + 1),
            b'\\' => at += 2,
            _ => at += 1,
        }
    }
}

/// Where the content of the literal that opens at `start` begins and ends.
fn literal_span(response: &[u8], start: usize) -> Option<(usize, usize)> {
    let Ok(Header::Literal { header, length }) = literal_header(&response[start..]) else {
        return None;
    };
    let content = start.checked_add(header)?;
    let end = content.checked_add(length)?;
    (end <= response.len()).then_some((content, end))
}

fn list_end(response: &[u8], start: usize) -> Option<usize> {
    let (mut at, mut depth) = (start, 0usize);
    loop {
        match *response.get(at)? {
            b'"' => at = quoted_end(response, at)?,
            b'{' => at = literal_span(response, at).map_or(at + 1, |(_, end)| end),
            b'(' => {
                depth += 1;
                at += 1;
            }
            b')' => {
                depth -= 1;
                at += 1;
                if depth == 0 {
                    return Some(at);
                }
            }
            _ => at += 1,
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Guarded<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        loop {
            if this.delivered < this.output.len() {
                let rest = &this.output[this.delivered..];
                let count = rest.len().min(buf.remaining());
                buf.put_slice(&rest[..count]);
                this.delivered += count;
                if this.delivered == this.output.len() {
                    this.output = Vec::new();
                    this.delivered = 0;
                }
                return Poll::Ready(Ok(()));
            }
            if this.release()? {
                continue;
            }

            let mut chunk = [0; 8 * 1024];
            let mut read = ReadBuf::new(&mut chunk);
            match Pin::new(&mut this.inner).poll_read(cx, &mut read) {
                Poll::Ready(Ok(())) => {
                    this.timer = None;
                    if read.filled().is_empty() {
                        return Poll::Ready(if this.input.is_empty() {
                            Ok(())
                        } else {
                            Err(io::ErrorKind::UnexpectedEof.into())
                        });
                    }
                    this.input.extend_from_slice(read.filled());
                }
                Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                Poll::Pending => {
                    // why: counted from the last bytes received, so a large download over a slow
                    // link is not an error
                    let idle = this.idle;
                    let timer = this.timer.get_or_insert_with(|| Box::pin(sleep(idle)));
                    return match timer.as_mut().poll(cx) {
                        Poll::Ready(()) => Poll::Ready(Err(io::ErrorKind::TimedOut.into())),
                        Poll::Pending => Poll::Pending,
                    };
                }
            }
        }
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Guarded<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}
