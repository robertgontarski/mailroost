-- why: there is no down script. A released database only moves forward, so a mistake here is fixed
-- why: by a new migration; an earlier version refuses a newer schema, whatever it holds.

-- why: the parent key of the foreign key below, which ties the account of a reference to the
-- why: account of its message
CREATE UNIQUE INDEX idx_message_id_account ON message (id, account_id);

CREATE TABLE message_reference (
    message_id INTEGER NOT NULL,
    account_id INTEGER NOT NULL,
    -- why: the same limit as in db/references.rs, so a value taken from a mail cannot trip it
    identifier TEXT    NOT NULL CHECK (length(CAST(identifier AS BLOB)) BETWEEN 1 AND 998),
    PRIMARY KEY (message_id, identifier),
    FOREIGN KEY (message_id, account_id) REFERENCES message (id, account_id) ON DELETE CASCADE
) STRICT, WITHOUT ROWID;

CREATE INDEX idx_message_reference_account_identifier
    ON message_reference (account_id, identifier);

-- why: partial, so that mail outside Gmail, which has no thread number, costs nothing
CREATE INDEX idx_message_account_gm_thrid
    ON message (account_id, gm_thrid) WHERE gm_thrid IS NOT NULL;
