# Security

Mailroost is an early version (stage 1). It has had no independent security audit, and it has not
been run against a real Gmail account yet. There are no releases, so only the current `main` branch
is maintained.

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
  keychain entries, any program that can run it, including an AI agent with a shell, can search and
  read all your mail without a new prompt. It can also read what the commands print.
- **Someone who can unlock your login keychain**, for example with a backup that holds the keychain
  and the database and with your password.
- **Memory.** Keys, passwords and mail are in the process memory in clear form while it runs, and
  are not wiped afterwards. They can also reach swap.
- **Output you keep.** Terminal scrollback, redirected files and anything you paste elsewhere are not
  encrypted.
- **A compromised Mac or account.** Malware with your rights or administrator rights is out of scope.
- **The mail on the server.** Your provider still has it.
- **Deleted data elsewhere.** Mailroost asks SQLite to overwrite deleted content, but older copies can
  survive in backups, file system snapshots and on solid-state storage.
- **Size and times of the files**, which show that there is mail and roughly how much.

Keep FileVault on.

## Cloud models

A cloud AI model that reads mail through Mailroost sends it off your computer. Mailroost cannot
prevent this, and stage 1 has no per-account permission for agents.

## Access to the mail server

- The connection is TLS from the first byte and the certificate is always verified with the system's
  verifier. There is no switch that turns verification off, no STARTTLS and no unencrypted mode.
- Mailroost only logs in, reads capabilities, lists folders, opens them read-only (`EXAMINE`),
  searches and fetches with `BODY.PEEK`, and logs out. It does not change messages, flags, labels or
  folders.
- This is a property of the program, not of the password. A Gmail app password or an IMAP password
  also allows changes. Protect and revoke it accordingly.
- A failed or cut-off answer is not treated as a complete one. Local copies are removed only after a
  complete list from the server, and large removals wait for your consent.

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
