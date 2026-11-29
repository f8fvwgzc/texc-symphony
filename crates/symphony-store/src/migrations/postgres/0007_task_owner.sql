-- Owner (creating principal) of a task, kept in its own table so the migration stays safe to
-- re-run (SQLite migration 0011). A task created in single-user mode, or before this migration,
-- has no row here and so no owner.
CREATE TABLE IF NOT EXISTS task_owner (
    task_id BIGINT PRIMARY KEY REFERENCES tasks (id) ON DELETE CASCADE,
    owner   TEXT   NOT NULL
);
