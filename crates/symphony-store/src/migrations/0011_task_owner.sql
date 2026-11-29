-- The principal that created a task through the task API, recorded when the HTTP API authenticated
-- the request and an authorizer identified it (the server's `Identity`). A table of its own keeps
-- the migration safe to re-run, like `run_costs` (SQLite has no `ADD COLUMN IF NOT EXISTS`). A task
-- created in single-user mode, or before this migration, has no row here and so no owner.
CREATE TABLE IF NOT EXISTS task_owner (
    task_id INTEGER PRIMARY KEY REFERENCES tasks (id) ON DELETE CASCADE,
    owner   TEXT    NOT NULL
) WITHOUT ROWID;
