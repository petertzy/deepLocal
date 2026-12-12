use chrono::{DateTime, Utc};
use deeplocal_core::{
    ApiScope, ChatMessage, ChatRole, ChatSession, DocumentChunk, DownloadJob, GenerationParameters,
    IndexedDocumentChunk, LocalDocument, ModelDescriptor, PromptPreset, StoredApiToken,
};
use rusqlite::{Connection, OptionalExtension, params};
use std::path::Path;
use uuid::Uuid;

pub struct Storage {
    conn: Connection,
}

impl Storage {
    pub fn open(path: impl AsRef<Path>) -> anyhow::Result<Self> {
        let conn = Connection::open(path)?;
        let storage = Self { conn };
        storage.migrate()?;
        Ok(storage)
    }

    pub fn open_memory() -> anyhow::Result<Self> {
        let conn = Connection::open_in_memory()?;
        let storage = Self { conn };
        storage.migrate()?;
        Ok(storage)
    }

    fn migrate(&self) -> anyhow::Result<()> {
        self.conn.execute_batch(
            "
            create table if not exists models (
                id text primary key,
                descriptor_json text not null,
                updated_at text not null
            );
            create table if not exists chat_sessions (
                id text primary key,
                title text not null,
                model_id text,
                parameters_json text not null,
                created_at text not null,
                updated_at text not null
            );
            create table if not exists chat_messages (
                id text primary key,
                session_id text not null,
                role text not null,
                content text not null,
                metadata_json text not null,
                created_at text not null
            );
            create table if not exists prompt_presets (
                id text primary key,
                name text not null,
                system_prompt text,
                prompt_template text,
                created_at text not null,
                updated_at text not null
            );
            create table if not exists benchmarks (
                id text primary key,
                model_id text not null,
                backend text not null,
                hardware_fingerprint text not null,
                metrics_json text not null,
                created_at text not null
            );
            create table if not exists download_jobs (
                id text primary key,
                repo text not null,
                filename text not null,
                status text not null,
                downloaded_bytes integer not null,
                total_bytes integer,
                speed_bytes_per_sec real,
                eta_seconds integer,
                local_path text,
                error text,
                cancel_requested integer not null,
                created_at text not null,
                updated_at text not null
            );
            create table if not exists local_documents (
                id text primary key,
                name text not null,
                source_key text not null unique,
                content text,
                character_count integer not null,
                chunk_count integer not null,
                created_at text not null,
                updated_at text not null
            );
            create table if not exists document_chunks (
                id text primary key,
                document_id text not null,
                chunk_index integer not null,
                content text not null,
                embedding blob not null,
                foreign key(document_id) references local_documents(id) on delete cascade
            );
            create index if not exists idx_document_chunks_document_id
                on document_chunks(document_id, chunk_index);
            create table if not exists api_tokens (
                id text primary key,
                name text not null,
                token_hash text not null,
                scopes_json text not null,
                revoked integer not null,
                created_at text not null,
                last_used_at text,
                expires_at text
            );
            ",
        )?;
        let columns = self
            .conn
            .prepare("pragma table_info(prompt_presets)")?
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<Result<Vec<_>, _>>()?;
        if !columns.iter().any(|column| column == "built_in_key") {
            self.conn.execute(
                "alter table prompt_presets add column built_in_key text",
                [],
            )?;
        }
        let document_columns = self
            .conn
            .prepare("pragma table_info(local_documents)")?
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<Result<Vec<_>, _>>()?;
        if !document_columns.iter().any(|column| column == "content") {
            self.conn
                .execute("alter table local_documents add column content text", [])?;
        }
        // Seed the built-in preset only when absent; never overwrite user changes.
        let preset = PromptPreset::default_assistant();
        self.conn.execute(
            "insert or ignore into prompt_presets (id, name, system_prompt, prompt_template, created_at, updated_at, built_in_key)
             values (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                preset.id.to_string(),
                preset.name,
                preset.system_prompt,
                preset.prompt_template,
                preset.created_at.to_rfc3339(),
                preset.updated_at.to_rfc3339(),
                preset.built_in_key,
            ],
        )?;
        Ok(())
    }

    pub fn upsert_model(&self, model: &ModelDescriptor) -> anyhow::Result<()> {
        self.conn.execute(
            "insert into models (id, descriptor_json, updated_at) values (?1, ?2, ?3)
             on conflict(id) do update set descriptor_json = excluded.descriptor_json, updated_at = excluded.updated_at",
            params![model.id, serde_json::to_string(model)?, model.updated_at.to_rfc3339()],
        )?;
        Ok(())
    }

    pub fn list_models(&self) -> anyhow::Result<Vec<ModelDescriptor>> {
        let mut stmt = self
            .conn
            .prepare("select descriptor_json from models order by updated_at desc")?;
        let rows = stmt.query_map([], |row| {
            let json: String = row.get(0)?;
            Ok(json)
        })?;

        let mut models = Vec::new();
        for row in rows {
            models.push(serde_json::from_str(&row?)?);
        }
        Ok(models)
    }

    pub fn create_chat_session(
        &self,
        title: impl Into<String>,
        model_id: Option<String>,
    ) -> anyhow::Result<ChatSession> {
        let now = Utc::now();
        let session = ChatSession {
            id: Uuid::new_v4(),
            title: title.into(),
            model_id,
            messages: Vec::new(),
            created_at: now,
            updated_at: now,
        };
        self.conn.execute(
            "insert into chat_sessions (id, title, model_id, parameters_json, created_at, updated_at)
             values (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                session.id.to_string(),
                session.title,
                session.model_id,
                serde_json::to_string(&GenerationParameters::default())?,
                session.created_at.to_rfc3339(),
                session.updated_at.to_rfc3339(),
            ],
        )?;
        self.get_chat_session(session.id)
    }

    pub fn list_chat_sessions(&self) -> anyhow::Result<Vec<ChatSession>> {
        let mut stmt = self.conn.prepare(
            "select id, title, model_id, created_at, updated_at from chat_sessions order by updated_at desc",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(ChatSession {
                id: parse_uuid(row.get::<_, String>(0)?)?,
                title: row.get(1)?,
                model_id: row.get(2)?,
                messages: Vec::new(),
                created_at: parse_datetime(row.get::<_, String>(3)?)?,
                updated_at: parse_datetime(row.get::<_, String>(4)?)?,
            })
        })?;

        let mut sessions = Vec::new();
        for row in rows {
            let mut session = row?;
            session.messages = self.list_chat_messages(session.id)?;
            sessions.push(session);
        }
        Ok(sessions)
    }

    pub fn get_chat_session(&self, id: Uuid) -> anyhow::Result<ChatSession> {
        let mut stmt = self.conn.prepare(
            "select id, title, model_id, created_at, updated_at from chat_sessions where id = ?1",
        )?;
        let mut session = stmt.query_row(params![id.to_string()], |row| {
            Ok(ChatSession {
                id: parse_uuid(row.get::<_, String>(0)?)?,
                title: row.get(1)?,
                model_id: row.get(2)?,
                messages: Vec::new(),
                created_at: parse_datetime(row.get::<_, String>(3)?)?,
                updated_at: parse_datetime(row.get::<_, String>(4)?)?,
            })
        })?;
        session.messages = self.list_chat_messages(id)?;
        Ok(session)
    }

    pub fn rename_chat_session(&self, id: Uuid, title: impl Into<String>) -> anyhow::Result<()> {
        self.conn.execute(
            "update chat_sessions set title = ?1, updated_at = ?2 where id = ?3",
            params![title.into(), Utc::now().to_rfc3339(), id.to_string()],
        )?;
        Ok(())
    }

    pub fn update_chat_session_model(
        &self,
        id: Uuid,
        model_id: Option<String>,
    ) -> anyhow::Result<()> {
        self.conn.execute(
            "update chat_sessions set model_id = ?1, updated_at = ?2 where id = ?3",
            params![model_id, Utc::now().to_rfc3339(), id.to_string()],
        )?;
        Ok(())
    }

    pub fn delete_chat_session(&self, id: Uuid) -> anyhow::Result<()> {
        self.conn.execute(
            "delete from chat_messages where session_id = ?1",
            params![id.to_string()],
        )?;
        self.conn.execute(
            "delete from chat_sessions where id = ?1",
            params![id.to_string()],
        )?;
        Ok(())
    }

    pub fn upsert_prompt_preset(&self, preset: &PromptPreset) -> anyhow::Result<()> {
        self.conn.execute(
            "insert into prompt_presets (id, name, system_prompt, prompt_template, created_at, updated_at, built_in_key)
             values (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             on conflict(id) do update set name = excluded.name, system_prompt = excluded.system_prompt,
                prompt_template = excluded.prompt_template, updated_at = excluded.updated_at,
                built_in_key = excluded.built_in_key",
            params![
                preset.id.to_string(),
                preset.name,
                preset.system_prompt,
                preset.prompt_template,
                preset.created_at.to_rfc3339(),
                preset.updated_at.to_rfc3339(),
                preset.built_in_key,
            ],
        )?;
        Ok(())
    }

    pub fn list_prompt_presets(&self) -> anyhow::Result<Vec<PromptPreset>> {
        let mut stmt = self.conn.prepare(
            "select id, name, system_prompt, prompt_template, created_at, updated_at, built_in_key
             from prompt_presets order by name collate nocase, created_at",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(PromptPreset {
                id: parse_uuid(row.get::<_, String>(0)?)?,
                name: row.get(1)?,
                built_in_key: row.get(6)?,
                system_prompt: row.get(2)?,
                prompt_template: row.get(3)?,
                created_at: parse_datetime(row.get::<_, String>(4)?)?,
                updated_at: parse_datetime(row.get::<_, String>(5)?)?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn delete_prompt_preset(&self, id: Uuid) -> anyhow::Result<bool> {
        Ok(self.conn.execute(
            "delete from prompt_presets where id = ?1",
            params![id.to_string()],
        )? > 0)
    }

    pub fn append_chat_message(
        &self,
        session_id: Uuid,
        role: ChatRole,
        content: impl Into<String>,
    ) -> anyhow::Result<ChatMessage> {
        let message = ChatMessage::new(role, content);
        self.conn.execute(
            "insert into chat_messages (id, session_id, role, content, metadata_json, created_at)
             values (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                message.id.to_string(),
                session_id.to_string(),
                serde_json::to_string(&message.role)?,
                message.content,
                "{}",
                message.created_at.to_rfc3339(),
            ],
        )?;
        self.conn.execute(
            "update chat_sessions set updated_at = ?1 where id = ?2",
            params![Utc::now().to_rfc3339(), session_id.to_string()],
        )?;
        Ok(message)
    }

    fn list_chat_messages(&self, session_id: Uuid) -> anyhow::Result<Vec<ChatMessage>> {
        let mut stmt = self.conn.prepare(
            "select id, role, content, created_at from chat_messages where session_id = ?1 order by created_at asc",
        )?;
        let rows = stmt.query_map(params![session_id.to_string()], |row| {
            let role_json: String = row.get(1)?;
            Ok(ChatMessage {
                id: parse_uuid(row.get::<_, String>(0)?)?,
                role: serde_json::from_str(&role_json).unwrap_or(ChatRole::User),
                content: row.get(2)?,
                created_at: parse_datetime(row.get::<_, String>(3)?)?,
            })
        })?;

        let mut messages = Vec::new();
        for row in rows {
            messages.push(row?);
        }
        Ok(messages)
    }

    pub fn replace_document(
        &self,
        document: &LocalDocument,
        chunks: &[DocumentChunk],
        original_content: Option<&str>,
    ) -> anyhow::Result<()> {
        let transaction = self.conn.unchecked_transaction()?;
        transaction.execute(
            "delete from document_chunks where document_id in (select id from local_documents where source_key = ?1)",
            params![document.source_key],
        )?;
        transaction.execute(
            "delete from local_documents where source_key = ?1",
            params![document.source_key],
        )?;
        transaction.execute(
            "insert into local_documents (
                id, name, source_key, content, character_count, chunk_count, created_at, updated_at
             ) values (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                document.id.to_string(),
                document.name,
                document.source_key,
                original_content,
                document.character_count,
                document.chunk_count,
                document.created_at.to_rfc3339(),
                document.updated_at.to_rfc3339(),
            ],
        )?;

        for chunk in chunks {
            transaction.execute(
                "insert into document_chunks (id, document_id, chunk_index, content, embedding)
                 values (?1, ?2, ?3, ?4, ?5)",
                params![
                    chunk.id.to_string(),
                    chunk.document_id.to_string(),
                    chunk.chunk_index,
                    chunk.content,
                    encode_embedding(&chunk.embedding),
                ],
            )?;
        }
        transaction.commit()?;
        Ok(())
    }

    pub fn list_documents(&self) -> anyhow::Result<Vec<LocalDocument>> {
        let mut statement = self.conn.prepare(
            "select id, name, source_key, character_count, chunk_count, created_at, updated_at
             from local_documents order by updated_at desc",
        )?;
        let rows = statement.query_map([], |row| {
            Ok(LocalDocument {
                id: parse_uuid(row.get::<_, String>(0)?)?,
                name: row.get(1)?,
                source_key: row.get(2)?,
                character_count: row.get(3)?,
                chunk_count: row.get(4)?,
                created_at: parse_datetime(row.get::<_, String>(5)?)?,
                updated_at: parse_datetime(row.get::<_, String>(6)?)?,
            })
        })?;

        let mut documents = Vec::new();
        for row in rows {
            documents.push(row?);
        }
        Ok(documents)
    }

    pub fn delete_document(&self, id: Uuid) -> anyhow::Result<bool> {
        self.conn.execute(
            "delete from document_chunks where document_id = ?1",
            params![id.to_string()],
        )?;
        Ok(self.conn.execute(
            "delete from local_documents where id = ?1",
            params![id.to_string()],
        )? > 0)
    }

    /// Returns the indexed text for one document without changing the index.
    pub fn get_document_content(&self, id: Uuid) -> anyhow::Result<Option<(String, String)>> {
        let name = self
            .conn
            .query_row(
                "select name, content from local_documents where id = ?1",
                params![id.to_string()],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
            )
            .optional()?;

        let Some((name, original_content)) = name else {
            return Ok(None);
        };
        if let Some(content) = original_content {
            return Ok(Some((name, content)));
        }

        let mut statement = self.conn.prepare(
            "select content from document_chunks
             where document_id = ?1
             order by chunk_index asc",
        )?;
        let rows = statement.query_map(params![id.to_string()], |row| row.get::<_, String>(0))?;

        let mut content = String::new();
        for row in rows {
            content.push_str(&row?);
        }

        Ok(Some((name, content)))
    }
    pub fn list_indexed_document_chunks(&self) -> anyhow::Result<Vec<IndexedDocumentChunk>> {
        let mut statement = self.conn.prepare(
            "select chunks.id, chunks.document_id, documents.name, chunks.chunk_index, chunks.content, chunks.embedding
             from document_chunks chunks
             join local_documents documents on documents.id = chunks.document_id
             order by documents.updated_at desc, chunks.chunk_index asc",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, u32>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, Vec<u8>>(5)?,
            ))
        })?;

        let mut chunks = Vec::new();
        for row in rows {
            let (id, document_id, document_name, chunk_index, content, embedding) = row?;
            chunks.push(IndexedDocumentChunk {
                id: parse_uuid(id)?,
                document_id: parse_uuid(document_id)?,
                document_name,
                chunk_index,
                content,
                embedding: decode_embedding(&embedding)?,
            });
        }
        Ok(chunks)
    }

    pub fn upsert_download_job(&self, job: &DownloadJob) -> anyhow::Result<()> {
        self.conn.execute(
            "insert into download_jobs (
                id, repo, filename, status, downloaded_bytes, total_bytes, speed_bytes_per_sec,
                eta_seconds, local_path, error, cancel_requested, created_at, updated_at
             ) values (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
             on conflict(id) do update set
                repo = excluded.repo,
                filename = excluded.filename,
                status = excluded.status,
                downloaded_bytes = excluded.downloaded_bytes,
                total_bytes = excluded.total_bytes,
                speed_bytes_per_sec = excluded.speed_bytes_per_sec,
                eta_seconds = excluded.eta_seconds,
                local_path = excluded.local_path,
                error = excluded.error,
                cancel_requested = excluded.cancel_requested,
                updated_at = excluded.updated_at",
            params![
                job.id,
                job.repo,
                job.filename,
                job.status,
                job.downloaded_bytes,
                job.total_bytes,
                job.speed_bytes_per_sec,
                job.eta_seconds,
                job.local_path,
                job.error,
                job.cancel_requested,
                job.created_at.to_rfc3339(),
                job.updated_at.to_rfc3339(),
            ],
        )?;
        Ok(())
    }

    pub fn list_recent_download_jobs(&self, limit: usize) -> anyhow::Result<Vec<DownloadJob>> {
        let mut stmt = self.conn.prepare(
            "select id, repo, filename, status, downloaded_bytes, total_bytes, speed_bytes_per_sec,
                    eta_seconds, local_path, error, cancel_requested, created_at, updated_at
             from download_jobs order by updated_at desc limit ?1",
        )?;
        let rows = stmt.query_map(params![limit], |row| {
            Ok(DownloadJob {
                id: row.get(0)?,
                repo: row.get(1)?,
                filename: row.get(2)?,
                status: row.get(3)?,
                downloaded_bytes: row.get(4)?,
                total_bytes: row.get(5)?,
                speed_bytes_per_sec: row.get(6)?,
                eta_seconds: row.get(7)?,
                local_path: row.get(8)?,
                error: row.get(9)?,
                cancel_requested: row.get::<_, bool>(10)?,
                created_at: parse_datetime(row.get::<_, String>(11)?)?,
                updated_at: parse_datetime(row.get::<_, String>(12)?)?,
            })
        })?;

        let mut jobs = Vec::new();
        for row in rows {
            jobs.push(row?);
        }
        Ok(jobs)
    }

    pub fn delete_download_jobs_by_statuses(&self, statuses: &[&str]) -> anyhow::Result<usize> {
        let mut deleted = 0;
        for status in statuses {
            deleted += self.conn.execute(
                "delete from download_jobs where status = ?1",
                params![status],
            )?;
        }
        Ok(deleted)
    }

    pub fn delete_download_job(&self, id: &str) -> anyhow::Result<usize> {
        Ok(self
            .conn
            .execute("delete from download_jobs where id = ?1", params![id])?)
    }

    /// Persist a token record. Only the SHA-256 hash of the secret is ever
    /// written; the plaintext secret is not accepted by this API.
    pub fn upsert_api_token(&self, token: &StoredApiToken) -> anyhow::Result<()> {
        self.conn.execute(
            "insert into api_tokens (
                id, name, token_hash, scopes_json, revoked, created_at, last_used_at, expires_at
             ) values (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             on conflict(id) do update set
                name = excluded.name,
                token_hash = excluded.token_hash,
                scopes_json = excluded.scopes_json,
                revoked = excluded.revoked,
                created_at = excluded.created_at,
                last_used_at = excluded.last_used_at,
                expires_at = excluded.expires_at",
            params![
                token.id.to_string(),
                token.name,
                token.token_hash,
                serde_json::to_string(&token.scopes)?,
                token.revoked as i64,
                token.created_at.to_rfc3339(),
                token.last_used_at.map(|value| value.to_rfc3339()),
                token.expires_at.map(|value| value.to_rfc3339()),
            ],
        )?;
        Ok(())
    }

    pub fn list_api_tokens(&self) -> anyhow::Result<Vec<StoredApiToken>> {
        let mut statement = self.conn.prepare(
            "select id, name, token_hash, scopes_json, revoked, created_at, last_used_at, expires_at
             from api_tokens order by created_at asc",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, Option<String>>(6)?,
                row.get::<_, Option<String>>(7)?,
            ))
        })?;
        let mut tokens = Vec::new();
        for row in rows {
            let (id, name, token_hash, scopes_json, revoked, created_at, last_used, expires) = row?;
            let scopes: Vec<ApiScope> = serde_json::from_str(&scopes_json).unwrap_or_default();
            tokens.push(StoredApiToken {
                id: parse_uuid(id)?,
                name,
                token_hash,
                scopes,
                revoked: revoked != 0,
                created_at: parse_datetime(created_at)?,
                last_used_at: match last_used {
                    Some(value) => Some(parse_datetime(value)?),
                    None => None,
                },
                expires_at: match expires {
                    Some(value) => Some(parse_datetime(value)?),
                    None => None,
                },
            });
        }
        Ok(tokens)
    }
}

fn parse_uuid(value: String) -> rusqlite::Result<Uuid> {
    Uuid::parse_str(&value).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            value.len(),
            rusqlite::types::Type::Text,
            Box::new(error),
        )
    })
}

fn parse_datetime(value: String) -> rusqlite::Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(&value)
        .map(|value| value.with_timezone(&Utc))
        .map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                value.len(),
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })
}

fn encode_embedding(embedding: &[f32]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(embedding.len() * std::mem::size_of::<f32>());
    for value in embedding {
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    bytes
}

fn decode_embedding(bytes: &[u8]) -> anyhow::Result<Vec<f32>> {
    if bytes.len() % std::mem::size_of::<f32>() != 0 {
        anyhow::bail!("stored document embedding has an invalid length");
    }
    Ok(bytes
        .chunks_exact(std::mem::size_of::<f32>())
        .map(|chunk| f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]))
        .collect())
}
