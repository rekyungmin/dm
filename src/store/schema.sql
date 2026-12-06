CREATE TABLE dm_mailboxes (
    id TEXT PRIMARY KEY NOT NULL,
    name TEXT NOT NULL,
    provider TEXT NOT NULL,
    cwd TEXT NOT NULL,
    project TEXT NOT NULL,
    cursor INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE dm_bindings (
    binding TEXT PRIMARY KEY NOT NULL,
    mailbox_id TEXT NOT NULL REFERENCES dm_mailboxes(id)
);
CREATE TABLE dm_aliases (
    alias TEXT NOT NULL,
    mailbox_id TEXT NOT NULL REFERENCES dm_mailboxes(id),
    PRIMARY KEY (alias, mailbox_id)
);
CREATE TABLE dm_routes (
    mailbox_id TEXT NOT NULL REFERENCES dm_mailboxes(id),
    kind TEXT NOT NULL,
    address TEXT NOT NULL,
    endpoint TEXT NOT NULL,
    fingerprint TEXT NOT NULL,
    missing_since INTEGER,
    checked_at INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (mailbox_id, kind)
);
CREATE TABLE dm_messages (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    id TEXT NOT NULL UNIQUE,
    conversation_id TEXT NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('ask','send','reply')),
    sender TEXT NOT NULL REFERENCES dm_mailboxes(id),
    recipient TEXT NOT NULL REFERENCES dm_mailboxes(id),
    selector TEXT NOT NULL,
    body TEXT NOT NULL,
    body_hash BLOB,
    request_id TEXT,
    reply_to TEXT UNIQUE REFERENCES dm_messages(id) DEFERRABLE INITIALLY DEFERRED,
    created_at INTEGER NOT NULL,
    completed_at INTEGER,
    delivery TEXT NOT NULL DEFAULT 'submitted',
    error TEXT NOT NULL DEFAULT '',
    notify_state TEXT NOT NULL DEFAULT 'pending',
    notify_at INTEGER,
    notify_error TEXT NOT NULL DEFAULT '',
    UNIQUE (sender, request_id)
);
CREATE INDEX dm_mailboxes_project ON dm_mailboxes(project);
CREATE INDEX dm_messages_inbox ON dm_messages(recipient, seq);
CREATE INDEX dm_messages_conversation ON dm_messages(conversation_id, seq);
