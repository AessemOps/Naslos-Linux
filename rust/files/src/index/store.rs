//! SQLite + FTS5 + sqlite-vec index store (FR-RAG-07/09/10/14/15/21).
//!
//! Every SQLite/sqlite-vec call lives behind [`VectorStore`] so the rest of the
//! broker only uses the trait. One database file holds a dataset's files,
//! chunks, keyword index and `vec0` vectors; it is always rebuildable from the
//! dataset files. `sqlite-vec` is pinned to the stable `0.1.9` crate.

use std::collections::HashSet;
use std::path::Path;
use std::sync::Once;

use rusqlite::{params, Connection, OptionalExtension};

use super::{DatasetIndexStatus, FileRecord, PendingChunk, SearchHit, StoreCounts, VectorRecord};

const SCHEMA_VERSION: &str = "1";

fn register_vec_extension() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| unsafe {
        type AutoExt = unsafe extern "C" fn(
            *mut rusqlite::ffi::sqlite3,
            *mut *mut std::os::raw::c_char,
            *const rusqlite::ffi::sqlite3_api_routines,
        ) -> i32;
        let init: AutoExt = std::mem::transmute(sqlite_vec::sqlite3_vec_init as *const ());
        rusqlite::ffi::sqlite3_auto_extension(Some(init));
    });
}

/// The storage abstraction for one dataset index. SQLite/vec0 types never leak
/// outside this module; a future backend can replace the implementation.
pub trait VectorStore: Send {
    fn signature(&mut self) -> Result<Option<String>, String>;
    fn set_signature(&mut self, signature: &str, dimension: u32) -> Result<(), String>;
    fn dimension(&mut self) -> Result<u32, String>;
    fn get_meta(&mut self, key: &str) -> Result<Option<String>, String>;
    fn set_meta(&mut self, key: &str, value: &str) -> Result<(), String>;
    fn file_by_path(&mut self, path: &str) -> Result<Option<FileRecord>, String>;
    fn list_files(&mut self) -> Result<Vec<FileRecord>, String>;
    fn upsert_file(&mut self, record: &FileRecord) -> Result<i64, String>;
    fn set_file_status(
        &mut self,
        path: &str,
        status: &str,
        reason: Option<&str>,
    ) -> Result<(), String>;
    fn remove_file(&mut self, path: &str) -> Result<bool, String>;
    /// Replace all chunks of one file with unembedded chunks (`embedded=0`).
    fn replace_chunks(
        &mut self,
        file_id: i64,
        path: &str,
        chunks: &[(String, u64)],
    ) -> Result<usize, String>;
    fn pending_chunks(&mut self, limit: usize) -> Result<Vec<PendingChunk>, String>;
    fn pending_count(&mut self) -> Result<u64, String>;
    fn apply_vectors(&mut self, vectors: &[VectorRecord]) -> Result<usize, String>;
    fn search_keyword(&mut self, query: &str, limit: usize) -> Result<Vec<SearchHit>, String>;
    fn search_vector(&mut self, vector: &[f32], limit: usize) -> Result<Vec<SearchHit>, String>;
    fn add_usage(&mut self, month: &str, tokens: u64) -> Result<u64, String>;
    fn usage(&mut self, month: &str) -> Result<u64, String>;
    fn counts(&mut self) -> Result<StoreCounts, String>;
    fn clear(&mut self) -> Result<(), String>;
    fn flush(&mut self) -> Result<(), String>;
}

/// The SQLite implementation backed by FTS5 and sqlite-vec `vec0`.
pub struct SqliteVectorStore {
    conn: Connection,
    dimension: u32,
}

impl SqliteVectorStore {
    /// Open (or create) the database at `path`. The schema is created here;
    /// the vector table is created once the signature/dimension is known.
    pub fn open(path: &Path, dimension: u32) -> Result<Self, String> {
        register_vec_extension();
        let conn = Connection::open(path).map_err(|e| format!("opening index database: {e}"))?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=FULL;
             PRAGMA foreign_keys=ON;
             PRAGMA busy_timeout=5000;
             CREATE TABLE IF NOT EXISTS meta(
                 key TEXT PRIMARY KEY,
                 value TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS files(
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 path TEXT NOT NULL UNIQUE,
                 inode INTEGER NOT NULL DEFAULT 0,
                 size INTEGER NOT NULL DEFAULT 0,
                 mtime INTEGER NOT NULL DEFAULT 0,
                 ctime INTEGER NOT NULL DEFAULT 0,
                 content_hash TEXT NOT NULL DEFAULT '',
                 kind TEXT NOT NULL DEFAULT 'name',
                 status TEXT NOT NULL DEFAULT 'name_only',
                 reason TEXT,
                 chunks INTEGER NOT NULL DEFAULT 0,
                 tokens INTEGER NOT NULL DEFAULT 0,
                 updated_at INTEGER NOT NULL DEFAULT 0
             );
             CREATE TABLE IF NOT EXISTS chunks(
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 file_id INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
                 seq INTEGER NOT NULL DEFAULT 0,
                 text TEXT NOT NULL,
                 tokens INTEGER NOT NULL DEFAULT 0,
                 embedded INTEGER NOT NULL DEFAULT 0
             );
             CREATE INDEX IF NOT EXISTS chunks_file_idx ON chunks(file_id);
             CREATE TABLE IF NOT EXISTS usage(
                 month TEXT PRIMARY KEY,
                 tokens INTEGER NOT NULL DEFAULT 0
             );
             CREATE VIRTUAL TABLE IF NOT EXISTS chunks_fts USING fts5(
                 path, text, tokenize = 'unicode61'
             );
             CREATE VIRTUAL TABLE IF NOT EXISTS files_fts USING fts5(
                 path, tokenize = 'unicode61'
             );",
        )
        .map_err(|e| format!("creating index schema: {e}"))?;
        conn.execute(
            "INSERT OR IGNORE INTO meta(key, value) VALUES('schema', ?1)",
            params![SCHEMA_VERSION],
        )
        .map_err(|e| format!("recording index schema: {e}"))?;
        let existing_dim: Option<u32> = conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'dimension'",
                [],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|e| format!("reading index dimension: {e}"))?
            .and_then(|value| value.parse::<u32>().ok());
        let mut store = Self { conn, dimension: 0 };
        if let Some(dim) = existing_dim.filter(|dim| *dim > 0) {
            store.ensure_vector_table(dim)?;
            if dimension != 0 && dimension != dim {
                return Err(format!(
                    "index dimension {dim} does not match requested dimension {dimension}"
                ));
            }
        } else if dimension > 0 {
            store.ensure_vector_table(dimension)?;
        }
        Ok(store)
    }

    /// Run SQLite's integrity check. Used before trusting an existing index so
    /// a corrupt file is moved aside and rebuilt (FR-RAG-21).
    pub fn integrity_ok(path: &Path) -> Result<bool, String> {
        register_vec_extension();
        let conn = match Connection::open(path) {
            Ok(conn) => conn,
            Err(_) => return Ok(false),
        };
        let result: Result<String, _> = conn.query_row("PRAGMA quick_check", [], |row| row.get(0));
        match result {
            Ok(value) => Ok(value.eq_ignore_ascii_case("ok")),
            Err(_) => Ok(false),
        }
    }

    /// Close (checkpoint WAL) and drop the connection. Used by quiesce and by
    /// the model-change build/swap flow (FR-FILE-07, FR-RAG-15).
    pub fn close(self) -> Result<(), String> {
        let _ = self.conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
        drop(self.conn);
        Ok(())
    }

    fn ensure_vector_table(&mut self, dimension: u32) -> Result<(), String> {
        if dimension == 0 {
            return Err("embedding dimension must be positive".to_string());
        }
        if self.dimension == dimension {
            return Ok(());
        }
        let table_exists: Option<String> = self
            .conn
            .query_row(
                "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'chunk_vectors'",
                [],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| format!("checking vector table: {e}"))?;
        let stored_dim = self
            .conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'dimension'",
                [],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .ok()
            .flatten()
            .and_then(|value| value.parse::<u32>().ok())
            .unwrap_or(0);
        if table_exists.is_some() {
            if stored_dim != 0 && stored_dim != dimension {
                return Err(format!(
                    "index vector table has dimension {stored_dim}, requested {dimension}"
                ));
            }
        } else {
            self.conn
                .execute_batch(&format!(
                    "CREATE VIRTUAL TABLE chunk_vectors USING vec0(embedding float[{dimension}]);"
                ))
                .map_err(|e| format!("creating vec0 table: {e}"))?;
        }
        self.conn
            .execute(
                "INSERT INTO meta(key, value) VALUES('dimension', ?1)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![dimension.to_string()],
            )
            .map_err(|e| format!("recording index dimension: {e}"))?;
        self.dimension = dimension;
        Ok(())
    }

    fn row_to_file(row: &rusqlite::Row<'_>) -> rusqlite::Result<FileRecord> {
        Ok(FileRecord {
            id: row.get(0)?,
            path: row.get(1)?,
            inode: row.get(2)?,
            size: row.get(3)?,
            mtime: row.get(4)?,
            ctime: row.get(5)?,
            content_hash: row.get(6)?,
            kind: row.get(7)?,
            status: row.get(8)?,
            reason: row.get(9)?,
            chunks: row.get(10)?,
            tokens: row.get(11)?,
            updated_at: row.get(12)?,
        })
    }
}

fn vector_blob(vector: &[f32]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(vector.len() * 4);
    for value in vector {
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    bytes
}

fn fts_query(raw: &str) -> Option<String> {
    let mut terms: Vec<String> = Vec::new();
    for term in raw.split(|c: char| !c.is_alphanumeric() && c != '_') {
        if term.is_empty() {
            continue;
        }
        terms.push(format!("\"{}\"", term.replace('"', "")));
    }
    if terms.is_empty() {
        None
    } else {
        Some(terms.join(" OR "))
    }
}

fn snippet(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= max_chars {
        trimmed.to_string()
    } else {
        let mut out: String = trimmed.chars().take(max_chars).collect();
        out.push('…');
        out
    }
}

impl VectorStore for SqliteVectorStore {
    fn signature(&mut self) -> Result<Option<String>, String> {
        self.get_meta("signature")
    }

    fn set_signature(&mut self, signature: &str, dimension: u32) -> Result<(), String> {
        if dimension > 0 {
            self.ensure_vector_table(dimension)?;
        }
        self.set_meta("signature", signature)
    }

    fn dimension(&mut self) -> Result<u32, String> {
        if self.dimension > 0 {
            return Ok(self.dimension);
        }
        let parsed = self
            .get_meta("dimension")?
            .and_then(|value| value.parse::<u32>().ok())
            .unwrap_or(0);
        self.dimension = parsed;
        Ok(parsed)
    }

    fn get_meta(&mut self, key: &str) -> Result<Option<String>, String> {
        self.conn
            .query_row(
                "SELECT value FROM meta WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| format!("reading index metadata: {e}"))
    }

    fn set_meta(&mut self, key: &str, value: &str) -> Result<(), String> {
        self.conn
            .execute(
                "INSERT INTO meta(key, value) VALUES(?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![key, value],
            )
            .map_err(|e| format!("writing index metadata: {e}"))?;
        Ok(())
    }

    fn file_by_path(&mut self, path: &str) -> Result<Option<FileRecord>, String> {
        self.conn
            .query_row(
                "SELECT id, path, inode, size, mtime, ctime, content_hash, kind, status,
                        reason, chunks, tokens, updated_at
                   FROM files WHERE path = ?1",
                params![path],
                Self::row_to_file,
            )
            .optional()
            .map_err(|e| format!("reading index file: {e}"))
    }

    fn list_files(&mut self) -> Result<Vec<FileRecord>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, path, inode, size, mtime, ctime, content_hash, kind, status,
                        reason, chunks, tokens, updated_at
                   FROM files ORDER BY path",
            )
            .map_err(|e| format!("listing index files: {e}"))?;
        let rows = stmt
            .query_map([], Self::row_to_file)
            .map_err(|e| format!("listing index files: {e}"))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|e| format!("reading index file: {e}"))?);
        }
        Ok(out)
    }

    fn upsert_file(&mut self, record: &FileRecord) -> Result<i64, String> {
        let tx = self
            .conn
            .transaction()
            .map_err(|e| format!("starting file upsert transaction: {e}"))?;
        let existing = tx
            .query_row(
                "SELECT id, path, inode, size, mtime, ctime, content_hash, kind, status,
                        reason, chunks, tokens, updated_at
                   FROM files WHERE path = ?1",
                params![record.path],
                Self::row_to_file,
            )
            .optional()
            .map_err(|e| format!("reading index file: {e}"))?;
        let id = if let Some(existing) = existing {
            let status_changed_to_plain =
                record.status != "indexed" && existing.status == "indexed";
            if existing.content_hash != record.content_hash
                || existing.kind != record.kind
                || status_changed_to_plain
                || record.status == "failed"
            {
                // The content changed (or the file became name-only/failed):
                // old chunks/vectors are invalid. Clearing here keeps a crash
                // from leaving stale text searchable for new bytes.
                tx.execute(
                    "DELETE FROM chunk_vectors WHERE rowid IN (SELECT id FROM chunks WHERE file_id = ?1)",
                    params![existing.id],
                )
                .map_err(|e| format!("clearing stale vectors: {e}"))?;
                tx.execute(
                    "DELETE FROM chunks_fts WHERE rowid IN (SELECT id FROM chunks WHERE file_id = ?1)",
                    params![existing.id],
                )
                .map_err(|e| format!("clearing stale fts: {e}"))?;
                tx.execute(
                    "DELETE FROM chunks WHERE file_id = ?1",
                    params![existing.id],
                )
                .map_err(|e| format!("clearing stale chunks: {e}"))?;
                tx.execute(
                    "UPDATE files SET chunks = 0, tokens = 0 WHERE id = ?1",
                    params![existing.id],
                )
                .map_err(|e| format!("resetting chunk counts: {e}"))?;
            }
            tx.execute(
                "UPDATE files SET inode = ?2, size = ?3, mtime = ?4, ctime = ?5,
                        content_hash = ?6, kind = ?7, status = ?8, reason = ?9,
                        updated_at = ?10 WHERE id = ?1",
                params![
                    existing.id,
                    record.inode,
                    record.size,
                    record.mtime,
                    record.ctime,
                    record.content_hash,
                    record.kind,
                    record.status,
                    record.reason,
                    record.updated_at
                ],
            )
            .map_err(|e| format!("updating index file: {e}"))?;
            existing.id
        } else {
            tx.execute(
                "INSERT INTO files(path, inode, size, mtime, ctime, content_hash, kind,
                                  status, reason, updated_at)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    record.path,
                    record.inode,
                    record.size,
                    record.mtime,
                    record.ctime,
                    record.content_hash,
                    record.kind,
                    record.status,
                    record.reason,
                    record.updated_at
                ],
            )
            .map_err(|e| format!("inserting index file: {e}"))?;
            tx.last_insert_rowid()
        };
        tx.execute("DELETE FROM files_fts WHERE rowid = ?1", params![id])
            .map_err(|e| format!("refreshing file fts: {e}"))?;
        tx.execute(
            "INSERT INTO files_fts(rowid, path) VALUES(?1, ?2)",
            params![id, record.path],
        )
        .map_err(|e| format!("indexing file name: {e}"))?;
        tx.commit()
            .map_err(|e| format!("committing file upsert: {e}"))?;
        Ok(id)
    }

    fn set_file_status(
        &mut self,
        path: &str,
        status: &str,
        reason: Option<&str>,
    ) -> Result<(), String> {
        self.conn
            .execute(
                "UPDATE files SET status = ?2, reason = ?3, updated_at = ?4 WHERE path = ?1",
                params![path, status, reason, chrono::Utc::now().timestamp()],
            )
            .map_err(|e| format!("updating file status: {e}"))?;
        Ok(())
    }

    fn remove_file(&mut self, path: &str) -> Result<bool, String> {
        let Some(file) = self.file_by_path(path)? else {
            return Ok(false);
        };
        let tx = self
            .conn
            .transaction()
            .map_err(|e| format!("removing file: {e}"))?;
        tx.execute(
            "DELETE FROM chunk_vectors WHERE rowid IN (SELECT id FROM chunks WHERE file_id = ?1)",
            params![file.id],
        )
        .map_err(|e| format!("removing vectors: {e}"))?;
        tx.execute(
            "DELETE FROM chunks_fts WHERE rowid IN (SELECT id FROM chunks WHERE file_id = ?1)",
            params![file.id],
        )
        .map_err(|e| format!("removing chunk fts: {e}"))?;
        tx.execute("DELETE FROM chunks WHERE file_id = ?1", params![file.id])
            .map_err(|e| format!("removing chunks: {e}"))?;
        tx.execute("DELETE FROM files_fts WHERE rowid = ?1", params![file.id])
            .map_err(|e| format!("removing file fts: {e}"))?;
        tx.execute("DELETE FROM files WHERE id = ?1", params![file.id])
            .map_err(|e| format!("removing file: {e}"))?;
        tx.commit().map_err(|e| format!("removing file: {e}"))?;
        Ok(true)
    }

    fn replace_chunks(
        &mut self,
        file_id: i64,
        path: &str,
        chunks: &[(String, u64)],
    ) -> Result<usize, String> {
        let tx = self
            .conn
            .transaction()
            .map_err(|e| format!("replacing chunks: {e}"))?;
        tx.execute(
            "DELETE FROM chunk_vectors WHERE rowid IN (SELECT id FROM chunks WHERE file_id = ?1)",
            params![file_id],
        )
        .map_err(|e| format!("clearing vectors: {e}"))?;
        tx.execute(
            "DELETE FROM chunks_fts WHERE rowid IN (SELECT id FROM chunks WHERE file_id = ?1)",
            params![file_id],
        )
        .map_err(|e| format!("clearing chunk fts: {e}"))?;
        tx.execute("DELETE FROM chunks WHERE file_id = ?1", params![file_id])
            .map_err(|e| format!("clearing chunks: {e}"))?;
        let mut total_tokens = 0u64;
        for (seq, (text, tokens)) in chunks.iter().enumerate() {
            tx.execute(
                "INSERT INTO chunks(file_id, seq, text, tokens, embedded) VALUES(?1, ?2, ?3, ?4, 0)",
                params![file_id, seq as i64, text, *tokens as i64],
            )
            .map_err(|e| format!("inserting chunk: {e}"))?;
            let id = tx.last_insert_rowid();
            tx.execute(
                "INSERT INTO chunks_fts(rowid, path, text) VALUES(?1, ?2, ?3)",
                params![id, path, text],
            )
            .map_err(|e| format!("indexing chunk: {e}"))?;
            total_tokens += tokens;
        }
        tx.execute(
            "UPDATE files SET chunks = ?2, tokens = ?3, updated_at = ?4 WHERE id = ?1",
            params![
                file_id,
                chunks.len() as i64,
                total_tokens as i64,
                chrono::Utc::now().timestamp()
            ],
        )
        .map_err(|e| format!("updating file chunk counts: {e}"))?;
        tx.commit().map_err(|e| format!("committing chunks: {e}"))?;
        Ok(chunks.len())
    }

    fn pending_chunks(&mut self, limit: usize) -> Result<Vec<PendingChunk>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT c.id, c.file_id, f.path, c.text, c.tokens
                   FROM chunks c JOIN files f ON f.id = c.file_id
                  WHERE c.embedded = 0 AND f.status = 'indexed'
                  ORDER BY c.id LIMIT ?1",
            )
            .map_err(|e| format!("listing pending chunks: {e}"))?;
        let rows = stmt
            .query_map(params![limit as i64], |row| {
                Ok(PendingChunk {
                    id: row.get(0)?,
                    file_id: row.get(1)?,
                    path: row.get(2)?,
                    text: row.get(3)?,
                    tokens: row.get(4)?,
                })
            })
            .map_err(|e| format!("listing pending chunks: {e}"))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|e| format!("reading pending chunk: {e}"))?);
        }
        Ok(out)
    }

    fn pending_count(&mut self) -> Result<u64, String> {
        self.conn
            .query_row(
                "SELECT COUNT(*) FROM chunks c JOIN files f ON f.id = c.file_id
                  WHERE c.embedded = 0 AND f.status = 'indexed'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .map(|value| value.max(0) as u64)
            .map_err(|e| format!("counting pending chunks: {e}"))
    }

    fn apply_vectors(&mut self, vectors: &[VectorRecord]) -> Result<usize, String> {
        if vectors.is_empty() {
            return Ok(0);
        }
        let dim = self.dimension()? as usize;
        let tx = self
            .conn
            .transaction()
            .map_err(|e| format!("storing vectors: {e}"))?;
        let mut applied = 0usize;
        for record in vectors {
            if record.vector.len() != dim {
                return Err(format!(
                    "vector dimension {} does not match index dimension {dim}",
                    record.vector.len()
                ));
            }
            let exists: Option<i64> = tx
                .query_row(
                    "SELECT id FROM chunks WHERE id = ?1 AND embedded = 0",
                    params![record.id],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|e| format!("checking chunk: {e}"))?;
            if exists.is_none() {
                continue;
            }
            tx.execute(
                "DELETE FROM chunk_vectors WHERE rowid = ?1",
                params![record.id],
            )
            .map_err(|e| format!("replacing vector: {e}"))?;
            tx.execute(
                "INSERT INTO chunk_vectors(rowid, embedding) VALUES(?1, ?2)",
                params![record.id, vector_blob(&record.vector)],
            )
            .map_err(|e| format!("storing vector: {e}"))?;
            tx.execute(
                "UPDATE chunks SET embedded = 1 WHERE id = ?1",
                params![record.id],
            )
            .map_err(|e| format!("marking chunk embedded: {e}"))?;
            applied += 1;
        }
        tx.commit()
            .map_err(|e| format!("committing vectors: {e}"))?;
        Ok(applied)
    }

    fn search_keyword(&mut self, query: &str, limit: usize) -> Result<Vec<SearchHit>, String> {
        let Some(fts) = fts_query(query) else {
            return Ok(Vec::new());
        };
        let limit = limit.max(1);
        let mut hits: Vec<SearchHit> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let batch = (limit.saturating_mul(4)).max(16) as i64;
        let mut offset = 0i64;
        {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT c.id, f.path, c.text, bm25(chunks_fts),
                            f.inode, f.size, f.mtime, f.ctime
                       FROM chunks_fts
                       JOIN chunks c ON c.id = chunks_fts.rowid
                       JOIN files f ON f.id = c.file_id
                      WHERE chunks_fts MATCH ?1
                      ORDER BY bm25(chunks_fts), c.id
                      LIMIT ?2 OFFSET ?3",
                )
                .map_err(|e| format!("keyword search: {e}"))?;
            'chunks: loop {
                let rows = stmt
                    .query_map(params![&fts, batch, offset], |row| {
                        Ok((
                            row.get::<_, i64>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, f64>(3)?,
                            row.get::<_, i64>(4)?,
                            row.get::<_, i64>(5)?,
                            row.get::<_, i64>(6)?,
                            row.get::<_, i64>(7)?,
                        ))
                    })
                    .map_err(|e| format!("keyword search: {e}"))?;
                let mut fetched = 0usize;
                for row in rows {
                    let (chunk_id, path, text, bm25, inode, size, mtime, ctime) =
                        row.map_err(|e| format!("keyword hit: {e}"))?;
                    fetched += 1;
                    if seen.insert(path.clone()) {
                        hits.push(SearchHit {
                            path,
                            chunk_id: Some(chunk_id),
                            kind: "keyword".to_string(),
                            snippet: snippet(&text, 800),
                            score: bm25,
                            inode,
                            size,
                            mtime,
                            ctime,
                        });
                        if hits.len() >= limit {
                            break 'chunks;
                        }
                    }
                }
                if fetched < batch as usize {
                    break;
                }
                offset = offset.saturating_add(fetched as i64);
            }
        }
        if hits.len() < limit {
            let batch = (limit.saturating_sub(hits.len()).saturating_mul(4)).max(16) as i64;
            let mut offset = 0i64;
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT f.path, COALESCE(
                         (SELECT text FROM chunks WHERE file_id = f.id ORDER BY seq LIMIT 1), ''),
                            f.inode, f.size, f.mtime, f.ctime
                       FROM files_fts
                       JOIN files f ON f.id = files_fts.rowid
                      WHERE files_fts MATCH ?1
                      LIMIT ?2 OFFSET ?3",
                )
                .map_err(|e| format!("name search: {e}"))?;
            'names: loop {
                let rows = stmt
                    .query_map(params![&fts, batch, offset], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, i64>(2)?,
                            row.get::<_, i64>(3)?,
                            row.get::<_, i64>(4)?,
                            row.get::<_, i64>(5)?,
                        ))
                    })
                    .map_err(|e| format!("name search: {e}"))?;
                let mut fetched = 0usize;
                for row in rows {
                    let (path, text, inode, size, mtime, ctime) =
                        row.map_err(|e| format!("name hit: {e}"))?;
                    fetched += 1;
                    if seen.insert(path.clone()) {
                        hits.push(SearchHit {
                            path,
                            chunk_id: None,
                            kind: "name".to_string(),
                            snippet: snippet(&text, 800),
                            score: 0.0,
                            inode,
                            size,
                            mtime,
                            ctime,
                        });
                        if hits.len() >= limit {
                            break 'names;
                        }
                    }
                }
                if fetched < batch as usize {
                    break;
                }
                offset = offset.saturating_add(fetched as i64);
            }
        }
        hits.truncate(limit);
        Ok(hits)
    }

    fn search_vector(&mut self, vector: &[f32], limit: usize) -> Result<Vec<SearchHit>, String> {
        let dim = self.dimension()? as usize;
        if dim == 0 || vector.len() != dim {
            return Err(format!(
                "query vector dimension {} does not match index dimension {dim}",
                vector.len()
            ));
        }
        let limit = limit.max(1);
        let mut hits: Vec<SearchHit> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let mut k = limit.saturating_mul(8).max(64);
        loop {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT rowid, distance FROM chunk_vectors
                      WHERE embedding MATCH ?1 AND k = ?2
                      ORDER BY distance",
                )
                .map_err(|e| format!("vector search: {e}"))?;
            let rows = stmt
                .query_map(params![vector_blob(vector), k as i64], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, f64>(1)?))
                })
                .map_err(|e| format!("vector search: {e}"))?;
            let mut fetched = 0usize;
            for row in rows {
                let (chunk_id, distance) = row.map_err(|e| format!("vector hit: {e}"))?;
                fetched += 1;
                let found: Option<(String, String, i64, i64, i64, i64)> = self
                    .conn
                    .query_row(
                        "SELECT f.path, c.text, f.inode, f.size, f.mtime, f.ctime
                           FROM chunks c JOIN files f ON f.id = c.file_id
                          WHERE c.id = ?1",
                        params![chunk_id],
                        |row| {
                            Ok((
                                row.get(0)?,
                                row.get(1)?,
                                row.get(2)?,
                                row.get(3)?,
                                row.get(4)?,
                                row.get(5)?,
                            ))
                        },
                    )
                    .optional()
                    .map_err(|e| format!("reading vector hit: {e}"))?;
                if let Some((path, text, inode, size, mtime, ctime)) = found {
                    if seen.insert(path.clone()) {
                        hits.push(SearchHit {
                            path,
                            chunk_id: Some(chunk_id),
                            kind: "semantic".to_string(),
                            snippet: snippet(&text, 800),
                            score: distance,
                            inode,
                            size,
                            mtime,
                            ctime,
                        });
                        if hits.len() >= limit {
                            break;
                        }
                    }
                }
            }
            if hits.len() >= limit || fetched < k {
                break;
            }
            let next_k = k.saturating_mul(4).min(100_000);
            if next_k == k {
                break;
            }
            k = next_k;
        }
        hits.truncate(limit);
        Ok(hits)
    }

    fn add_usage(&mut self, month: &str, tokens: u64) -> Result<u64, String> {
        self.conn
            .execute(
                "INSERT INTO usage(month, tokens) VALUES(?1, ?2)
                 ON CONFLICT(month) DO UPDATE SET tokens = tokens + excluded.tokens",
                params![month, tokens as i64],
            )
            .map_err(|e| format!("recording token usage: {e}"))?;
        self.usage(month)
    }

    fn usage(&mut self, month: &str) -> Result<u64, String> {
        self.conn
            .query_row(
                "SELECT tokens FROM usage WHERE month = ?1",
                params![month],
                |row| row.get::<_, i64>(0),
            )
            .optional()
            .map_err(|e| format!("reading token usage: {e}"))
            .map(|value| value.unwrap_or(0).max(0) as u64)
    }

    fn counts(&mut self) -> Result<StoreCounts, String> {
        let count = |conn: &Connection, sql: &str| -> Result<u64, String> {
            conn.query_row(sql, [], |row| row.get::<_, i64>(0))
                .map(|value| value.max(0) as u64)
                .map_err(|e| format!("counting index rows: {e}"))
        };
        Ok(StoreCounts {
            files: count(&self.conn, "SELECT COUNT(*) FROM files")?,
            indexed_files: count(
                &self.conn,
                "SELECT COUNT(*) FROM files WHERE status = 'indexed'",
            )?,
            name_only_files: count(
                &self.conn,
                "SELECT COUNT(*) FROM files WHERE status = 'name_only'",
            )?,
            failed_files: count(
                &self.conn,
                "SELECT COUNT(*) FROM files WHERE status = 'failed'",
            )?,
            chunks: count(&self.conn, "SELECT COUNT(*) FROM chunks")?,
            embedded_chunks: count(&self.conn, "SELECT COUNT(*) FROM chunks WHERE embedded = 1")?,
        })
    }

    fn clear(&mut self) -> Result<(), String> {
        self.conn
            .execute_batch(
                "DELETE FROM chunk_vectors;
                 DELETE FROM chunks_fts;
                 DELETE FROM files_fts;
                 DELETE FROM chunks;
                 DELETE FROM files;
                 DELETE FROM meta WHERE key IN ('signature', 'needs_rebuild', 'corrupt_recovered', 'corrupt_moved_aside', 'last_error');",
            )
            .map_err(|e| format!("clearing index: {e}"))?;
        Ok(())
    }

    fn flush(&mut self) -> Result<(), String> {
        self.conn
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .map_err(|e| format!("checkpointing index: {e}"))
    }
}

/// Build a default status from an open store's metadata and counts.
pub fn status_from_store(
    dataset: &str,
    store: &mut dyn VectorStore,
    chunk_cap: u64,
) -> Result<DatasetIndexStatus, String> {
    let month = super::current_month();
    let signature = store.signature()?;
    let dimension = store.dimension()?;
    let counts = store.counts()?;
    let tokens_this_month = store.usage(&month)?;
    let needs_rebuild = store.get_meta("needs_rebuild")?.as_deref() == Some("1");
    let corrupt_moved_aside = store.get_meta("corrupt_moved_aside")?;
    let corrupt_recovered = corrupt_moved_aside.is_some();
    let last_error = store.get_meta("last_error")?;
    let chunk_cap = if chunk_cap == 0 {
        super::max_chunks_for_dimension(dimension)
    } else {
        chunk_cap
    };
    let cap_reached = chunk_cap > 0 && counts.chunks >= chunk_cap;
    Ok(DatasetIndexStatus {
        dataset: dataset.to_string(),
        exists: true,
        signature,
        dimension,
        chunk_cap,
        counts,
        tokens_this_month,
        month,
        needs_rebuild,
        corrupt_recovered,
        corrupt_moved_aside,
        read_only: false,
        building: None,
        cap_reached,
        keyword_available: !needs_rebuild,
        semantic_available: !needs_rebuild && dimension > 0,
        fallback: needs_rebuild.then(|| "corrupt index moved aside; rebuild pending".to_string()),
        last_error,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_db(dim: u32) -> (tempfile::TempDir, SqliteVectorStore) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.sqlite");
        let store = SqliteVectorStore::open(&path, dim).unwrap();
        (dir, store)
    }

    fn record(path: &str, hash: &str) -> FileRecord {
        FileRecord {
            path: path.into(),
            inode: 1,
            size: 10,
            mtime: 1,
            ctime: 1,
            content_hash: hash.into(),
            kind: "text".into(),
            status: "indexed".into(),
            ..Default::default()
        }
    }

    #[test]
    fn sqlite_vec_is_pinned_to_stable_0_1_9_and_fts5_works() {
        let (_dir, mut store) = temp_db(3);
        let version: String = store
            .conn
            .query_row("SELECT vec_version()", [], |row| row.get(0))
            .unwrap();
        assert!(version.starts_with("v0.1.9"), "{version}");
        store.set_signature("sig", 3).unwrap();
        assert_eq!(store.signature().unwrap().as_deref(), Some("sig"));

        let id = store.upsert_file(&record("docs/readme.md", "h1")).unwrap();
        store
            .replace_chunks(
                id,
                "docs/readme.md",
                &[
                    ("the quick brown fox".to_string(), 5),
                    ("jumps over the lazy dog".to_string(), 6),
                ],
            )
            .unwrap();
        let pending = store.pending_chunks(10).unwrap();
        assert_eq!(pending.len(), 2);
        assert_eq!(pending[0].path, "docs/readme.md");

        let applied = store
            .apply_vectors(&[
                VectorRecord {
                    id: pending[0].id,
                    vector: vec![1.0, 0.0, 0.0],
                },
                VectorRecord {
                    id: pending[1].id,
                    vector: vec![0.0, 1.0, 0.0],
                },
            ])
            .unwrap();
        assert_eq!(applied, 2);
        assert_eq!(store.pending_count().unwrap(), 0);
        let counts = store.counts().unwrap();
        assert_eq!(counts.files, 1);
        assert_eq!(counts.chunks, 2);
        assert_eq!(counts.embedded_chunks, 2);

        let keyword = store.search_keyword("brown", 10).unwrap();
        assert_eq!(keyword.len(), 1);
        assert_eq!(keyword[0].path, "docs/readme.md");
        assert!(keyword[0].snippet.contains("brown"));
        // Name search finds a file even with no extracted chunks.
        let name_only = FileRecord {
            path: "archive.bin".into(),
            kind: "name".into(),
            status: "name_only".into(),
            ..Default::default()
        };
        store.upsert_file(&name_only).unwrap();
        let name = store.search_keyword("archive", 10).unwrap();
        assert!(name
            .iter()
            .any(|hit| hit.kind == "name" && hit.path == "archive.bin"));

        let semantic = store.search_vector(&[0.0, 1.0, 0.0], 1).unwrap();
        assert_eq!(semantic.len(), 1);
        assert_eq!(semantic[0].path, "docs/readme.md");
        assert!(semantic[0].snippet.contains("jumps"));
        assert!(store.search_vector(&[1.0], 1).is_err());

        assert_eq!(store.add_usage("2026-12", 30).unwrap(), 30);
        assert_eq!(store.add_usage("2026-12", 12).unwrap(), 42);
        assert_eq!(store.usage("2026-12").unwrap(), 42);

        assert!(store.remove_file("docs/readme.md").unwrap());
        assert!(store.remove_file("archive.bin").unwrap());
        assert_eq!(store.counts().unwrap().files, 0);
        assert_eq!(store.counts().unwrap().chunks, 0);
        assert!(store.search_keyword("brown", 10).unwrap().is_empty());
        assert!(store
            .search_vector(&[1.0, 0.0, 0.0], 10)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn signature_dimension_mismatch_is_refused_and_clear_resets() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.sqlite");
        {
            let mut store = SqliteVectorStore::open(&path, 4).unwrap();
            store.set_signature("a", 4).unwrap();
            store.clear().unwrap();
        }
        // Reopen with a different dimension fails rather than corrupting vec0.
        assert!(SqliteVectorStore::open(&path, 8).is_err());
        let mut store = SqliteVectorStore::open(&path, 4).unwrap();
        assert_eq!(store.dimension().unwrap(), 4);
    }
}
