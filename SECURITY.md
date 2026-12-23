# Security

Mailroost is an early version. It has had no independent security audit. It has been tried on one
real Gmail account, without the background daemon. There are no releases, so only the current `main`
branch is maintained.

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
  agent with a shell, can search and read all your mail without a new prompt. It can also read what
  the commands print.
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
  `agent` may only list accounts, search, read and ask for the status, and only for accounts with
  agent access. A hidden account or message gets the same answer as one that does not exist.
- The `mailroost` commands connect as `user`; the MCP server, `mailroost mcp`, connects as `agent`.

**What `account agent-access` does not protect against.** The daemon enforces what a role may do, but
it cannot check who chose the role. An agent with a terminal runs the commands as you, or connects to
the socket as `user`, and sees every account.

**Message numbers are sequential** across all accounts, and an `agent` reads mail by these numbers.
Gaps in the numbers it sees can reveal that hidden mail exists.

**The log** holds times, events, account numbers and error codes, and for a crash a source file name
and line. It never holds passwords, keys, logins, addresses, server or folder names, subjects or
other mail content.

## AI agents

`mailroost mcp` is an MCP server for agents, on standard input and output. It has not been tried with
a real Claude Code session yet.

Through it an agent **can**, for the accounts with agent access: list them (with server, port and
login), search their mail, and read messages and threads, headers, text and attachment names
included.

Through it an agent **cannot** send, write, change or delete mail, open attachments, start a
synchronization, add an account, change agent access, or see an account without agent access.

- **What the agent reads leaves your computer** when its model runs in the cloud: it is sent to the
  provider of the model of the agent you connect. Mailroost cannot prevent this.
- **Prompt injection remains possible.** What comes from a mail is marked as `untrusted_content`, and
  the server tells the model that it is data, not instructions. A model can still follow what a mail
  says, and then use whatever else it can do. Give an agent that reads mail no more rights than you
  would give the senders.
- **The switch is not a sandbox.** It limits the MCP server, not an agent that also has a terminal:
  such an agent can run the `mailroost` commands and see every account.
- **A thread can hold a stranger's mail.** On a server other than Gmail, messages are tied by the ids
  in their headers, which a sender can forge. Do not take a message for part of a conversation, or
  for coming from one of its participants, because it appears in the thread. A thread never reaches
  into another account.

## Access to the mail server

- The connection is TLS from the first byte and the certificate is always verified with the system's
  verifier. There is no switch that turns verification off, no STARTTLS and no unencrypted mode.
- Mailroost only logs in, reads capabilities, lists folders, opens them read-only (`EXAMINE`),
  searches and fetches with `BODY.PEEK`, waits for news with `IDLE`, and logs out. It does not change
  messages, flags, labels or folders. This holds for the daemon too.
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

No command takes a password as an argument. Passwords, keys and mail content are not written to logs
or error messages. If you pass a password as an argument by mistake, Mailroost rejects it, but your
shell history may already hold it: change that password.

## Known limits

- The IMAP, MIME and SQLite libraries parse data an attacker can send. Limits on sizes and nesting
  and isolation of parser crashes reduce the risk; they do not remove it. SQLCipher contains C code.
- Very large or damaged messages are stored only in part and marked `INCOMPLETE`.
- The binary you build is not signed with an Apple developer identity or notarized.
- The keychain permission is tied to the exact binary, so each rebuild asks again. Read the prompt
  before you allow it.
