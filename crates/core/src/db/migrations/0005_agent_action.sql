-- why: there is no down script. A released database only moves forward, so a mistake here is fixed
-- why: by a new migration; dropping the table would lose the record of what agents did.

-- why: every column is a number or an account uuid, so no mail content has a place to go. The codes
-- why: have no CHECK: SQLite cannot widen one without rebuilding the table, so Rust owns the list
CREATE TABLE agent_action (
    -- why: the result is written by id after the action ran, so an id is never given out twice
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    -- why: Unix seconds in UTC
    happened_at   INTEGER NOT NULL,
    action        INTEGER NOT NULL,
    -- why: says whether the action changes something, so the index of reads needs no list of codes
    is_change     INTEGER NOT NULL CHECK (is_change IN (0, 1)),
    -- why: no foreign key and no row number: an entry outlives its account, and SQLite can give a
    -- why: freed number to a new one. GLOB stops at a NUL byte, hence the check of the byte length
    account_uuid  TEXT    CHECK (
                      length(CAST(account_uuid AS BLOB)) = 36
                      AND account_uuid GLOB
                          '[0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f]-[0-9a-f][0-9a-f][0-9a-f][0-9a-f]-[0-9a-f][0-9a-f][0-9a-f][0-9a-f]-[0-9a-f][0-9a-f][0-9a-f][0-9a-f]-[0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f]'
                  ),
    -- why: as the agent asked for them, so a refused number that matches nothing is still recorded
    message_id    INTEGER,
    request_id    INTEGER,
    -- why: NULL until the outcome is known; 0 is success, any other code is a refusal or a failure
    result        INTEGER,
    repeat_count  INTEGER NOT NULL DEFAULT 1 CHECK (repeat_count >= 1)
) STRICT;

-- why: for the listing, newest first, and for dropping old entries
CREATE INDEX idx_agent_action_happened_at ON agent_action (happened_at);

-- why: successful reads have a cap of their own, and this holds exactly those
CREATE INDEX idx_agent_action_read
    ON agent_action (happened_at) WHERE is_change = 0 AND result = 0;

-- why: refusals and failures, of changes too, have a second cap, and this holds exactly those. An
-- why: entry with result 0 that is a change, or with no result yet, is under neither cap
-- why: SQLite reads `result` again for each entry it passes, so without it here the cap would
-- why: visit the table; `id` comes before it to keep the order of equal times
CREATE INDEX idx_agent_action_refusal_age
    ON agent_action (happened_at, id, result) WHERE result <> 0;

-- why: finds an equal refusal to count up without walking every entry of the last hour
CREATE INDEX idx_agent_action_refusal
    ON agent_action (action, account_uuid, message_id, request_id, result, happened_at)
    WHERE result <> 0;
