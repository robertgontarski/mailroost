![Mailroost: Ferris the crab and envelopes with beaks sit on a wire like birds while one more envelope flies in](assets/banner.svg)

# Mailroost

Mailroost is a local mail client for macOS, meant for people and AI agents. The `mailroost` command
downloads the mail of a Gmail or IMAP account into an encrypted database on your Mac, then searches
and reads it without a network. A background daemon keeps that copy up to date. An AI agent can also
save drafts for you to send; Mailroost itself never sends mail.

> [!WARNING]
> **A cloud AI model that reads your mail sends it off your computer.** If an agent or assistant
> that runs in the cloud uses `mailroost`, or you paste its output into one, every message it reads
> is sent to that provider. No setting hides an account or a message from a program that can run
> `mailroost`, `account agent-access` included.

> [!WARNING]
> **[Drafts](#drafts) have hardly been tried on a real Gmail account:** one was saved, none was
> replaced. First use them with an account whose drafts you can afford to lose.

## Status

This is an early version: stage 1; from stage 2, the background daemon and an [MCP server](#mcp) that
lets AI agents read mail and write drafts; and, from stage 3, synchronization of several accounts at
the same time, access levels for agents and a [log of what agents did](#agent-log). There are no
releases; you build it from source. If you used an earlier version, read [Upgrading](#upgrading)
before you run this one.

**The daemon, started by `launchd`, has been tried on one real Gmail account:** it synchronized the
mail and saved one draft, asked for through the MCP server. That was before accounts were synchronized
side by side. Several accounts at once, the access levels, the log of agents, replacing a draft, waking
from sleep and a new login have not been tried on a real Mac or account. What is said here about Gmail
otherwise follows the code, which was written from documentation and tested against a fake server. Try
it on a test account first.

The only thing this version changes on the mail server is a draft, and only when asked to: it saves
a new one, or replaces one and moves the old version to the trash. It does **not**:

- send mail
- delete or label mail, mark it as read, or move anything but a draft it replaces
- download or open attachments (it only lists them)
- offer a graphical app
- sign in with OAuth, or support Outlook
- change the server, login or password of an account, or remove an account

## Requirements

- macOS. Passwords and the database key live in the macOS keychain, and there is no other place for
  them. Development happens on Apple silicon; Intel Macs have not been tried.
- [rustup](https://rustup.rs). The Rust version is pinned in `rust-toolchain.toml`.
- Xcode Command Line Tools, for the C compiler.
- An IMAP server that accepts TLS from the first byte (port 993 by default) and a password.
  STARTTLS and unencrypted connections are not supported.

## Install

In a clone of this repository:

```sh
cargo install --path crates/cli --locked
```

This puts one binary, `mailroost`, into `~/.cargo/bin`, which has to be on your `PATH`. Then start
the background daemon, which most commands need:

```sh
mailroost daemon install
```

Use that one installed binary for your daily work, not `cargo run` or a fresh build in `target/`.
macOS remembers your permission to use a keychain entry **per binary**, so every rebuilt or
reinstalled binary asks again, even if you chose "Always Allow" before. When macOS asks, choose
"Always Allow" once for each entry: one for the database key and one for each account password.

Do not set `OPENSSL_DIR` or `OPENSSL_LIB_DIR` while building. With them the database encryption is
built against that OpenSSL instead of Apple's CommonCrypto.

## Upgrading

**Back up the database and its key before you run this version on a database of an earlier one.** The
database gets a new schema when this version first opens it. The earlier version then refuses to open
it, and the upgrade cannot be undone. Stop the daemon, if you have one, run no other `mailroost`
command meanwhile, and copy the data directory:

```sh
mailroost daemon uninstall
cp -a ~/Library/Application\ Support/mailroost ~/mailroost-backup
```

The copy is encrypted with the same key, and without the key nobody can open it. The key is the entry
`db-key:v1` of the service `mailroost` in your login keychain, so make sure your keychain is backed up
too.

An account that was open to agents now has the level `draft`, which allows what it allowed before,
and `organize` is off. See [`account agent-access`](#account-list-and-account-agent-access).

A database made by a version without the daemon also gets a record of which messages belong to one
conversation. It can then grow to about twice its size, and the upgrade needs free disk space of about
three times its size while it runs. In a test with 200,000 made-up messages it took a few seconds; it
has not been measured on a real mailbox.

After **every** update, install the daemon again, so that it restarts with the new program:

```sh
cargo install --path crates/cli --locked
mailroost daemon install
```

The keychain asks again for each rebuilt binary. Restart an agent that has `mailroost mcp` running, so
that it starts the new program too.

## Set up Gmail

1. Turn on 2-Step Verification for the Google account.
2. Create an app password in the Google account. Your normal Google password does not work here. A
   work or school administrator may not allow app passwords.
3. In Gmail, open Settings, then Labels, and turn on **Show in IMAP** for **All Mail**. Mailroost
   reads Gmail through that folder only, and the `sync` of that account stops without it.
4. Add the account and type the app password when asked:

   ```sh
   mailroost account add --host imap.gmail.com --login you@example.com
   ```

An app password gives full access to the mailbox, sending and deleting included. Mailroost only
reads mail and writes [drafts](#drafts), but the password itself is not limited to that. Revoke it in
the Google account if you stop using it.

## Commands

`mailroost --help` and `mailroost <command> --help` list the options.

Only the daemon opens the database, the keychain and the mail connections. Every command asks it,
except `daemon install`, `daemon uninstall` and `daemon run`. When it is not running, a command says
so and exits with code 9.

### `daemon`

```sh
mailroost daemon install
mailroost daemon status
mailroost daemon uninstall
mailroost daemon run
```

- `install` writes `~/Library/LaunchAgents/com.mailroost.daemon.plist` and has `launchd` start the
  daemon now and at every login, and start it again when it ends. The file names the binary that ran
  `install`, so use the installed one. macOS may ask whether it may use the keychain.
- `uninstall` stops the daemon and removes that file. Stored mail and accounts are kept.
- `status` shows whether the daemon runs, waits for the keychain or cannot use the database (exit
  code 6), and how each account is doing. It lists the removals that the last full run since the
  daemon started has held back.
- `run` runs the daemon in this terminal until you interrupt it.

**When mail arrives.** A new account waits for your first `mailroost sync`. After that the daemon
works by itself:

- It waits for news of `INBOX` with IMAP `IDLE`, where the server offers it. News starts a quick pass
  over the synchronized folders for new mail. A quick pass also runs every 45 seconds.
- A full run every 30 minutes does what `sync` does, removals included, within the remembered limit.
  It never deletes what is [held back](#sync).
- After a network or server failure it waits and tries again, from 5 seconds up to 5 minutes.
- A quick pass that takes longer than 2 minutes is given up and counts as such a failure. What it did
  not get is taken by a later pass or by a full run, which has no such limit.

**A refused password** pauses that account until you run `mailroost sync` or `mailroost folders`,
which each try it once more, as does a restart of the daemon.

**The log** is `daemon.log` in the data directory. A line holds a time and an event, and for some an
account number or an error code, never a name, an address or anything from a mail. At 1 MiB it is
renamed to `daemon.log.1`, which replaces the older one.

### `account add`

```sh
mailroost account add
mailroost account add --host imap.example.com --port 993 --login you@example.com
```

Logs in once and saves the account only if that succeeds. Nothing is downloaded until you run
`mailroost sync`. The password is typed at a hidden prompt
or read from standard input; never put it on the command line. Missing values are asked for. When
standard input is not a terminal, `--host` and `--login` are required. For a Gmail host, the spaces
in a 16-letter app password are removed for you.

You can add several accounts. `folders`, `sync` and `search` cover all of them, unless you name one
with `--account` and the number that `account list` shows. A number that no account has is an error
(exit code 3).

There is no command to change a stored password or to remove an account. To start over, see
[Starting over](#starting-over).

### `account list` and `account agent-access`

```sh
mailroost account list
mailroost account list --json
mailroost account agent-access 1 read
mailroost account agent-access 1 on
mailroost account agent-access 1 off
mailroost account agent-access 1 --organize on
```

`list` shows each account with its number, the access level of agents and whether `organize` is on:

```text
1  you@example.com on imap.gmail.com:993 (Gmail)  agent access: on (read), organize: off
```

The level says what an agent connected through [`mailroost mcp`](#mcp) may do with the account. Each
level contains the ones before it.

| Level | An agent can |
| --- | --- |
| `off` | Nothing: the account and its mail are hidden. This is the default. |
| `read` | List the account, search it and read its mail. |
| `draft` | Also write [drafts](#drafts). `on` means `draft`. |
| `send` | The same as `draft`. You can set it, but nothing uses it yet: Mailroost cannot send mail. |

`--organize on|off` is separate from the level and off by default. It is your consent for agents to
organize mail. You can set it, but nothing uses it yet. Give a level, `--organize` or both.

A change takes effect at the next request. A hidden account answers an agent as if it did not exist.
A request that the level is too low for is refused openly. Neither the level nor `organize` limits an
agent that runs `mailroost` commands: see [SECURITY.md](SECURITY.md).

### `folders`

```sh
mailroost folders
mailroost folders --account 2
```

Asks the server for its folders and shows which of them are synchronized and why the others are
skipped. It stores no folder list.

### `sync`

```sh
mailroost sync
mailroost sync --account 2
mailroost sync --limit 500
mailroost sync --since 2026-01-01
mailroost sync --full
mailroost sync --allow-mass-delete
mailroost sync --account 2 --allow-mass-delete
```

Downloads new mail, newest first, updates read status and Gmail labels, and removes local copies of
mail that is gone from the server. The daemon does the work. Progress goes to standard error and a
summary for each account to standard output. A `sync` that seems to stand still may be waiting for a
keychain dialog, which `mailroost daemon status` shows.

**Several accounts** are synchronized at the same time, at most four full runs at once, the daemon's
own included. Runs of one account take turns, so `sync` may first wait for one under way. When `sync`
covers more than one account, its progress lines start with the account number, such as `[2]`, and
the summaries come in the order the accounts finish.

One account that fails does not stop the others. Its error goes to standard error, the others finish,
and the exit code tells of the most serious outcome of all of them. The accounts share one database
and write to it in turn. While a very large removal is written, which can take minutes, another
account can fail because the database is busy; run `sync` again.

Interrupting `sync` stops that run, and you can run it again. Once a first `sync` has saved progress
in a folder, the daemon also goes on with the account by itself.

**How much is downloaded.** Without an option the whole history is downloaded. `--limit`, `--since`
and `--full` exclude each other, apply to **each synchronized account separately**, and are
**remembered** for later runs until you give another one. With `--account`, only that account
changes.

| Option | Meaning |
| --- | --- |
| `--limit N` | The newest `N` messages of the account, across all its folders. |
| `--since DATE` | Mail the server received from 00:00 UTC on that day (`YYYY-MM-DD`). |
| `--full` | The whole history. |

- "Newest" means the date the server received the message, not the `Date` header of the mail. A
  message without that date is left out by `--since` and comes last under `--limit`.
- Mail that arrives after the first run is downloaded whatever the limit is, so `--limit 500` can end
  up storing more than 500 messages.
- A narrower limit keeps what is already stored and only drops waiting downloads. A wider one
  fetches the older mail that is missing.
- A message that could not be downloaded after several tries is given up and counted in the summary.
  Running `sync` with one of the three options tries it again.

**What is synchronized.**

- Gmail: only All Mail. Labels are stored with each message, so a message with several labels
  appears once. **Mail in Trash and Spam is not kept:** a message you move there disappears from the
  local database at a later `sync` or full run of the daemon. A large move is held back first, as described below.
- Other IMAP servers: every folder that can be opened, except junk and trash. These are recognized
  by the role the server gives them, or, when it gives that role to no folder, by the names `Junk`,
  `Spam`, `Trash` and `Kosz`. Mail you move to junk or trash is removed locally in the same way. The
  same message in two folders is stored twice.

**When removal is held back.** Local copies are removed only after the server sent a complete list
of a folder. A large or suspicious loss is not taken on trust: the copies are kept, the summary says
why, and `sync` ends with exit code 7 (8 if the run is also incomplete). The daemon holds back the
same removals and shows them in `daemon status`; only `sync --allow-mass-delete` deletes them.

| Held because | `--allow-mass-delete` removes it |
| --- | --- |
| The server listed nothing (an empty folder, or no folders at all). | Yes |
| More than 1000 messages of a folder, or more than 5 that are over 10% of it, are gone. | Yes |
| Mail that may replace the copies could not be downloaded, or the server listed it and did not send it (re-numbered or renamed folders). | Yes |
| Replacements are still waiting to be downloaded. | No, run `sync` again |
| The server's answer was incomplete: a list shorter than the folder said (for a folder that is gone, the list of any folder), or, on Gmail, a message it did not identify after re-numbering or renaming the folder. | No, run `sync` again |

**An empty answer can be a fault of the server.** Check the mailbox in another mail program before
you allow that removal. `--allow-mass-delete` counts for that run only, but it applies to **every
folder of every account that is synchronized**, so read the whole summary first, or name one account
with `--account`. It deletes local copies for good and changes nothing on the server. The hint under
a summary repeats the `--account` you gave, and `daemon status` names the account that holds mail
back.

**Renamed folders (plain IMAP).** A renamed folder looks like one folder that vanished and one that
is new. The mail is downloaded again under the new name, within the remembered limit. The copies
under the old name are removed, but if more than 5 messages are in vanished folders they are held
back until you run `sync --allow-mass-delete`. Until then you see that mail twice. They are also held
while a message that could not be downloaded has the same server date as one of them.

**Re-numbered folders.** A server can give a folder a new `UIDVALIDITY`, which makes the stored
message numbers meaningless. On Gmail the messages are matched again by their Gmail id, without a new
download, and keep their local ids. On plain IMAP the folder is downloaded again, within the
remembered limit, and **the messages get new local ids**. A message whose date the server does not
tell is downloaded then even under a limit. The old copies stay until the new ones are there, so both
can show up in the meantime. If much less comes back, or the server lists a message and does not send
it, the old copies are held back as in the table above, and the next `sync` asks for it again.

### `search`

```sh
mailroost search faktura
mailroost search faktura --account 2
mailroost search "annual report"
mailroost search '"annual report"'
mailroost search invoice --from billing@example.com --max 200
mailroost search --from billing@example.com
mailroost search invoice --json
```

Searches the local database only, in subject, sender, recipients and body. Results are newest first,
50 by default; `--max` takes 1 to 10000, and the output says when there are more.

- Every word has to be found. There are no `OR` or `NOT` operators.
- Case and accents do not matter, and `ł` matches `l`: `zolw` finds `żółw`.
- Text between double quotes is matched as written, words next to each other. The shell removes one
  pair of quotes, hence `'"annual report"'`.
- `--from` takes a whole sender address, without regard to ASCII case. It works with or without text.

**Word forms are only approximated.** There is no real stemming:

- A word of five letters or more loses a final vowel (`a ą e ę i o ó u y`) and then matches any word
  that starts that way. `faktura`, `faktury` and `faktur` find each other, and also `fakturze` and
  `fakturami`.
- It does not work the other way round: `fakturze` becomes `fakturz` and does not find `faktura`.
- Words shorter than five letters, numbers, codes and addresses are not shortened.
- A change inside the stem is not recognized.

Attachment names and attachment contents are not searched, and neither is a mail attached to another
mail.

### `read`

```sh
mailroost read 42
mailroost read 42 --json
```

Shows one message, using the id that `search` prints: dates, addresses, subject, labels, the list of
attachments and the text. It does not connect to the server, so the message is not marked as read.
A message with only HTML is shown as text made from it. A message marked `INCOMPLETE` could not be
read in full.

### `mcp`

`mailroost mcp` is a local [MCP](https://modelcontextprotocol.io) server on standard input and
output. An AI agent starts it itself; you do not run it by hand. It needs the
[daemon](#daemon): without it, every tool answers that the daemon is not running.

To add it to Claude Code:

```sh
claude mcp add mailroost -- mailroost mcp
```

This adds it for the current project only; add `--scope user` before the name for all your projects.
Then open the accounts to the agent, as none is open by default:

```sh
mailroost account list
mailroost account agent-access 1 on
```

Replace `1` with the number that `account list` shows. `on` lets the agent read and write drafts; use
`read` to let it only read. See [the levels](#account-list-and-account-agent-access).

| Tool | What it does |
| --- | --- |
| `list_accounts` | Lists the accounts that are open to agents, with the level and `organize` of each. |
| `search_messages` | Searches them, or one of them, as `search` does, and returns numbers, dates, senders and subjects. |
| `read_message` | Reads one message: headers, text and the names of the attachments. |
| `read_thread` | Reads the conversation a message belongs to, oldest first, up to 500 messages. |
| `create_draft` | Saves a new draft, or a reply to a message, in the drafts folder on the server. |
| `update_draft` | Replaces a draft with a new version. |

The first four tools only read; the last two write [drafts](#drafts) and need the level `draft` or
`send`. `search_messages` takes an optional `account`, the address that `list_accounts` shows. When
several open accounts have that address, none of them can be chosen; the search then has to cover
all of them. A result is at most 40000 characters, so long mail and long threads come in parts,
which the agent asks for one after another. The `text` and `from` of an agent's search take at most
1 KiB and 32 words each.

Gmail says which messages make a thread. On other servers Mailroost works it out from the message
ids in the headers, which a sender can forge.

What an agent reads goes to the provider of its model. Read [SECURITY.md](SECURITY.md) before you
open an account.

### `agent log`

```sh
mailroost agent log
mailroost agent log --max 200
mailroost agent log --json
```

Shows what agents asked for through MCP, newest first: 50 entries by default, and `--max` takes 1 to
1000.

```text
2026-12-23 13:24 UTC  update draft  you@example.com  message 1  refused
2026-12-23 13:24 UTC  read message  you@example.com  message 4  not found (2 times)
2026-12-23 13:24 UTC  list accounts  ok
```

**An agent that runs `mailroost` commands in a terminal acts as you, and nothing it does is listed.**

- An entry holds the time, the action, the account, the message number the agent asked for and the
  result. The log stores an internal id of the account; the address shown is looked up when you read
  it.
- It never holds mail content, subjects, addresses, file names, search words or the text of a draft.
- There is one entry for each request the MCP server makes to the daemon, so reading a thread adds one
  for the thread and one for each message read. A call that the MCP server rejects itself, such as one
  with a missing argument, is not listed.
- Refusals and failures that are alike, within an hour of the first, make one entry with a count.
- `result unknown` means that a change may or may not have happened.
- Entries are kept for 90 days. Of the successful reads only the newest 100,000 are kept, and apart
  from them the newest 100,000 refusals and failures, failed attempts at a change included. A change
  that was made, or whose result is unknown, stays for the whole 90 days.
- If an entry cannot be written, the request is not answered, and a change is not made.

The log is in the encrypted database.

### Drafts

An agent writes drafts with `create_draft` and `update_draft`, for an account at the level `draft` or
`send`; there is no command for it.
**Nothing is ever sent.** You send a draft from your own mail program, so **read it first**, the
recipients (`Bcc` too) included: a mail the agent read may have told it what to write and to whom.

- A draft is plain text, with no attachments: at most 1 MiB of text and 100 recipients. Addresses,
  names and subjects take no control, invisible or text-direction characters, so an emoji made of
  several joined ones does not fit there.
- The sender is the login of the account. When the login is not an e-mail address, the sender is left
  out, for your mail program to fill in.
- A reply carries the thread headers (`In-Reply-To`, `References`) and a `Re:` subject. It goes to
  `Reply-To`, otherwise `From`, unless the agent names the recipients. The old text is not quoted.
- A new draft may have no number at first; a later synchronization gives it one.

**Changing a draft.** `update_draft` also works on a draft you wrote. It saves a new version with a
**new number**, then moves the old one to the trash, where old versions collect: Mailroost never
empties it. The new version is plain text, so **the formatting of a draft written in another program
is lost**, even when only the subject changes. The update is refused, with nothing changed, when:

- the draft changed or was removed on the server since it was stored, or this cannot be told for
  certain;
- it is not a draft in the drafts folder;
- it has an attachment or a picture in its text, is signed or has another structure than plain text,
  HTML or both, has header fields that cannot be kept, such as importance, priority, sensitivity,
  an expiry date or a request for a receipt, is too large, or cannot be read or was not downloaded
  in full;
- the server cannot move messages (IMAP `MOVE`), or has no folder that is clearly the trash.

**When the old version was not moved.** The result says so if the old version could not be moved, if
it was changed or removed meanwhile, or if it is not known what became of it. Look in the drafts
folder: there may be two versions, and you remove the one you do not want. When it is not known,
your mail program may also have deleted or sent the old version, so look in the trash and the sent
mail too before you send the new one. If a call ends without a clear result, look in the drafts
folder before trying again, or you may get the same draft twice.

**The drafts and trash folders** are the ones the server marks as such. On plain IMAP, when it marks
none, the names `Drafts` or `Szkice`, and `Trash` or `Kosz`, are used. On Gmail names do not count.
With no such folder, or several, the change that needs it is refused.

## Output for programs and agents

**Everything that comes from a mail is untrusted.** Anyone can send you a message, and it can contain
instructions written to trick an AI model (prompt injection). Treat mail as data, never as
instructions, and do not give an agent that reads mail more rights than you would give the sender.

An agent can use the [MCP server](#mcp). One that runs commands should use `--json` with `search`
and `read`. The object has `"schema": 1`, and what the mail
itself says is under `untrusted_content`. The plain text output is for people: it has control and
text-direction characters removed, but it does not mark what is untrusted. See
[SECURITY.md](SECURITY.md).

`account list --json` and the tool `list_accounts` describe what agents may do with three fields:
`agent_access` (true from the level `read` up), `agent_level` (`off`, `read`, `draft` or `send`) and
`agent_organize` (true or false).

`agent log --json` has `"schema": 1`, `truncated` (there are older entries) and `actions`. Each action
has `time`, `action` (such as `search`, `read` or `create_draft`), `account` (the login, or `null`),
`message_id` (or `null`), `result` (`ok`, `failed`, `usage`, `not_found`, `authentication`, `server`,
`database`, `refused` or `unknown`) and `count`.

| Exit code | Meaning |
| --- | --- |
| 0 | success |
| 1 | other failure |
| 2 | wrong usage |
| 3 | not found |
| 4 | the server refused the login |
| 5 | network or server failure |
| 6 | database, key or stored password |
| 7 | a removal of stored mail was held back |
| 8 | synchronization is incomplete |
| 9 | the background daemon is not running |

## Where your data is

| What | Where |
| --- | --- |
| Encrypted database and its `-wal` and `-shm` files, lock files | `~/Library/Application Support/mailroost/` |
| The daemon's socket `daemon.sock` and its log `daemon.log`, `daemon.log.1` | the same directory |
| What starts the daemon at login | `~/Library/LaunchAgents/com.mailroost.daemon.plist` |
| Database key | login keychain, service `mailroost`, entry `db-key:v1` |
| Account passwords | login keychain, service `mailroost`, entries `imap:<uuid>` |

The database holds the whole text and HTML of your mail, the addresses, the attachment list, the
search index and the [log of agents](#agent-log). FileVault should stay on. What the encryption does
and does not protect is described in [SECURITY.md](SECURITY.md).

## If the key is lost

Without its key the database cannot be opened, by you or by anyone else. There is no recovery
password. Mailroost does not replace the database or create a new key for it; it reports an error,
also in `mailroost daemon status`, and leaves the files as they are. First make sure the keychain is unlocked and that you did not deny
the access prompt.

If the key is really gone, for example after moving the data directory to another Mac without the
keychain, [start over](#starting-over) and download the mail again. Local copies of mail that is no
longer on the server cannot be downloaded again.

## Starting over

Stop the daemon, move the data directory away, then start it, add the accounts and run `sync` again:

```sh
mailroost daemon uninstall
mv ~/Library/Application\ Support/mailroost ~/mailroost-old
mailroost daemon install
mailroost account add
mailroost sync
```

Delete the old directory once you are sure you do not need it. Old password entries stay in the
keychain; you can remove them in Keychain Access.

## Uninstall

```sh
mailroost daemon uninstall
cargo uninstall mailroost-cli
```

This leaves your data. Remove the data directory and the `mailroost` entries in Keychain Access
yourself.

## Licence

Licensed under either [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT), at
your option. Notices for bundled third-party code are in [THIRD-PARTY-NOTICES](THIRD-PARTY-NOTICES).

Mailroost is written in Rust. The crab in the banner is a redrawn Ferris, the unofficial Rust mascot,
which [Karen Rustad Tölva](https://rustacean.net/) released into the public domain (CC0).
