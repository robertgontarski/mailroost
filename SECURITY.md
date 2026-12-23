# Security

Mailroost is an early version. It has had no independent security audit. It has been tried on one
real Gmail account, where the daemon synchronized the mail and saved one draft. That was before
accounts were synchronized side by side; that, the access levels and the log of agents have not been
tried on a real account. There are no releases, so only the current `main` branch is maintained.

## Reporting a problem

Please do not describe a vulnerability in a public issue.

- If the repository's **Security** tab offers **Report a vulnerability**, use it.
- If it does not, open an issue that only asks the maintainer for a private channel, with no details.

Never attach real mail, database files, passwords or keys. Reproduce with made-up data.

## What the encryption protects

The whole database is encrypted with SQLCipher, including the search index and the write-ahead log.
The key is 32 random bytes kept in the macOS login keychain. Account passwords are kept there too.
The data directory is readable by your user only.

This protects the database files **at rest**: a copy of them in a backup, on a disk or sent somewhere
by mistake cannot be read without the key. Mailroost never creates or opens an unencrypted database,
and never makes a new key for an existing one.

## What it does not protect

- **A program running as you.** Once you have allowed the installed `mailroost` binary to use its
  keychain entries, any program that can run it or connect to the daemon's socket, including an AI
  agent with a shell, can search and read all your mail without a new prompt, and, through the
  socket, save and replace drafts. It can also read what the commands print.
- **Someone who can unlock your login keychain**, for example with a backup that holds the keychain
  and the database and with your password.
- **Memory.** Keys, passwords and mail are in process memory in clear form, and are not wiped
  afterwards. The daemon keeps the database key and the account passwords it has read for as long as
  it runs. They can also reach swap.
- **Output you keep.** Terminal scrollback, redirected files and anything you paste elsewhere are not
  encrypted.
- **A compromised Mac or account.** Malware with your rights or administrator rights is out of scope.
- **The mail on the server.** Your provider still has it.
- **Deleted data elsewhere.** Mailroost asks SQLite to overwrite deleted content, but older copies can
  survive in backups, file system snapshots and on solid-state storage.
- **Size and times of the files**, which show that there is mail and roughly how much.

Keep FileVault on.

## The background daemon

Only the daemon opens the database, the keychain and the mail connections. The commands ask it, and
`account add` sends it the password you typed.

- It listens on a Unix socket, `daemon.sock`, and on no TCP port. The data directory has mode `0700`
  and the socket `0600`. A connection from another user is closed.
- A connection names its role, `user` or `agent`, and the daemon decides every request by it. An
  `agent` may only list accounts, search, read messages and threads, ask for the status, and create
  and update drafts. It sees only accounts with agent access, and creates and updates drafts only in
  those at the level `draft` or `send`. A hidden account or message gets the same answer as one that
  does not exist; a level that is too low is refused openly. An agent cannot read the log of agents.
- The `text` and `from` of an agent's search take at most 1 KiB and 32 words each. Searches and reads
  of agents have their own connection to the database, so yours do not wait for them. Changes of
  drafts take turns with the synchronization of their account: your `sync` of that account can wait
  for those already queued.
- Agents cannot hold all connections to the socket. Connections that have not said who they are yet,
  or are being refused, can still fill them for up to 10 seconds.
- The `mailroost` commands connect as `user`; the MCP server, `mailroost mcp`, connects as `agent`.
- Each account is synchronized on its own, with its own connection to the database. All accounts
  share that one encrypted database.

**What `account agent-access` does not protect against.** The daemon enforces what a role may do, but
it cannot check who chose the role. An agent with a terminal runs the commands as you, or connects to
the socket as `user`, and sees every account.

**The time of a search still depends a little on hidden mail.** One index covers all accounts, and
hidden mail is left out only after the words were looked up. A word that many hidden messages hold
takes measurably longer to search than a word that none holds: in a test with 60,000 such messages,
about 10 ms against 1 ms for one word, and about 80 ms against 2 ms for that word repeated 32 times.
An agent that measures this can learn that a word is common in mail it may not see.

**Message numbers are sequential** across all accounts, and an `agent` reads mail by these numbers.
Gaps in the numbers it sees can reveal that hidden mail exists.

**The daemon's log** holds times, events, account numbers and error codes, and for a crash a source
file name and line. It never holds passwords, keys, logins, addresses, server or folder names,
subjects or other mail content. Of a draft it records only that it was saved, replaced or failed.

## AI agents

`mailroost mcp` is an MCP server for agents, on standard input and output. It has been tried
only briefly on a real account.

What it can do depends on the level you set for each account with
`mailroost account agent-access`: `off` (the default), `read`, `draft` or `send`.

Through it an agent **can**, for the accounts at `read` or above: list them (with server, port, login
and level), search their mail, and read messages and threads, headers, text and attachment names
included. For the accounts at `draft` or `send` it can also save and replace [drafts](#drafts).

Through it an agent **cannot** send mail, delete it, change any mail but a draft, open attachments,
start a synchronization, add an account, change agent access, read the log of agents, or see an
account without agent access. `update_draft` does move the old version of a draft to the trash.

**`send` and `organize` allow nothing more yet.** You can set the level `send` and `--organize on`,
but Mailroost cannot send mail and no tool organizes it. `send` allows what `draft` does. An account
that was open to agents before there were levels has the level `draft`.

- **What the agent reads leaves your computer** when its model runs in the cloud: it is sent to the
  provider of the model of the agent you connect. Mailroost cannot prevent this.
- **Prompt injection remains possible.** What comes from a mail is marked as `untrusted_content`, and
  the server tells the model that it is data, not instructions. A model can still follow what a mail
  says, and then use whatever else it can do. Give an agent that reads mail no more rights than you
  would give the senders.
- **A mail can persuade an agent to write or overwrite a draft**, for example one that carries your
  private mail to a stranger's address. An agent can replace any draft of an account at `draft` or
  `send`, yours included, and the daemon does not limit how many drafts it saves. Read a draft, with
  all its recipients, before you send it.
- **The levels are not a sandbox.** They limit the MCP server, not an agent that also has a terminal:
  such an agent can run the `mailroost` commands, see every account and raise the levels.
- **A thread can hold a stranger's mail.** On a server other than Gmail, messages are tied by the ids
  in their headers, which a sender can forge. Do not take a message for part of a conversation, or
  for coming from one of its participants, because it appears in the thread. A thread never reaches
  into another account.

## The log of agents

`mailroost agent log` shows what agents asked for through MCP. It is a record for you to check, not a
guard.

- **It shows only the `agent` role.** An agent with a terminal acts as you: nothing it does is
  recorded.
- An entry holds a time, a code for the action, an internal id of the account, the message number the
  agent asked for, a result and a count. It never holds mail content, subjects, addresses, file names,
  search words or the text of a draft.
- It is kept in the encrypted database for 90 days; of the successful reads only the newest 100,000,
  and apart from them the newest 100,000 refusals and failures, failed attempts at a change
  included. An agent can so push out older refusals, but not a change that was made or whose result
  is unknown.
- A change is recorded before it runs, and does not run when that fails. A read is not answered when
  its entry cannot be written. While something else is writing to the database, a read can be answered
  before its entry is written; if the daemon is killed then, the entry is lost.

## Drafts

Saving and replacing drafts is the one place where Mailroost changes the mail server. It happens only
on a `create_draft` or `update_draft` request, never during synchronization. One draft has
been saved on a real Gmail account; replacing one has not been tried on a real account.

It uses three commands that change, or can change, something:

- `APPEND`, to add a message with the `\Draft` flag to the drafts folder;
- `SELECT`, to open the drafts folder for writing;
- `UID MOVE`, to move one message with the `\Draft` flag from there to the trash.

It cannot send mail, and it uses no `STORE`, `EXPUNGE`, `COPY` or plain `MOVE`. The daemon finds both
folders itself, from the server's list, so a request cannot name them. A moved draft stays in the
trash for as long as the server keeps it.

**What protects a draft you wrote.** An update is refused unless the draft on the server still says
what Mailroost has stored. The new version is saved first and has to show on the server. Then the old
one is read again, and moved only if it is byte for byte what was compared. A break on the way can
leave both versions. When the server's `OK` to the move is lost, the old version is reported as moved
only if it is found in the trash, opened read-only, byte for byte; otherwise the result says that it
is not known what became of it.

**A small window remains** between that last read and `UID MOVE`. A draft edited then gets a new UID
in IMAP, which is not moved, so the edited version and the new one both stay. The result may then
still say that the old version was moved.

**What is checked.** Everything written into a header is checked, because addresses and ids can come
from other people's mail. An address needs exactly one `@` and no spaces, control characters or
punctuation that could add a recipient. Addresses, names and subjects take no control, invisible or
text-direction characters, and thread ids only printable ASCII. The text of a draft is not restricted
in this way. Lengths and the number of recipients are limited. The finished draft is read
back and rejected if a header or the text differs. In a reply, an address, name or id of the answered
mail that fails is left out, and such characters are removed from its subject.

## Access to the mail server

- The connection is TLS from the first byte and the certificate is always verified with the system's
  verifier. There is no switch that turns verification off, no STARTTLS and no unencrypted mode.
- Apart from [drafts](#drafts), Mailroost only logs in, reads capabilities, lists folders, opens
  them read-only (`EXAMINE`), searches and fetches with `BODY.PEEK`, waits for news with `IDLE`, and
  logs out. It does not change flags, labels or folders.
- The daemon connects on its own. While a server cannot be reached, it also tries a bare TCP
  connection to it, without logging in.
- This is a property of the program, not of the password. A Gmail app password or an IMAP password
  also allows changes. Protect and revoke it accordingly.
- A failed or cut-off answer is not treated as a complete one. Local copies are removed only after a
  complete list from the server, and large removals wait for your consent. The daemon never gives
  that consent.

## Untrusted content

Mail, and the folder names and answers of a server, are untrusted input.

- With `--json`, what a message says (subject, addresses, header ids and date, labels, attachment
  list, body) is under `untrusted_content`. Values outside it, such as the message id, the received
  date, the size and the account login, come from Mailroost, your settings or the mail server.
- JSON output writes control, invisible and text-direction characters as `\u` escapes. A program that
  parses the JSON gets the original characters back and has to handle them itself.
- Plain text output has these characters removed. It does **not** mark which lines are untrusted, and
  it does not detect look-alike letters or false sender names. Agents should use `--json`.
- Marking content does not stop prompt injection. Whatever reads the mail must treat it as data.
- A sender address is not verified. Mailroost does not check SPF, DKIM or DMARC.

## Secrets in logs and errors

No command takes a password as an argument. Passwords, keys and mail content, drafts included, are
not written to logs or error messages. If you pass a password as an argument by mistake, Mailroost rejects it, but your
shell history may already hold it: change that password.

## Known limits

- The IMAP, MIME and SQLite libraries parse data an attacker can send. Limits on sizes and nesting
  and isolation of parser crashes reduce the risk; they do not remove it. SQLCipher contains C code.
- Very large or damaged messages are stored only in part and marked `INCOMPLETE`.
- The binary you build is not signed with an Apple developer identity or notarized.
- The keychain permission is tied to the exact binary, so each rebuild asks again. Read the prompt
  before you allow it.
