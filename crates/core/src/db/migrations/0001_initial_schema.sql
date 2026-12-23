-- why: there is no down script. Version 1 starts from an empty database, so undoing it means
-- why: deleting the file; after a release a mistake is fixed by a new migration, never by an edit here.

CREATE TABLE account (
    id               INTEGER PRIMARY KEY,
    uuid             TEXT    NOT NULL UNIQUE CHECK (length(uuid) = 36),
    kind             TEXT    NOT NULL CHECK (kind IN ('gmail', 'imap')),
    host             TEXT    NOT NULL COLLATE NOCASE CHECK (host <> ''),
    port             INTEGER NOT NULL CHECK (port BETWEEN 1 AND 65535),
    login            TEXT    NOT NULL CHECK (login <> ''),
    -- why: both NULL means full history; the CHECK below leaves no way to store both limits
    sync_limit_count INTEGER CHECK (sync_limit_count > 0),
    sync_limit_since TEXT    CHECK (sync_limit_since IS date(sync_limit_since)),
    CHECK (sync_limit_count IS NULL OR sync_limit_since IS NULL),
    -- why: stage 1 cannot remove an account, so adding the same one twice must fail
    UNIQUE (host, port, login)
) STRICT;

CREATE TABLE mailbox (
    id          INTEGER PRIMARY KEY,
    account_id  INTEGER NOT NULL REFERENCES account (id) ON DELETE CASCADE,
    name_raw    TEXT    NOT NULL,
    name        TEXT    NOT NULL,
    role        TEXT    CHECK (role IN (
                    'all', 'archive', 'drafts', 'flagged', 'important', 'inbox', 'junk', 'sent', 'trash'
                )),
    selectable  INTEGER NOT NULL DEFAULT 1 CHECK (selectable IN (0, 1)),
    uidvalidity INTEGER CHECK (uidvalidity BETWEEN 1 AND 4294967295),
    -- why: 0 is never a UID, so it stands for "nothing seen yet"
    highest_uid INTEGER NOT NULL DEFAULT 0 CHECK (highest_uid BETWEEN 0 AND 4294967295),
    -- why: RFC 7162 limits a mod-sequence to 63 bits, so it fits; a wrapped u64 would be negative
    modseq      INTEGER CHECK (modseq > 0),
    CHECK (uidvalidity IS NOT NULL OR (highest_uid = 0 AND modseq IS NULL)),
    UNIQUE (account_id, name_raw)
) STRICT;

CREATE TABLE message (
    -- why: users and agents keep this id, so it must never point at another mail after a delete
    id                INTEGER PRIMARY KEY AUTOINCREMENT,
    account_id        INTEGER NOT NULL REFERENCES account (id) ON DELETE CASCADE,
    -- why: these are unsigned 64-bit and SQLite integers are signed, so they are stored as
    -- why: 8 big-endian bytes (u64::to_be_bytes); an integer bound here is rejected
    gm_msgid          BLOB    CHECK (length(gm_msgid) = 8),
    gm_thrid          BLOB    CHECK (length(gm_thrid) = 8),
    message_id        TEXT,
    in_reply_to       TEXT,
    references_header TEXT,
    -- why: both dates are Unix seconds in UTC; a server or a sender can leave either out
    internal_date     INTEGER,
    sent_date         INTEGER,
    size              INTEGER NOT NULL CHECK (size >= 0),
    body_state        TEXT    NOT NULL CHECK (body_state IN ('complete', 'partial', 'not_downloaded')),
    CHECK (gm_thrid IS NULL OR gm_msgid IS NOT NULL),
    -- why: NULLs never collide, so plain IMAP rows are not restricted; Message-ID is never unique
    UNIQUE (account_id, gm_msgid)
) STRICT;

CREATE TABLE message_location (
    mailbox_id  INTEGER NOT NULL REFERENCES mailbox (id) ON DELETE CASCADE,
    uidvalidity INTEGER NOT NULL CHECK (uidvalidity BETWEEN 1 AND 4294967295),
    uid         INTEGER NOT NULL CHECK (uid BETWEEN 1 AND 4294967295),
    message_id  INTEGER NOT NULL REFERENCES message (id) ON DELETE CASCADE,
    seen        INTEGER NOT NULL DEFAULT 0 CHECK (seen IN (0, 1)),
    answered    INTEGER NOT NULL DEFAULT 0 CHECK (answered IN (0, 1)),
    flagged     INTEGER NOT NULL DEFAULT 0 CHECK (flagged IN (0, 1)),
    draft       INTEGER NOT NULL DEFAULT 0 CHECK (draft IN (0, 1)),
    deleted     INTEGER NOT NULL DEFAULT 0 CHECK (deleted IN (0, 1)),
    PRIMARY KEY (mailbox_id, uidvalidity, uid)
) STRICT, WITHOUT ROWID;

CREATE INDEX idx_message_location_message_id ON message_location (message_id);

CREATE TABLE message_label (
    message_id INTEGER NOT NULL REFERENCES message (id) ON DELETE CASCADE,
    label      TEXT    NOT NULL,
    PRIMARY KEY (message_id, label)
) STRICT, WITHOUT ROWID;

-- why: no CHECK on values copied from a mail, so a hostile header cannot make a batch fail
CREATE TABLE message_address (
    message_id INTEGER NOT NULL REFERENCES message (id) ON DELETE CASCADE,
    role       TEXT    NOT NULL CHECK (role IN ('from', 'sender', 'reply_to', 'to', 'cc', 'bcc')),
    position   INTEGER NOT NULL CHECK (position >= 0),
    name       TEXT,
    address    TEXT    NOT NULL COLLATE NOCASE,
    PRIMARY KEY (message_id, role, position)
) STRICT, WITHOUT ROWID;

CREATE TABLE message_text (
    message_id INTEGER PRIMARY KEY REFERENCES message (id) ON DELETE CASCADE,
    subject    TEXT    NOT NULL DEFAULT '',
    sender     TEXT    NOT NULL DEFAULT '',
    recipients TEXT    NOT NULL DEFAULT '',
    body       TEXT    NOT NULL DEFAULT ''
) STRICT;

CREATE TABLE message_html (
    message_id INTEGER PRIMARY KEY REFERENCES message (id) ON DELETE CASCADE,
    html       TEXT    NOT NULL
) STRICT;

CREATE TABLE attachment (
    message_id  INTEGER NOT NULL REFERENCES message (id) ON DELETE CASCADE,
    part_number TEXT    NOT NULL CHECK (part_number <> ''),
    name        TEXT,
    mime_type   TEXT    NOT NULL,
    size        INTEGER CHECK (size >= 0),
    PRIMARY KEY (message_id, part_number)
) STRICT, WITHOUT ROWID;

CREATE TABLE sync_queue (
    mailbox_id    INTEGER NOT NULL REFERENCES mailbox (id) ON DELETE CASCADE,
    uidvalidity   INTEGER NOT NULL CHECK (uidvalidity BETWEEN 1 AND 4294967295),
    uid           INTEGER NOT NULL CHECK (uid BETWEEN 1 AND 4294967295),
    internal_date INTEGER,
    state         TEXT    NOT NULL DEFAULT 'pending' CHECK (state IN ('pending', 'failed')),
    attempts      INTEGER NOT NULL DEFAULT 0 CHECK (attempts >= 0),
    -- why: a number, so that no server reply or mail content can ever be kept here
    error_code    INTEGER,
    PRIMARY KEY (mailbox_id, uidvalidity, uid)
) STRICT, WITHOUT ROWID;

-- why: descending order puts NULL dates last, which is the order the queue is taken in
CREATE INDEX idx_sync_queue_next
    ON sync_queue (mailbox_id, state, internal_date DESC, uid DESC);

-- why: SQLite does not fold the Polish l with stroke to l. These pairs are the only definition of
-- why: the folding; a search query must be folded with the values read from this view.
CREATE VIEW search_fold (lower_from, lower_to, upper_from, upper_to) AS
    VALUES ('ł', 'l', 'Ł', 'L');

CREATE VIEW message_text_folded AS
SELECT t.message_id AS message_id,
       replace(replace(t.subject,    f.lower_from, f.lower_to), f.upper_from, f.upper_to) AS subject,
       replace(replace(t.sender,     f.lower_from, f.lower_to), f.upper_from, f.upper_to) AS sender,
       replace(replace(t.recipients, f.lower_from, f.lower_to), f.upper_from, f.upper_to) AS recipients,
       replace(replace(t.body,       f.lower_from, f.lower_to), f.upper_from, f.upper_to) AS body
  FROM message_text AS t
 CROSS JOIN search_fold AS f;

-- why: no prefix index. It only serves prefixes of the listed lengths, and search prefixes are
-- why: word stems of any length from four letters up.
CREATE VIRTUAL TABLE message_fts USING fts5 (
    subject,
    sender,
    recipients,
    body,
    content = 'message_text_folded',
    content_rowid = 'message_id',
    tokenize = 'unicode61 remove_diacritics 2'
);

-- why: stored in the index itself, so deleted words do not stay behind on any later connection
INSERT INTO message_fts (message_fts, rank) VALUES ('secure-delete', 1);

-- why: every trigger reads the text through the view, so 'delete' gets exactly what was indexed.
-- why: that is also why the delete side runs BEFORE, while the view still shows the old row.
CREATE TRIGGER message_text_after_insert AFTER INSERT ON message_text BEGIN
    INSERT INTO message_fts (rowid, subject, sender, recipients, body)
    SELECT message_id, subject, sender, recipients, body
      FROM message_text_folded
     WHERE message_id = new.message_id;
END;

CREATE TRIGGER message_text_before_delete BEFORE DELETE ON message_text BEGIN
    INSERT INTO message_fts (message_fts, rowid, subject, sender, recipients, body)
    SELECT 'delete', message_id, subject, sender, recipients, body
      FROM message_text_folded
     WHERE message_id = old.message_id;
END;

CREATE TRIGGER message_text_before_update BEFORE UPDATE ON message_text BEGIN
    -- why: UPDATE OR IGNORE would skip such a row after its index entry was already removed
    SELECT RAISE(ABORT, 'message_text keeps its id and takes no NULL')
     WHERE new.message_id IS NOT old.message_id
        OR new.subject IS NULL
        OR new.sender IS NULL
        OR new.recipients IS NULL
        OR new.body IS NULL;
    INSERT INTO message_fts (message_fts, rowid, subject, sender, recipients, body)
    SELECT 'delete', message_id, subject, sender, recipients, body
      FROM message_text_folded
     WHERE message_id = old.message_id;
END;

CREATE TRIGGER message_text_after_update AFTER UPDATE ON message_text BEGIN
    INSERT INTO message_fts (rowid, subject, sender, recipients, body)
    SELECT message_id, subject, sender, recipients, body
      FROM message_text_folded
     WHERE message_id = new.message_id;
END;
