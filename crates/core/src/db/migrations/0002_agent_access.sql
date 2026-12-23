-- why: there is no down script. A released database only moves forward, so a mistake here is fixed
-- why: by a new migration; dropping the column would lose the choice made for each account.

-- why: the default closes existing and new accounts to agents until access is granted
ALTER TABLE account
    ADD COLUMN agent_access INTEGER NOT NULL DEFAULT 0 CHECK (agent_access IN (0, 1));
