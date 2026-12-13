-- The AI features' storage. Times are Unix seconds (beans show them as milliseconds).

-- A tablet conversation (R§4 ConversationModel), kept until the tablet deletes it.
CREATE TABLE ai_conversation (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    doc_id TEXT NOT NULL DEFAULT '',
    engine TEXT NOT NULL DEFAULT '',
    model TEXT NOT NULL DEFAULT '',
    book_info TEXT NOT NULL DEFAULT '{}',
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
) STRICT;

-- One question or answer of a conversation (R§4 ConversationRecordModel); `seq` orders them,
-- `fields` holds the bean's other fields as a JSON object. `status`: 0 done, 5 interrupted.
CREATE TABLE ai_record (
    id TEXT PRIMARY KEY,
    conversation TEXT NOT NULL REFERENCES ai_conversation(id) ON DELETE CASCADE,
    seq INTEGER NOT NULL,
    account TEXT NOT NULL CHECK (account IN ('user', 'ai')),
    content TEXT NOT NULL,
    status INTEGER NOT NULL DEFAULT 0,
    fields TEXT NOT NULL DEFAULT '{}',
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
) STRICT;

CREATE INDEX ai_record_conversation_seq ON ai_record (conversation, seq);

-- A background job (minutes, book summary, transcription); kept 7 days.
CREATE TABLE ai_job (
    id TEXT PRIMARY KEY,
    kind TEXT NOT NULL CHECK (kind IN ('minutes', 'bookparse', 'asr')),
    status TEXT NOT NULL CHECK (status IN ('waiting', 'running', 'done', 'failed')),
    input TEXT NOT NULL,
    result TEXT,
    error TEXT,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
) STRICT;

-- A file the tablet uploaded for the AI (`/compatible-mode/v1/files`), stored as
-- `<data_dir>/ai-files/<file>`; kept 7 days.
CREATE TABLE ai_file (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    size INTEGER NOT NULL,
    md5 TEXT NOT NULL,
    file TEXT NOT NULL,
    created_at INTEGER NOT NULL
) STRICT;

CREATE INDEX ai_file_md5 ON ai_file (md5);
