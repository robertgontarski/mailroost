-- why: there is no down script. A released database only moves forward, so a mistake here is fixed
-- why: by a new migration; dropping the columns would lose the permissions chosen for each account.

-- why: 0 none, 1 read, 2 draft, 3 send, each containing the one before; the defaults keep a new
-- why: account closed to agents
ALTER TABLE account
    ADD COLUMN agent_level INTEGER NOT NULL DEFAULT 0 CHECK (agent_level BETWEEN 0 AND 3);
ALTER TABLE account
    ADD COLUMN agent_organize INTEGER NOT NULL DEFAULT 0 CHECK (agent_organize IN (0, 1));

-- why: agent_access = 1 allowed reading and drafts, which is level 2. The old column stays, because
-- why: a column is removed in a later release than the last code that used it
UPDATE account SET agent_level = 2 WHERE agent_access = 1;
