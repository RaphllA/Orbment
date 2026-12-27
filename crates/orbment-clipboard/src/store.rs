mod history;
mod image_tags;

use crate::content::{
    TextTransform, display_text, html_plain, is_sensitive, rtf_plain, transform_text,
    truncate_search_text,
};
use crate::types::*;
use anyhow::{Context, Result, ensure};
use chrono::{Duration, Months, SecondsFormat, Utc};
use orbment_core::clipboard_content::{SEARCH_TEXT_LIMIT, content_hash, image_relative_path};
use orbment_core::{
    config::{ClipboardConfig, ClipboardDeletePolicy},
    db,
    i18n::tr,
};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Row, TransactionBehavior, params, params_from_iter,
    types::Value,
};
use std::{
    collections::{HashMap, HashSet},
    path::{Component, Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
};
use uuid::Uuid;

const COLUMNS: &str = "i.seq,i.id,i.kind,i.sub_kind,i.group_id,i.source_app_id,i.content,i.raw_payload,i.search_text,i.summary,i.size,i.width,i.height,i.use_count,i.is_favorite,i.is_pinned,i.is_sensitive,i.note,i.created_at,i.updated_at,a.name,t.tags_text";
/// Item rows joined with their source application and optional image tags.
const ITEMS: &str = "clipboard_items i LEFT JOIN clipboard_apps a ON a.id=i.source_app_id LEFT JOIN clipboard_image_tags t ON t.item_seq=i.seq";

/// List pages materialize only a short preview of long text; `get()` serves complete bodies.
const LIST_TEXT_PREVIEW_CHARS: usize = 2048;
/// Overlap across the 64 KiB seam and between overflow chunks so queries up to 512 chars match.
const CHUNK_OVERLAP_CHARS: usize = 512;
/// New bytes advanced per overflow chunk past `SEARCH_TEXT_LIMIT`.
const CHUNK_STEP_BYTES: usize = 32 * 1024;
const BACKFILL_MAX_HEAVY_PER_BATCH: usize = 8;
const BACKFILL_MAX_BYTES_PER_BATCH: usize = 2 * 1024 * 1024;
const META_BACKFILL_CURSOR: &str = "backfill_cursor";
const META_BACKFILL_TARGET: &str = "backfill_target";
const META_BACKFILL_DONE: &str = "backfill_done";
const META_LAST_KNOWN_SEQ: &str = "last_known_seq";
const LONG_TEXT_INDEX_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS clipboard_text_chunks (
    chunk_id INTEGER PRIMARY KEY,
    item_seq INTEGER NOT NULL REFERENCES clipboard_items(seq) ON DELETE CASCADE,
    chunk_index INTEGER NOT NULL,
    chunk_text TEXT NOT NULL,
    UNIQUE(item_seq, chunk_index)
);
CREATE INDEX IF NOT EXISTS idx_clipboard_text_chunks_item
    ON clipboard_text_chunks(item_seq, chunk_index);
CREATE VIRTUAL TABLE IF NOT EXISTS clipboard_text_chunks_fts USING fts5(
    chunk_text,
    content='clipboard_text_chunks',
    content_rowid='chunk_id',
    tokenize='trigram'
);
CREATE TRIGGER IF NOT EXISTS trg_clipboard_text_chunks_ai
AFTER INSERT ON clipboard_text_chunks BEGIN
    INSERT INTO clipboard_text_chunks_fts(rowid, chunk_text)
    VALUES (new.chunk_id, new.chunk_text);
END;
CREATE TRIGGER IF NOT EXISTS trg_clipboard_text_chunks_ad
AFTER DELETE ON clipboard_text_chunks BEGIN
    INSERT INTO clipboard_text_chunks_fts(clipboard_text_chunks_fts, rowid, chunk_text)
    VALUES ('delete', old.chunk_id, old.chunk_text);
END;
CREATE TRIGGER IF NOT EXISTS trg_clipboard_text_chunks_au
AFTER UPDATE OF chunk_text ON clipboard_text_chunks BEGIN
    INSERT INTO clipboard_text_chunks_fts(clipboard_text_chunks_fts, rowid, chunk_text)
    VALUES ('delete', old.chunk_id, old.chunk_text);
    INSERT INTO clipboard_text_chunks_fts(rowid, chunk_text)
    VALUES (new.chunk_id, new.chunk_text);
END;
CREATE TRIGGER IF NOT EXISTS trg_clipboard_items_chunks_bd
BEFORE DELETE ON clipboard_items BEGIN
    DELETE FROM clipboard_text_chunks WHERE item_seq = old.seq;
END;
CREATE TRIGGER IF NOT EXISTS trg_clipboard_items_chunks_au
AFTER UPDATE OF content ON clipboard_items BEGIN
    DELETE FROM clipboard_text_chunks WHERE item_seq = new.seq;
END;
CREATE TABLE IF NOT EXISTS clipboard_text_index_meta (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
"#;

type ChangeCallback = Arc<dyn Fn(&str) + Send + Sync>;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BackfillProgress {
    pub scanned: usize,
    pub indexed: usize,
    pub done: bool,
}

#[derive(Default)]
struct LongTextIndexState {
    ready: AtomicBool,
    backfill_done: AtomicBool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LongTextSearchState {
    Unavailable,
    IndexedOnly,
    WithUnindexedRange { after_seq: i64, max_seq: i64 },
}

#[derive(Clone)]
pub struct ClipboardStore {
    write_connection: Arc<Mutex<Connection>>,
    read_connection: Arc<Mutex<Connection>>,
    data_dir: PathBuf,
    config: Arc<ClipboardConfig>,
    on_change: Arc<Mutex<Option<ChangeCallback>>>,
    index_state: Arc<LongTextIndexState>,
}

impl ClipboardStore {
    pub fn open(data_dir: &Path, config: &ClipboardConfig) -> Result<Self> {
        config.validate()?;
        let mut write_connection = db::open(data_dir)?;
        let backfill_done = ensure_long_text_index(&mut write_connection)?;
        image_tags::ensure_tables(&write_connection)?;
        let read_connection = Self::open_reader(data_dir)?;
        Ok(Self {
            write_connection: Arc::new(Mutex::new(write_connection)),
            read_connection: Arc::new(Mutex::new(read_connection)),
            data_dir: data_dir.to_owned(),
            config: Arc::new(config.clone()),
            on_change: Arc::new(Mutex::new(None)),
            index_state: Arc::new(LongTextIndexState {
                ready: AtomicBool::new(true),
                backfill_done: AtomicBool::new(backfill_done),
            }),
        })
    }

    fn open_reader(data_dir: &Path) -> Result<Connection> {
        Connection::open_with_flags(
            data_dir.join(db::FILE_NAME),
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .with_context(|| tr("db.open_failed"))
    }

    /// Long searches must never hold the listener's read lock. Only this
    /// independent connection can be interrupted by a superseding search.
    pub fn popup_reader(&self, cancelled: impl Fn() -> bool + Send + 'static) -> Result<Self> {
        let connection = Self::open_reader(&self.data_dir)?;
        connection.progress_handler(2000, Some(cancelled));
        Ok(Self {
            read_connection: Arc::new(Mutex::new(connection)),
            ..self.clone()
        })
    }

    fn write_connection(&self) -> Result<MutexGuard<'_, Connection>> {
        self.write_connection
            .lock()
            .map_err(|_| anyhow::anyhow!(tr("clipboard.error.store_poisoned")))
    }

    fn read_connection(&self) -> Result<MutexGuard<'_, Connection>> {
        self.read_connection
            .lock()
            .map_err(|_| anyhow::anyhow!(tr("clipboard.error.store_poisoned")))
    }

    pub fn set_on_change(&self, callback: Arc<dyn Fn() + Send + Sync>) {
        self.set_on_kind_change(Arc::new(move |_| callback()));
    }

    pub fn set_on_kind_change(&self, callback: ChangeCallback) {
        if let Ok(mut slot) = self.on_change.lock() {
            *slot = Some(callback);
        }
    }

    fn changed(&self) {
        self.kind_changed("all");
    }

    fn kind_changed(&self, kind: &str) {
        let callback = self.on_change.lock().ok().and_then(|slot| slot.clone());
        if let Some(callback) = callback {
            callback(kind);
        }
    }

    pub fn get(&self, seq: i64) -> Result<Option<ClipboardItem>> {
        let connection = self.read_connection()?;
        let mut item = connection
            .query_row(
                &format!("SELECT {COLUMNS} FROM {ITEMS} WHERE i.seq=?1"),
                [seq],
                item_from_row,
            )
            .optional()?;
        if let Some(item) = item.as_mut() {
            attach_group_ids(&connection, std::slice::from_mut(item))?;
        }
        Ok(item)
    }

    pub fn latest(&self) -> Result<Option<ClipboardItem>> {
        let connection = self.read_connection()?;
        let mut item = connection
            .query_row(
                &format!(
                    "SELECT {COLUMNS} FROM {ITEMS} ORDER BY i.created_at DESC,i.seq DESC LIMIT 1"
                ),
                [],
                item_from_row,
            )
            .optional()?;
        if let Some(item) = item.as_mut() {
            attach_group_ids(&connection, std::slice::from_mut(item))?;
        }
        Ok(item)
    }

    pub fn checkpoint(&self) -> Result<()> {
        let connection = self.write_connection()?;
        db::checkpoint(&connection)
    }

    pub fn query(&self, query: &ClipboardQuery) -> Result<Vec<ClipboardItem>> {
        // SQLite otherwise often chooses the kind index then sorts every matching
        // row. Try a bounded prefix in the exact display order for the first page.
        if query.offset == 0
            && query.limit > 0
            && query.limit <= 128
            && query.kind.is_some()
            && query.group_id.is_none()
            && !query.favorites_only
            && query.text.is_empty()
            && self.config.content.sort == "updatedAtDesc"
        {
            let rows = self.query_page(query, true)?;
            if rows.len() == query.limit as usize {
                return Ok(rows);
            }
        }
        self.query_page(query, false)
    }

    fn ensure_index_ready(&self, connection: &mut Connection) -> Result<()> {
        if !self.index_state.ready.load(Ordering::Acquire) {
            let done = ensure_long_text_index(connection)?;
            self.index_state.ready.store(true, Ordering::Release);
            self.index_state
                .backfill_done
                .store(done, Ordering::Release);
        }
        Ok(())
    }

    pub fn is_long_text_backfill_done(&self) -> bool {
        self.index_state.ready.load(Ordering::Acquire)
            && self.index_state.backfill_done.load(Ordering::Acquire)
    }

    pub(crate) fn long_text_search_state(
        &self,
        connection: &Connection,
    ) -> Result<LongTextSearchState> {
        if self.is_long_text_backfill_done() {
            return Ok(LongTextSearchState::IndexedOnly);
        }
        if !long_text_tables_exist(connection)? {
            return Ok(LongTextSearchState::Unavailable);
        }
        let done = read_meta_i64(connection, META_BACKFILL_DONE)?.unwrap_or(0) != 0;
        let cursor = read_meta_i64(connection, META_BACKFILL_CURSOR)?.unwrap_or(0);
        let target = read_meta_i64(connection, META_BACKFILL_TARGET)?.unwrap_or(0);
        if done || cursor >= target {
            self.index_state.ready.store(true, Ordering::Release);
            self.index_state
                .backfill_done
                .store(true, Ordering::Release);
            Ok(LongTextSearchState::IndexedOnly)
        } else {
            Ok(LongTextSearchState::WithUnindexedRange {
                after_seq: cursor,
                max_seq: target,
            })
        }
    }

    /// Incrementally backfills overflow FTS5 chunks for pre-existing >64 KiB text rows.
    /// Can be interrupted via `cancelled` and resumed across calls or restarts.
    pub fn backfill_long_text_batch(
        &self,
        batch_limit: usize,
        cancelled: impl Fn() -> bool,
    ) -> Result<BackfillProgress> {
        if self.is_long_text_backfill_done() {
            return Ok(BackfillProgress {
                scanned: 0,
                indexed: 0,
                done: true,
            });
        }
        if cancelled() {
            return Ok(BackfillProgress::default());
        }
        let scan_limit = batch_limit.clamp(1, 512) as i64;
        let mut connection = self.write_connection()?;
        self.ensure_index_ready(&mut connection)?;
        if self.index_state.backfill_done.load(Ordering::Acquire) {
            return Ok(BackfillProgress {
                scanned: 0,
                indexed: 0,
                done: true,
            });
        }
        let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let done = read_meta_i64(&tx, META_BACKFILL_DONE)?.unwrap_or(0) != 0;
        let cursor = read_meta_i64(&tx, META_BACKFILL_CURSOR)?.unwrap_or(0);
        let target = read_meta_i64(&tx, META_BACKFILL_TARGET)?.unwrap_or(0);
        if done || cursor >= target {
            write_meta_i64(&tx, META_BACKFILL_CURSOR, target)?;
            write_meta_i64(&tx, META_BACKFILL_DONE, 1)?;
            tx.commit()?;
            self.index_state
                .backfill_done
                .store(true, Ordering::Release);
            return Ok(BackfillProgress {
                scanned: 0,
                indexed: 0,
                done: true,
            });
        }
        let rows: Vec<(i64, Option<String>)> = {
            let mut stmt = tx.prepare(
                "SELECT seq,
                        CASE WHEN kind='text' AND length(CAST(content AS BLOB))>?3
                             THEN content ELSE NULL END
                 FROM clipboard_items
                 WHERE seq>?1 AND seq<=?2
                 ORDER BY seq ASC
                 LIMIT ?4",
            )?;
            let mapped = stmt.query_map(
                params![cursor, target, SEARCH_TEXT_LIMIT as i64, scan_limit],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Option<String>>(1)?)),
            )?;
            mapped.collect::<rusqlite::Result<Vec<_>>>()?
        };
        let fetched = rows.len();
        let mut last_seq = cursor;
        let mut scanned = 0usize;
        let mut indexed = 0usize;
        let mut indexed_bytes = 0usize;
        let mut interrupted = false;
        for (seq, long_content) in rows {
            if cancelled() {
                interrupted = true;
                break;
            }
            if let Some(text) = long_content {
                if indexed > 0
                    && (indexed >= BACKFILL_MAX_HEAVY_PER_BATCH
                        || indexed_bytes.saturating_add(text.len()) > BACKFILL_MAX_BYTES_PER_BATCH)
                {
                    interrupted = true;
                    break;
                }
                replace_item_chunks(&tx, seq, &text)?;
                indexed += 1;
                indexed_bytes = indexed_bytes.saturating_add(text.len());
            }
            last_seq = seq;
            scanned += 1;
        }
        let finished = !interrupted && ((fetched as i64) < scan_limit || last_seq >= target);
        if finished {
            write_meta_i64(&tx, META_BACKFILL_CURSOR, target)?;
            write_meta_i64(&tx, META_BACKFILL_DONE, 1)?;
        } else if last_seq > cursor {
            write_meta_i64(&tx, META_BACKFILL_CURSOR, last_seq)?;
        }
        tx.commit()?;
        if finished {
            self.index_state
                .backfill_done
                .store(true, Ordering::Release);
        }
        Ok(BackfillProgress {
            scanned,
            indexed,
            done: finished,
        })
    }

    fn query_page(&self, query: &ClipboardQuery, recent: bool) -> Result<Vec<ClipboardItem>> {
        let connection = self.read_connection()?;
        let long_text = if query.text.is_empty() {
            LongTextSearchState::IndexedOnly
        } else {
            self.long_text_search_state(&connection)?
        };
        let (filter, mut values) = query_filter(query, long_text);
        let sort = match self.config.content.sort.as_str() {
            "createdAtDesc" => "i.created_at DESC",
            "useCountDesc" => "i.use_count DESC",
            _ => "i.updated_at DESC",
        };
        // List pages never materialize potentially multi-megabyte rich payloads or full long text;
        // get() serves complete payloads for copy, paste and pin operations.
        let list_columns = format!(
            "i.seq,i.id,i.kind,i.sub_kind,i.group_id,i.source_app_id,\
             CASE WHEN i.kind='text' AND length(i.content)>{LIST_TEXT_PREVIEW_CHARS} \
                  THEN substr(i.content,1,{LIST_TEXT_PREVIEW_CHARS}) ELSE i.content END,\
             NULL,NULL,i.summary,\
             CASE WHEN i.kind='text' THEN length(CAST(i.content AS BLOB)) ELSE i.size END,\
             i.width,i.height,i.use_count,i.is_favorite,i.is_pinned,i.is_sensitive,\
             i.note,i.created_at,i.updated_at,a.name,t.tags_text"
        );
        let source = if recent {
            "(SELECT seq,kind,is_pinned,updated_at FROM clipboard_items
              ORDER BY is_pinned DESC,updated_at DESC,seq DESC LIMIT 512) i"
        } else {
            "clipboard_items i"
        };
        let sql = format!(
            "SELECT {list_columns} FROM {ITEMS}
             WHERE i.seq IN (SELECT i.seq FROM {source} WHERE {filter}
               ORDER BY i.is_pinned DESC,{sort},i.seq DESC LIMIT ? OFFSET ?)
             ORDER BY i.is_pinned DESC,{sort},i.seq DESC"
        );
        values.push(Value::Integer(query.limit.clamp(1, 1000) as i64));
        values.push(Value::Integer(query.offset as i64));
        let mut statement = connection.prepare(&sql)?;
        let mut items = statement
            .query_map(params_from_iter(values), item_from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(statement);
        attach_group_ids(&connection, &mut items)?;
        Ok(items)
    }

    pub fn count(&self, query: &ClipboardQuery) -> Result<u64> {
        let connection = self.read_connection()?;
        let long_text = if query.text.is_empty() {
            LongTextSearchState::IndexedOnly
        } else {
            self.long_text_search_state(&connection)?
        };
        let (filter, values) = query_filter(query, long_text);
        Ok(connection.query_row(
            &format!("SELECT count(*) FROM clipboard_items i WHERE {filter}"),
            params_from_iter(values),
            |row| row.get(0),
        )?)
    }

    pub fn display_content(&self, item: &ClipboardItem) -> String {
        display_text(
            &item.content,
            item.is_sensitive,
            self.config.sensitive.redact_secrets,
        )
    }

    pub fn media_path(&self, item: &ClipboardItem) -> Result<Option<PathBuf>> {
        if item.kind != "image" {
            return Ok(None);
        }
        Ok(Some(self.resolve_media(&item.content)?))
    }

    fn resolve_media(&self, relative: &str) -> Result<PathBuf> {
        let normalized = relative.replace('\\', "/");
        let relative = Path::new(&normalized);
        ensure!(
            relative
                .components()
                .all(|part| matches!(part, Component::Normal(_)))
                && relative.starts_with("media"),
            "{}",
            tr("clipboard.error.invalid_media")
        );
        let mut path = self.data_dir.clone();
        for part in relative.components() {
            if let Component::Normal(part) = part {
                path.push(part);
            }
        }
        let root = self.data_dir.join("media");
        // A drive-prefixed component must not replace the trusted root on Windows.
        ensure!(
            path.starts_with(&root),
            "{}",
            tr("clipboard.error.invalid_media")
        );
        if path.exists() {
            let root = root.canonicalize()?;
            ensure!(
                path.canonicalize()?.starts_with(root),
                "{}",
                tr("clipboard.error.invalid_media")
            );
        }
        Ok(path)
    }

    pub fn write_content(&self, seq: i64, options: WriteOptions) -> Result<WriteContent> {
        let item = self.get(seq)?.context(tr("clipboard.error.item_missing"))?;
        Ok(match item.kind.as_str() {
            "image" if options.image_as_file => {
                let path = self.resolve_media(&item.content)?;
                ensure!(path.is_file(), "{}", tr("clipboard.error.invalid_media"));
                WriteContent::Files(vec![std::path::absolute(path)?])
            }
            "image" if options.plain_text => {
                WriteContent::Text(item.search_text.unwrap_or_default())
            }
            "image" => WriteContent::Image(self.resolve_media(&item.content)?),
            "files" => {
                let paths: Vec<PathBuf> = serde_json::from_str(&item.content)?;
                if options.files_as_paths || options.plain_text {
                    WriteContent::Text(
                        paths
                            .iter()
                            .map(|p| p.to_string_lossy())
                            .collect::<Vec<_>>()
                            .join("\r\n"),
                    )
                } else {
                    WriteContent::Files(paths)
                }
            }
            _ if !options.plain_text
                && item.sub_kind.as_deref() == Some("html")
                && item.raw_payload.is_some() =>
            {
                WriteContent::Html {
                    plain: item.content,
                    raw: item.raw_payload.unwrap_or_default(),
                }
            }
            _ if !options.plain_text
                && item.sub_kind.as_deref() == Some("rtf")
                && item.raw_payload.is_some() =>
            {
                WriteContent::Rtf {
                    plain: item.content,
                    raw: item.raw_payload.unwrap_or_default(),
                }
            }
            _ => WriteContent::Text(item.content),
        })
    }

    /// Transforms the item's plain text for one-off output without modifying stored history.
    pub fn write_transformed_text(
        &self,
        seq: i64,
        transform: TextTransform,
    ) -> Result<WriteContent> {
        let item = self.get(seq)?.context(tr("clipboard.error.item_missing"))?;
        ensure!(
            matches!(item.kind.as_str(), "text" | "html" | "rtf"),
            "{}",
            tr("clipboard.error.invalid_content")
        );
        let plain = if !item.content.is_empty() {
            item.content
        } else if item.sub_kind.as_deref() == Some("html") || item.kind == "html" {
            item.raw_payload
                .as_deref()
                .map(html_plain)
                .transpose()?
                .unwrap_or_default()
        } else if item.sub_kind.as_deref() == Some("rtf") || item.kind == "rtf" {
            item.raw_payload
                .as_deref()
                .map(rtf_plain)
                .transpose()?
                .unwrap_or_default()
        } else {
            item.content
        };
        Ok(WriteContent::Text(transform_text(&plain, transform)))
    }

    pub fn record_use(&self, seq: i64) -> Result<()> {
        let now = now();
        self.write_connection()?.execute("UPDATE clipboard_items SET use_count=use_count+1,updated_at=CASE WHEN ?2 THEN ?3 ELSE updated_at END,is_favorite=CASE WHEN ?4 THEN 1 ELSE is_favorite END WHERE seq=?1", params![seq,self.config.content.update_on_reuse,now,self.config.content.auto_favorite])?;
        self.changed();
        Ok(())
    }

    pub fn insert_text(&self, text: &str) -> Result<Option<i64>> {
        self.validate_text(text)?;
        self.save_capture(Captured {
            kind: "text".into(),
            sub_kind: Some(crate::content::sub_kind(text).into()),
            content: text.to_owned(),
            raw_payload: None,
            search_text: None,
            size: text.encode_utf16().count() as u64,
            dimensions: None,
            source: None,
        })
    }

    pub fn update_text(&self, seq: i64, text: &str) -> Result<()> {
        self.validate_text(text)?;
        let sensitive = is_sensitive(text);
        ensure!(
            !sensitive || self.config.sensitive.collect_secrets,
            "{}",
            tr("clipboard.error.sensitive_disabled")
        );
        let hash = content_hash("text", text);
        let mut connection = self.write_connection()?;
        self.ensure_index_ready(&mut connection)?;
        let transaction = connection.transaction()?;
        let duplicate: bool = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM clipboard_items WHERE content_hash=?1 AND seq<>?2)",
            params![hash, seq],
            |row| row.get(0),
        )?;
        ensure!(!duplicate, "{}", tr("clipboard.error.duplicate_item"));
        let affected = transaction.execute("UPDATE clipboard_items SET content=?2,sub_kind=?3,raw_payload=NULL,content_hash=?4,search_text=?5,summary=?6,size=?7,is_sensitive=?8,updated_at=?9,is_favorite=CASE WHEN ?10 THEN 1 ELSE is_favorite END WHERE seq=?1 AND kind='text'",params![seq,text,crate::content::sub_kind(text),hash,truncate_search_text(text),text.chars().take(240).collect::<String>(),text.encode_utf16().count() as i64,sensitive,now(),self.config.content.auto_favorite])?;
        ensure!(affected != 0, "{}", tr("clipboard.error.item_missing"));
        replace_item_chunks(&transaction, seq, text)?;
        transaction.commit()?;
        drop(connection);
        self.changed();
        Ok(())
    }

    fn validate_text(&self, text: &str) -> Result<()> {
        ensure!(
            !text.is_empty() && !text.contains('\0'),
            "{}",
            tr("clipboard.error.invalid_content")
        );
        let maximum = self.config.capture.max_text_mb;
        ensure!(
            maximum == 0
                || text.encode_utf16().count() as u64 * 2 <= u64::from(maximum) * 1024 * 1024,
            "{}",
            tr("clipboard.error.too_large")
        );
        Ok(())
    }

    pub fn set_favorite(&self, seq: i64, value: bool) -> Result<()> {
        if value {
            return self.set_flag(seq, "is_favorite", true);
        }
        let mut connection = self.write_connection()?;
        let transaction = connection.transaction()?;
        let affected = transaction.execute(
            "UPDATE clipboard_items SET is_favorite=0 WHERE seq=?1",
            [seq],
        )?;
        ensure!(affected != 0, "{}", tr("clipboard.error.item_missing"));
        transaction.execute(
            "DELETE FROM clipboard_favorite_groups WHERE item_seq=?1",
            [seq],
        )?;
        transaction.commit()?;
        drop(connection);
        self.changed();
        Ok(())
    }

    pub fn add_favorite_group(&self, seq: i64, group_id: &str) -> Result<()> {
        ensure!(
            !group_id.trim().is_empty(),
            "{}",
            tr("clipboard.error.invalid_group")
        );
        let mut connection = self.write_connection()?;
        let transaction = connection.transaction()?;
        let group_exists: bool = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM clipboard_groups WHERE id=?1)",
            [group_id],
            |row| row.get(0),
        )?;
        ensure!(group_exists, "{}", tr("clipboard.error.invalid_group"));
        let affected = transaction.execute(
            "UPDATE clipboard_items SET is_favorite=1 WHERE seq=?1",
            [seq],
        )?;
        ensure!(affected != 0, "{}", tr("clipboard.error.item_missing"));
        transaction.execute(
            "INSERT OR IGNORE INTO clipboard_favorite_groups(item_seq,group_id) VALUES(?1,?2)",
            params![seq, group_id],
        )?;
        transaction.commit()?;
        drop(connection);
        self.changed();
        Ok(())
    }

    pub fn remove_favorite_group(&self, seq: i64, group_id: &str) -> Result<()> {
        ensure!(
            !group_id.trim().is_empty(),
            "{}",
            tr("clipboard.error.invalid_group")
        );
        let mut connection = self.write_connection()?;
        let transaction = connection.transaction()?;
        let exists: bool = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM clipboard_items WHERE seq=?1)",
            [seq],
            |row| row.get(0),
        )?;
        ensure!(exists, "{}", tr("clipboard.error.item_missing"));
        // An explicit uncheck removes only the selected group, including a legacy match.
        let legacy = transaction.execute(
            "UPDATE clipboard_items SET group_id=NULL WHERE seq=?1 AND group_id=?2",
            params![seq, group_id],
        )?;
        let affected = transaction.execute(
            "DELETE FROM clipboard_favorite_groups WHERE item_seq=?1 AND group_id=?2",
            params![seq, group_id],
        )?;
        transaction.commit()?;
        drop(connection);
        if legacy + affected > 0 {
            self.changed();
        }
        Ok(())
    }
    pub fn set_pinned(&self, seq: i64, value: bool) -> Result<()> {
        self.set_flag(seq, "is_pinned", value)
    }
    fn set_flag(&self, seq: i64, column: &str, value: bool) -> Result<()> {
        let affected = self.write_connection()?.execute(
            &format!("UPDATE clipboard_items SET {column}=?2 WHERE seq=?1"),
            params![seq, value],
        )?;
        ensure!(affected != 0, "{}", tr("clipboard.error.item_missing"));
        self.changed();
        Ok(())
    }

    pub fn set_note(&self, seq: i64, note: &str) -> Result<()> {
        ensure!(
            note.len() <= 64 * 1024,
            "{}",
            tr("clipboard.error.too_large")
        );
        let affected = self.write_connection()?.execute("UPDATE clipboard_items SET note=?2,is_favorite=CASE WHEN ?3 THEN 1 ELSE is_favorite END WHERE seq=?1",params![seq,note,self.config.content.auto_favorite])?;
        ensure!(affected != 0, "{}", tr("clipboard.error.item_missing"));
        self.changed();
        Ok(())
    }

    pub fn set_group(&self, seq: i64, group_id: Option<&str>) -> Result<()> {
        let affected = self.write_connection()?.execute(
            "UPDATE clipboard_items SET group_id=?2 WHERE seq=?1",
            params![seq, group_id],
        )?;
        ensure!(affected != 0, "{}", tr("clipboard.error.item_missing"));
        self.changed();
        Ok(())
    }

    pub fn groups(&self) -> Result<Vec<ClipboardGroup>> {
        let connection = self.read_connection()?;
        let mut statement = connection.prepare("SELECT id,name,icon,is_hidden,sort_order FROM clipboard_groups ORDER BY sort_order,created_at,id")?;
        Ok(statement
            .query_map([], |row| {
                Ok(ClipboardGroup {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    icon: row.get(2)?,
                    is_hidden: row.get(3)?,
                    sort_order: row.get(4)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn save_group(&self, group: &ClipboardGroup) -> Result<()> {
        ensure!(
            !group.id.is_empty() && !group.name.trim().is_empty(),
            "{}",
            tr("clipboard.error.invalid_group")
        );
        self.write_connection()?.execute("INSERT INTO clipboard_groups(id,name,icon,is_hidden,sort_order,created_at,updated_at) VALUES(?1,?2,?3,?4,?5,?6,?6) ON CONFLICT(id) DO UPDATE SET name=excluded.name,icon=excluded.icon,is_hidden=excluded.is_hidden,sort_order=excluded.sort_order,updated_at=excluded.updated_at", params![group.id,group.name,group.icon,group.is_hidden,group.sort_order,now()])?;
        self.changed();
        Ok(())
    }

    pub fn create_group(&self, name: &str, icon: &str) -> Result<ClipboardGroup> {
        let group = ClipboardGroup {
            id: Uuid::new_v4().to_string(),
            name: name.to_owned(),
            icon: icon.to_owned(),
            is_hidden: false,
            sort_order: 0,
        };
        self.save_group(&group)?;
        Ok(group)
    }

    pub fn delete_group(&self, id: &str) -> Result<()> {
        self.write_connection()?
            .execute("DELETE FROM clipboard_groups WHERE id=?1", [id])?;
        self.changed();
        Ok(())
    }

    /// All selected rows are checked before deleting any, so a protected item aborts the whole request.
    pub fn delete(&self, seqs: &[i64], options: DeleteOptions) -> Result<usize> {
        let mut connection = self.write_connection()?;
        let transaction = connection.transaction()?;
        let mut images = HashSet::new();
        for seq in seqs {
            let flags = transaction
                .query_row(
                    "SELECT is_favorite,is_pinned,CASE WHEN kind='image' THEN content END FROM clipboard_items WHERE seq=?1",
                    [seq],
                    |row| {
                        Ok((
                            row.get::<_, bool>(0)?,
                            row.get::<_, bool>(1)?,
                            row.get::<_, Option<String>>(2)?,
                        ))
                    },
                )
                .optional()?;
            let Some((favorite, pinned, image)) = flags else {
                continue;
            };
            let policy =
                self.config
                    .content
                    .delete_policy(favorite, pinned, options.in_favorites_group);
            ensure!(
                policy != ClipboardDeletePolicy::Protected,
                "{}",
                tr("clipboard.error.protected_item")
            );
            ensure!(
                policy != ClipboardDeletePolicy::ConfirmationRequired || options.confirmed,
                "{}",
                tr("clipboard.error.confirm_delete")
            );
            if let Some(image) = image {
                images.insert(image);
            }
        }
        let mut count = 0;
        for seq in seqs {
            count += transaction.execute("DELETE FROM clipboard_items WHERE seq=?1", [seq])?;
        }
        let mut media_paths = Vec::new();
        if !images.is_empty() {
            let references = media_references(&transaction)?;
            for relative in images {
                if !references.contains(&media_reference_key(&relative)) {
                    media_paths.push(self.resolve_media(&relative)?);
                }
            }
        }
        transaction.commit()?;
        for path in media_paths {
            match path.symlink_metadata() {
                Ok(metadata) if metadata.is_file() => std::fs::remove_file(path)?,
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        drop(connection);
        if count > 0 {
            self.changed();
        }
        Ok(count)
    }

    pub fn cleanup(&self) -> Result<CleanupReport> {
        self.cleanup_with_orphan_scan(true)
    }

    pub(crate) fn cleanup_after_capture(&self) -> Result<CleanupReport> {
        self.cleanup_with_orphan_scan(false)
    }

    fn cleanup_with_orphan_scan(&self, scan_orphans_when_empty: bool) -> Result<CleanupReport> {
        let history = &self.config.history;
        if !scan_orphans_when_empty && history.retention_value == 0 && history.max_count == 0 {
            return Ok(CleanupReport::default());
        }
        let mut connection = self.write_connection()?;
        let transaction = connection.transaction()?;
        let current = Utc::now();
        let cutoff = match history.unit.as_str() {
            "hour" | "hours" => {
                current.checked_sub_signed(Duration::hours(history.retention_value as i64))
            }
            "day" | "days" => {
                current.checked_sub_signed(Duration::days(history.retention_value as i64))
            }
            "week" | "weeks" => {
                current.checked_sub_signed(Duration::weeks(history.retention_value as i64))
            }
            "month" | "months" => current.checked_sub_months(Months::new(history.retention_value)),
            _ => None,
        };
        // Unattended cleanup cannot satisfy interactive favorite/pin confirmation policies.
        let policy = &self.config.content;
        let allow_favorite = policy.delete_favorite_items
            && !policy.delete_favorite_items_confirm
            && !policy.delete_favorite_items_only_in_fav_group;
        let allow_pinned = policy.delete_pinned_items && !policy.delete_pinned_items_confirm;
        let mut report = CleanupReport::default();
        if history.retention_value > 0
            && let Some(cutoff) = cutoff
        {
            report.deleted_items += transaction.execute("DELETE FROM clipboard_items WHERE (is_favorite=0 OR ?2) AND (is_pinned=0 OR ?3) AND updated_at<?1", params![cutoff.to_rfc3339_opts(SecondsFormat::Millis,true),allow_favorite,allow_pinned])?;
        }
        if history.max_count > 0 {
            let total: i64 =
                transaction
                    .query_row("SELECT count(*) FROM clipboard_items", [], |row| row.get(0))?;
            let excess = (total - history.max_count as i64).max(0);
            if excess > 0 {
                report.deleted_items += transaction.execute("DELETE FROM clipboard_items WHERE seq IN(SELECT seq FROM clipboard_items WHERE (is_favorite=0 OR ?2) AND (is_pinned=0 OR ?3) ORDER BY updated_at ASC,seq ASC LIMIT ?1)", params![excess,allow_favorite,allow_pinned])?;
            }
        }
        transaction.commit()?;
        if scan_orphans_when_empty || report.deleted_items > 0 {
            report.deleted_media = self.clean_media_locked(&connection)?;
            db::checkpoint(&connection)?;
        }
        drop(connection);
        if report.deleted_items > 0 {
            self.changed();
        }
        Ok(report)
    }

    fn clean_media_locked(&self, connection: &Connection) -> Result<usize> {
        let references = media_references(connection)?;
        let mut deleted = 0;
        for folder in ["clipboard_images", "clipboard_icons"] {
            let directory = self.data_dir.join("media").join(folder);
            if !directory.is_dir() {
                continue;
            }
            for entry in std::fs::read_dir(directory)? {
                let entry = entry?;
                if !entry.file_type()?.is_file() {
                    continue;
                }
                let relative = format!("media/{folder}/{}", entry.file_name().to_string_lossy());
                if !references.contains(&media_reference_key(&relative)) {
                    std::fs::remove_file(entry.path())?;
                    deleted += 1;
                }
            }
        }
        Ok(deleted)
    }

    pub(crate) fn save_capture(&self, captured: Captured) -> Result<Option<i64>> {
        let mut connection = self.write_connection()?;
        let kind = captured.kind.clone();
        let seq = self.save_capture_locked(&mut connection, captured)?;
        drop(connection);
        if seq.is_some() {
            self.kind_changed(&kind);
        }
        Ok(seq)
    }

    fn save_capture_locked(
        &self,
        connection: &mut Connection,
        captured: Captured,
    ) -> Result<Option<i64>> {
        let search_text = captured.search_text.as_deref().unwrap_or(&captured.content);
        let sensitive = is_sensitive(&captured.content)
            || (captured.search_text.is_some()
                && search_text != captured.content
                && is_sensitive(search_text))
            || captured
                .raw_payload
                .as_deref()
                .and_then(|raw| std::str::from_utf8(raw).ok())
                .is_some_and(|raw| {
                    raw != captured.content && raw != search_text && is_sensitive(raw)
                });
        if sensitive && !self.config.sensitive.collect_secrets {
            return Ok(None);
        }
        self.ensure_index_ready(connection)?;
        let hash = content_hash(&captured.kind, &captured.content);
        let transaction = connection.transaction()?;
        let existing: Option<i64> = transaction
            .query_row(
                "SELECT seq FROM clipboard_items WHERE content_hash=?1 ORDER BY seq LIMIT 1",
                [&hash],
                |row| row.get(0),
            )
            .optional()?;
        let timestamp = now();
        let source_id = if let Some(source) = captured.source {
            let id = Uuid::new_v4().to_string();
            transaction.execute("INSERT INTO clipboard_apps(id,name,bundle_or_exe,icon_file,created_at,updated_at) VALUES(?1,?2,?3,?4,?5,?5) ON CONFLICT(bundle_or_exe) DO UPDATE SET name=excluded.name,icon_file=coalesce(clipboard_apps.icon_file,excluded.icon_file),updated_at=excluded.updated_at", params![id,source.name,source.executable,source.icon_file,timestamp])?;
            Some(transaction.query_row(
                "SELECT id FROM clipboard_apps WHERE bundle_or_exe=?1",
                [source.executable],
                |row| row.get::<_, String>(0),
            )?)
        } else {
            None
        };
        let seq = if let Some(seq) = existing {
            // Prefer the richest newly captured representation while retaining annotations and OCR.
            transaction.execute("UPDATE clipboard_items SET use_count=use_count+1,updated_at=CASE WHEN ?2 THEN ?3 ELSE updated_at END,source_app_id=coalesce(?4,source_app_id),raw_payload=coalesce(?5,raw_payload),sub_kind=CASE WHEN ?5 IS NOT NULL THEN ?6 ELSE sub_kind END,is_sensitive=max(is_sensitive,?7),is_favorite=CASE WHEN ?8 THEN 1 ELSE is_favorite END WHERE seq=?1", params![seq,self.config.content.update_on_reuse,timestamp,source_id,captured.raw_payload,captured.sub_kind,sensitive,self.config.content.auto_favorite])?;
            seq
        } else {
            let file_types = if captured.kind == "files" {
                let paths: Vec<PathBuf> = serde_json::from_str(&captured.content)?;
                let mut types: Vec<String> = paths
                    .iter()
                    .filter_map(|path| {
                        path.extension()
                            .map(|ext| ext.to_string_lossy().to_lowercase())
                    })
                    .collect();
                types.sort();
                types.dedup();
                Some(serde_json::to_string(&types)?)
            } else {
                None
            };
            transaction.execute("INSERT INTO clipboard_items(id,kind,sub_kind,source_app_id,content,raw_payload,content_hash,search_text,summary,file_types,size,width,height,is_sensitive,is_favorite,created_at,updated_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?16)", params![Uuid::new_v4().to_string(),captured.kind,captured.sub_kind,source_id,captured.content,captured.raw_payload,hash,truncate_search_text(search_text),search_text.chars().take(240).collect::<String>(),file_types,captured.size.min(i64::MAX as u64) as i64,captured.dimensions.map(|v|v.0),captured.dimensions.map(|v|v.1),sensitive,self.config.content.auto_favorite,timestamp])?;
            let seq = transaction.last_insert_rowid();
            if captured.kind == "text" && captured.content.len() > SEARCH_TEXT_LIMIT {
                replace_item_chunks(&transaction, seq, &captured.content)?;
            }
            record_last_known_seq(&transaction, seq)?;
            seq
        };
        transaction.commit()?;
        Ok(Some(seq))
    }

    pub(crate) fn set_ocr_text(&self, seq: i64, expected_content: &str, text: &str) -> Result<()> {
        let sensitive = is_sensitive(text);
        let connection = self.write_connection()?;
        if sensitive && !self.config.sensitive.collect_secrets {
            connection.execute("DELETE FROM clipboard_items WHERE seq=?1 AND content=?2 AND is_favorite=0 AND is_pinned=0",params![seq,expected_content])?;
            connection.execute(
                "UPDATE clipboard_items SET is_sensitive=1 WHERE seq=?1 AND content=?2",
                params![seq, expected_content],
            )?;
            self.clean_media_locked(&connection)?;
        } else {
            connection.execute("UPDATE clipboard_items SET search_text=?3,summary=?4,is_sensitive=?5 WHERE seq=?1 AND kind='image' AND content=?2",params![seq,expected_content,truncate_search_text(text),text.chars().take(240).collect::<String>(),sensitive])?;
        }
        drop(connection);
        self.kind_changed("image");
        Ok(())
    }

    pub(crate) fn save_image_capture(
        &self,
        bytes: &[u8],
        format: StoredImageFormat,
        dimensions: (u32, u32),
        source: Option<SourceApp>,
    ) -> Result<Option<i64>> {
        let relative = media_relative_path(bytes, format);
        let path = self.data_dir.join(&relative);
        // The writer mutex serializes file creation, row commit and media reclamation.
        let mut connection = self.write_connection()?;
        std::fs::create_dir_all(path.parent().context(tr("clipboard.error.invalid_media"))?)?;
        if !path.exists() {
            write_media_atomic(&path, bytes)?;
        }
        let sub_kind = (format != StoredImageFormat::Png).then(|| format.sub_kind().to_owned());
        let seq = self.save_capture_locked(
            &mut connection,
            Captured {
                kind: "image".into(),
                sub_kind,
                content: relative,
                raw_payload: None,
                search_text: Some(String::new()),
                size: bytes.len() as u64,
                dimensions: Some(dimensions),
                source,
            },
        )?;
        drop(connection);
        if seq.is_some() {
            self.kind_changed("image");
        }
        Ok(seq)
    }

    #[cfg(test)]
    pub(crate) fn save_png_capture(
        &self,
        bytes: &[u8],
        dimensions: (u32, u32),
        source: Option<SourceApp>,
    ) -> Result<Option<i64>> {
        self.save_image_capture(bytes, StoredImageFormat::Png, dimensions, source)
    }

    pub(crate) fn source_icon(&self, executable: &str) -> Result<Option<String>> {
        Ok(self
            .read_connection()?
            .query_row(
                "SELECT icon_file FROM clipboard_apps WHERE bundle_or_exe=?1",
                [executable],
                |row| row.get(0),
            )
            .optional()?
            .flatten())
    }

    pub(crate) fn source_excluded(
        &self,
        executable: &str,
        excluded_ids: &[String],
    ) -> Result<bool> {
        if excluded_ids.is_empty() {
            return Ok(false);
        }
        let id: Option<String> = self
            .read_connection()?
            .query_row(
                "SELECT id FROM clipboard_apps WHERE bundle_or_exe=?1",
                [executable],
                |row| row.get(0),
            )
            .optional()?;
        Ok(id.is_some_and(|id| {
            excluded_ids
                .iter()
                .any(|excluded| excluded.eq_ignore_ascii_case(&id))
        }))
    }

    pub(crate) fn save_source_icon(&self, source: &SourceApp, bytes: &[u8]) -> Result<String> {
        let connection = self.write_connection()?;
        let relative = format!("media/clipboard_icons/{}.png", Uuid::new_v4());
        let path = self.data_dir.join(&relative);
        std::fs::create_dir_all(path.parent().context(tr("clipboard.error.invalid_media"))?)?;
        std::fs::write(path, bytes)?;
        connection.execute("INSERT INTO clipboard_apps(id,name,bundle_or_exe,icon_file,created_at,updated_at) VALUES(?1,?2,?3,?4,?5,?5) ON CONFLICT(bundle_or_exe) DO UPDATE SET icon_file=excluded.icon_file,updated_at=excluded.updated_at",params![Uuid::new_v4().to_string(),source.name,source.executable,relative,now()])?;
        Ok(relative)
    }
}

pub(crate) fn media_relative_path(bytes: &[u8], format: StoredImageFormat) -> String {
    let png = image_relative_path(bytes);
    match format {
        StoredImageFormat::Png => png,
        other => format!(
            "{}.{}",
            png.strip_suffix(".png").unwrap_or(&png),
            other.extension()
        ),
    }
}

fn media_reference_key(relative: &str) -> String {
    relative.replace('\\', "/").to_lowercase()
}

fn media_references(connection: &Connection) -> Result<HashSet<String>> {
    let mut statement = connection.prepare(
        "SELECT content FROM clipboard_items WHERE kind='image'
         UNION ALL SELECT icon_file FROM clipboard_apps
         UNION ALL SELECT icon_file FROM file_type_icons
         UNION ALL SELECT image_rel_path FROM pin_records",
    )?;
    let mut references = HashSet::new();
    for relative in statement.query_map([], |row| row.get::<_, Option<String>>(0))? {
        if let Some(relative) = relative? {
            references.insert(media_reference_key(&relative));
        }
    }
    Ok(references)
}

fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn write_media_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let temporary = path.with_extension(format!("{}.tmp", Uuid::new_v4()));
    let result = (|| -> Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temporary, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

fn item_from_row(row: &Row<'_>) -> rusqlite::Result<ClipboardItem> {
    Ok(ClipboardItem {
        seq: row.get(0)?,
        id: row.get(1)?,
        kind: row.get(2)?,
        sub_kind: row.get(3)?,
        group_id: row.get(4)?,
        group_ids: Vec::new(),
        source_app_id: row.get(5)?,
        content: row.get(6)?,
        raw_payload: row.get(7)?,
        search_text: row.get(8)?,
        summary: row.get(9)?,
        size: row.get(10)?,
        width: row.get(11)?,
        height: row.get(12)?,
        use_count: row.get(13)?,
        is_favorite: row.get(14)?,
        is_pinned: row.get(15)?,
        is_sensitive: row.get(16)?,
        note: row.get(17)?,
        image_tags: row.get(21)?,
        created_at: row.get(18)?,
        updated_at: row.get(19)?,
        source_app_name: row.get(20)?,
    })
}

fn attach_group_ids(connection: &Connection, items: &mut [ClipboardItem]) -> Result<()> {
    if items.is_empty() {
        return Ok(());
    }
    let mut seqs = Vec::with_capacity(items.len());
    for item in items.iter_mut() {
        item.group_ids.clear();
        if let Some(group_id) = &item.group_id {
            item.group_ids.push(group_id.clone());
        }
        seqs.push(item.seq);
    }
    let mut by_seq: HashMap<i64, Vec<String>> = HashMap::new();
    for chunk in seqs.chunks(128) {
        let placeholders = vec!["?"; chunk.len()].join(",");
        let sql = format!(
            "SELECT fg.item_seq, fg.group_id
             FROM clipboard_favorite_groups fg
             LEFT JOIN clipboard_groups g ON g.id=fg.group_id
             WHERE fg.item_seq IN ({placeholders})
             ORDER BY fg.item_seq, coalesce(g.sort_order, 0), coalesce(g.created_at, ''), fg.group_id"
        );
        let mut statement = connection.prepare(&sql)?;
        let mut rows = statement.query(params_from_iter(chunk.iter().copied()))?;
        while let Some(row) = rows.next()? {
            let seq: i64 = row.get(0)?;
            let group_id: String = row.get(1)?;
            by_seq.entry(seq).or_default().push(group_id);
        }
    }
    for item in items.iter_mut() {
        if let Some(favorite_groups) = by_seq.remove(&item.seq) {
            for group_id in favorite_groups {
                if !item.group_ids.contains(&group_id) {
                    item.group_ids.push(group_id);
                }
            }
        }
    }
    Ok(())
}

fn floor_char_boundary(text: &str, index: usize) -> usize {
    let mut end = index.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    end
}

fn retreat_chars(text: &str, byte_end: usize, max_chars: usize) -> usize {
    if max_chars == 0 {
        return byte_end;
    }
    text[..byte_end]
        .char_indices()
        .rev()
        .nth(max_chars - 1)
        .map_or(0, |(idx, _)| idx)
}

fn overflow_text_chunks(content: &str) -> Vec<&str> {
    if content.len() <= SEARCH_TEXT_LIMIT {
        return Vec::new();
    }
    let first_end = floor_char_boundary(content, SEARCH_TEXT_LIMIT);
    if first_end >= content.len() {
        return Vec::new();
    }
    let mut chunks = Vec::new();
    let mut prev_end = first_end;
    while prev_end < content.len() {
        let start = retreat_chars(content, prev_end, CHUNK_OVERLAP_CHARS);
        let target = prev_end.saturating_add(CHUNK_STEP_BYTES).min(content.len());
        let mut end = floor_char_boundary(content, target);
        if end <= prev_end {
            end = content[prev_end..]
                .chars()
                .next()
                .map_or(content.len(), |ch| prev_end + ch.len_utf8());
        }
        chunks.push(&content[start..end]);
        prev_end = end;
    }
    chunks
}

fn long_text_tables_exist(connection: &Connection) -> Result<bool> {
    let count: i64 = connection.query_row(
        "SELECT count(*) FROM sqlite_master
         WHERE name IN ('clipboard_text_chunks','clipboard_text_chunks_fts','clipboard_text_index_meta')",
        [],
        |row| row.get(0),
    )?;
    Ok(count == 3)
}

fn read_meta_i64(connection: &Connection, key: &str) -> Result<Option<i64>> {
    let raw: Option<String> = connection
        .query_row(
            "SELECT value FROM clipboard_text_index_meta WHERE key=?1",
            [key],
            |row| row.get(0),
        )
        .optional()?;
    Ok(raw.and_then(|value| value.parse::<i64>().ok()))
}

fn write_meta_i64(connection: &Connection, key: &str, value: i64) -> Result<()> {
    connection.execute(
        "INSERT INTO clipboard_text_index_meta(key, value) VALUES(?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        params![key, value.to_string()],
    )?;
    Ok(())
}

fn record_last_known_seq(connection: &Connection, seq: i64) -> Result<()> {
    connection.execute(
        "INSERT INTO clipboard_text_index_meta(key, value) VALUES(?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = CASE
             WHEN CAST(excluded.value AS INTEGER) > CAST(clipboard_text_index_meta.value AS INTEGER)
             THEN excluded.value
             ELSE clipboard_text_index_meta.value
         END",
        params![META_LAST_KNOWN_SEQ, seq.to_string()],
    )?;
    Ok(())
}

fn ensure_long_text_index(connection: &mut Connection) -> Result<bool> {
    if long_text_tables_exist(connection)? {
        let actual_max: i64 = connection.query_row(
            "SELECT coalesce(max(seq), 0) FROM clipboard_items",
            [],
            |row| row.get(0),
        )?;
        let last_known = read_meta_i64(connection, META_LAST_KNOWN_SEQ)?;
        let done = read_meta_i64(connection, META_BACKFILL_DONE)?;
        if let (Some(last_known), Some(done)) = (last_known, done)
            && actual_max <= last_known
        {
            return Ok(done != 0);
        }
    }
    let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute_batch(LONG_TEXT_INDEX_SCHEMA)?;
    let actual_max: i64 = tx.query_row(
        "SELECT coalesce(max(seq), 0) FROM clipboard_items",
        [],
        |row| row.get(0),
    )?;
    let last_known = read_meta_i64(&tx, META_LAST_KNOWN_SEQ)?;
    let done = match last_known {
        None => {
            let empty = actual_max == 0;
            write_meta_i64(&tx, META_BACKFILL_CURSOR, 0)?;
            write_meta_i64(&tx, META_BACKFILL_TARGET, actual_max)?;
            write_meta_i64(&tx, META_BACKFILL_DONE, i64::from(empty))?;
            write_meta_i64(&tx, META_LAST_KNOWN_SEQ, actual_max)?;
            empty
        }
        Some(prev_known) if actual_max > prev_known => {
            let was_done = read_meta_i64(&tx, META_BACKFILL_DONE)?.unwrap_or(0) != 0;
            let cursor = if was_done {
                prev_known
            } else {
                read_meta_i64(&tx, META_BACKFILL_CURSOR)?.unwrap_or(0)
            };
            let target = read_meta_i64(&tx, META_BACKFILL_TARGET)?
                .unwrap_or(0)
                .max(actual_max);
            write_meta_i64(&tx, META_BACKFILL_CURSOR, cursor)?;
            write_meta_i64(&tx, META_BACKFILL_TARGET, target)?;
            write_meta_i64(&tx, META_BACKFILL_DONE, 0)?;
            write_meta_i64(&tx, META_LAST_KNOWN_SEQ, actual_max)?;
            false
        }
        Some(_) => read_meta_i64(&tx, META_BACKFILL_DONE)?.unwrap_or(0) != 0,
    };
    tx.commit()?;
    Ok(done)
}

fn replace_item_chunks(connection: &Connection, seq: i64, content: &str) -> Result<()> {
    connection.execute("DELETE FROM clipboard_text_chunks WHERE item_seq=?1", [seq])?;
    let chunks = overflow_text_chunks(content);
    if chunks.is_empty() {
        return Ok(());
    }
    let mut stmt = connection.prepare_cached(
        "INSERT INTO clipboard_text_chunks(item_seq, chunk_index, chunk_text) VALUES(?1, ?2, ?3)",
    )?;
    for (index, chunk) in chunks.into_iter().enumerate() {
        stmt.execute(params![seq, (index + 1) as i64, chunk])?;
    }
    Ok(())
}

fn query_filter(query: &ClipboardQuery, long_text: LongTextSearchState) -> (String, Vec<Value>) {
    let mut filters = vec!["1=1".to_owned()];
    let mut values = Vec::new();
    if let Some(kind) = &query.kind {
        filters.push("i.kind=?".into());
        values.push(Value::Text(kind.clone()));
    }
    if query.favorites_only {
        filters.push("i.is_favorite=1".into());
    }
    if let Some(group) = &query.group_id {
        filters.push(
            "(i.group_id=? OR EXISTS(SELECT 1 FROM clipboard_favorite_groups fg WHERE fg.item_seq=i.seq AND fg.group_id=?))"
                .into(),
        );
        values.push(Value::Text(group.clone()));
        values.push(Value::Text(group.clone()));
    }
    if !query.text.is_empty() {
        if query.text.chars().count() >= 3 {
            let fts_term = format!("\"{}\"", query.text.replace('"', "\"\""));
            match long_text {
                LongTextSearchState::Unavailable => {
                    filters.push(
                        "(i.seq IN(SELECT rowid FROM clipboard_items_fts WHERE clipboard_items_fts MATCH ?) \
                         OR (i.kind='text' AND length(CAST(i.content AS BLOB))>? AND instr(lower(i.content),lower(?))>0))"
                            .into(),
                    );
                    values.push(Value::Text(fts_term));
                    values.push(Value::Integer(SEARCH_TEXT_LIMIT as i64));
                    values.push(Value::Text(query.text.clone()));
                }
                LongTextSearchState::IndexedOnly => {
                    filters.push(
                        "(i.seq IN(SELECT rowid FROM clipboard_items_fts WHERE clipboard_items_fts MATCH ?) \
                         OR i.seq IN(SELECT item_seq FROM clipboard_text_chunks WHERE chunk_id IN(\
                             SELECT rowid FROM clipboard_text_chunks_fts WHERE clipboard_text_chunks_fts MATCH ?)))"
                            .into(),
                    );
                    values.push(Value::Text(fts_term.clone()));
                    values.push(Value::Text(fts_term));
                }
                LongTextSearchState::WithUnindexedRange { after_seq, max_seq } => {
                    filters.push(
                        "(i.seq IN(SELECT rowid FROM clipboard_items_fts WHERE clipboard_items_fts MATCH ?) \
                         OR i.seq IN(SELECT item_seq FROM clipboard_text_chunks WHERE chunk_id IN(\
                             SELECT rowid FROM clipboard_text_chunks_fts WHERE clipboard_text_chunks_fts MATCH ?)) \
                         OR (i.seq>? AND i.seq<=? AND i.kind='text' AND length(CAST(i.content AS BLOB))>? AND instr(lower(i.content),lower(?))>0))"
                            .into(),
                    );
                    values.push(Value::Text(fts_term.clone()));
                    values.push(Value::Text(fts_term));
                    values.push(Value::Integer(after_seq));
                    values.push(Value::Integer(max_seq));
                    values.push(Value::Integer(SEARCH_TEXT_LIMIT as i64));
                    values.push(Value::Text(query.text.clone()));
                }
            }
            if let Some(filter) = filters.last_mut() {
                *filter = format!(
                    "({filter} OR i.seq IN(SELECT item_seq FROM clipboard_image_tags WHERE instr(lower(tags_text),lower(?))>0))"
                );
                values.push(Value::Text(query.text.clone()));
            }
        } else {
            match long_text {
                LongTextSearchState::Unavailable => {
                    filters.push(
                        "(instr(lower(coalesce(i.search_text,'')),lower(?))>0 \
                         OR instr(lower(coalesce(i.note,'')),lower(?))>0 \
                         OR (i.kind='text' AND length(CAST(i.content AS BLOB))>? AND instr(lower(i.content),lower(?))>0))"
                            .into(),
                    );
                    values.extend([
                        Value::Text(query.text.clone()),
                        Value::Text(query.text.clone()),
                        Value::Integer(SEARCH_TEXT_LIMIT as i64),
                        Value::Text(query.text.clone()),
                    ]);
                }
                LongTextSearchState::IndexedOnly => {
                    filters.push(
                        "(instr(lower(coalesce(i.search_text,'')),lower(?))>0 \
                         OR instr(lower(coalesce(i.note,'')),lower(?))>0 \
                         OR i.seq IN(SELECT item_seq FROM clipboard_text_chunks WHERE instr(lower(chunk_text),lower(?))>0))"
                            .into(),
                    );
                    values.extend([
                        Value::Text(query.text.clone()),
                        Value::Text(query.text.clone()),
                        Value::Text(query.text.clone()),
                    ]);
                }
                LongTextSearchState::WithUnindexedRange { after_seq, max_seq } => {
                    filters.push(
                        "(instr(lower(coalesce(i.search_text,'')),lower(?))>0 \
                         OR instr(lower(coalesce(i.note,'')),lower(?))>0 \
                         OR i.seq IN(SELECT item_seq FROM clipboard_text_chunks WHERE instr(lower(chunk_text),lower(?))>0) \
                         OR (i.seq>? AND i.seq<=? AND i.kind='text' AND length(CAST(i.content AS BLOB))>? AND instr(lower(i.content),lower(?))>0))"
                            .into(),
                    );
                    values.extend([
                        Value::Text(query.text.clone()),
                        Value::Text(query.text.clone()),
                        Value::Text(query.text.clone()),
                        Value::Integer(after_seq),
                        Value::Integer(max_seq),
                        Value::Integer(SEARCH_TEXT_LIMIT as i64),
                        Value::Text(query.text.clone()),
                    ]);
                }
            }
            if let Some(filter) = filters.last_mut() {
                *filter = format!(
                    "({filter} OR i.seq IN(SELECT item_seq FROM clipboard_image_tags WHERE instr(lower(tags_text),lower(?))>0))"
                );
                values.push(Value::Text(query.text.clone()));
            }
        }
    }
    (filters.join(" AND "), values)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recent_prefix_matches_full_order_for_ties_pins_and_rare_kinds() {
        let dir = std::env::temp_dir().join(format!("orbment-order-{}", Uuid::new_v4()));
        let store = ClipboardStore::open(&dir, &ClipboardConfig::default()).unwrap();
        store.write_connection().unwrap().execute_batch(
            "WITH RECURSIVE t(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM t WHERE n<900)
            INSERT INTO clipboard_items(id,kind,content,content_hash,search_text,is_pinned,created_at,updated_at)
            SELECT n,CASE WHEN n<=20 THEN 'image' ELSE 'text' END,
            'item'||n,'hash'||n,'search'||n,n%157=0,'2026-01-01','2026-01-02' FROM t;").unwrap();
        for (kind, limit) in [("text", 32), ("image", 12), ("image", 32), ("files", 32)] {
            let query = ClipboardQuery {
                kind: Some(kind.into()),
                limit,
                ..Default::default()
            };
            let ids =
                |rows: Vec<ClipboardItem>| rows.into_iter().map(|it| it.seq).collect::<Vec<_>>();
            assert_eq!(
                ids(store.query(&query).unwrap()),
                ids(store.query_page(&query, false).unwrap())
            );
        }
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn credentials_stay_out_of_new_history_until_collection_is_enabled() {
        let data_dir =
            std::env::temp_dir().join(format!("orbment-clipboard-secret-{}", Uuid::new_v4()));
        let mut config = ClipboardConfig::default();
        let sample = "api_key=synthetic-test-value";
        let store = ClipboardStore::open(&data_dir, &config).unwrap();
        assert!(store.insert_text(sample).unwrap().is_none());
        assert_eq!(store.count(&ClipboardQuery::default()).unwrap(), 0);
        drop(store);

        config.sensitive.collect_secrets = true;
        let store = ClipboardStore::open(&data_dir, &config).unwrap();
        let seq = store.insert_text(sample).unwrap().unwrap();
        let item = store.get(seq).unwrap().unwrap();
        assert!(item.is_sensitive);
        assert_eq!(item.content, sample);
        drop(store);
        std::fs::remove_dir_all(data_dir).unwrap();
    }

    #[test]
    fn cancelling_popup_sql_leaves_normal_reads_and_next_search_intact() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let dir = std::env::temp_dir().join(format!("orbment-search-{}", Uuid::new_v4()));
        let store = ClipboardStore::open(&dir, &ClipboardConfig::default()).unwrap();
        let seq = store.insert_text("synthetic").unwrap().unwrap();
        let cancel = Arc::new(AtomicBool::new(true));
        let flag = cancel.clone();
        let reader = store
            .popup_reader(move || flag.load(Ordering::Acquire))
            .unwrap();
        let sql = "WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<5000)
                   SELECT max(x) FROM n";
        let scan = || {
            reader
                .read_connection()
                .unwrap()
                .query_row(sql, [], |row| row.get::<_, i64>(0))
        };
        assert_eq!(
            scan().unwrap_err().sqlite_error_code(),
            Some(rusqlite::ErrorCode::OperationInterrupted)
        );
        assert_eq!(store.get(seq).unwrap().unwrap().content, "synthetic");
        cancel.store(false, Ordering::Release);
        assert_eq!(scan().unwrap(), 5000);
        drop(reader);
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rich_capture_checks_distinct_search_and_raw_text() {
        let store = media_store();
        for (search, raw) in [
            ("plain", "api_key=synthetic-test-value"),
            ("api_key=synthetic-test-value", "plain"),
        ] {
            let item = Captured {
                kind: "text".into(),
                sub_kind: Some("html".into()),
                content: "plain".into(),
                raw_payload: Some(raw.as_bytes().to_vec()),
                search_text: Some(search.into()),
                size: 5,
                dimensions: None,
                source: None,
            };
            assert!(store.save_capture(item).unwrap().is_none());
        }
        let text = "normal content ".repeat(8192);
        let seq = store.insert_text(&text).unwrap().unwrap();
        let item = store.get(seq).unwrap().unwrap();
        assert_eq!(item.search_text.unwrap(), truncate_search_text(&text));
        assert_eq!(item.content, text);
    }

    #[test]
    fn queries_read_committed_wal_data_while_the_writer_is_busy() {
        let data_dir =
            std::env::temp_dir().join(format!("orbment-clipboard-wal-{}", Uuid::new_v4()));
        let store = ClipboardStore::open(&data_dir, &ClipboardConfig::default()).unwrap();
        let seq = store.insert_text("committed text").unwrap().unwrap();
        let group = store.create_group("group", "").unwrap();
        let mut writer = store.write_connection().unwrap();
        let transaction = writer.transaction().unwrap();
        transaction
            .execute(
                "UPDATE clipboard_items SET content='uncommitted text' WHERE seq=?1",
                [seq],
            )
            .unwrap();
        let reader_store = store.clone();
        let (sender, receiver) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            let result = (|| -> Result<_> {
                Ok((
                    reader_store.get(seq)?.unwrap().content,
                    reader_store.latest()?.unwrap().seq,
                    reader_store.query(&ClipboardQuery::default())?.len(),
                    reader_store.count(&ClipboardQuery::default())?,
                    reader_store
                        .groups()?
                        .into_iter()
                        .map(|g| g.id)
                        .collect::<Vec<_>>(),
                    reader_store.source_icon("unknown.exe")?,
                    reader_store.source_excluded("unknown.exe", &["excluded".into()])?,
                ))
            })();
            let _ = sender.send(result);
        });
        let result = receiver.recv_timeout(std::time::Duration::from_secs(5));
        // Always release the writer before joining, even if a shared-lock regression times out.
        transaction.commit().unwrap();
        drop(writer);
        reader.join().unwrap();
        let committed = store.get(seq).unwrap().unwrap().content;
        assert!(
            store
                .read_connection()
                .unwrap()
                .execute("DELETE FROM clipboard_items", [])
                .is_err()
        );
        drop(store);
        std::fs::remove_dir_all(data_dir).unwrap();
        assert_eq!(
            result.unwrap().unwrap(),
            (
                "committed text".into(),
                seq,
                1,
                1,
                vec![group.id],
                None,
                false
            )
        );
        assert_eq!(committed, "uncommitted text");
    }

    fn media_store() -> ClipboardStore {
        let mut connection = Connection::open_in_memory().unwrap();
        db::initialize(&mut connection).unwrap();
        image_tags::ensure_tables(&connection).unwrap();
        let connection = Arc::new(Mutex::new(connection));
        let mut config = ClipboardConfig::default();
        config.content.delete_confirm = false;
        ClipboardStore {
            write_connection: connection.clone(),
            read_connection: connection,
            data_dir: std::env::temp_dir()
                .join(format!("orbment-clipboard-media-{}", Uuid::new_v4())),
            config: Arc::new(config),
            on_change: Arc::new(Mutex::new(None)),
            index_state: Arc::new(LongTextIndexState::default()),
        }
    }

    fn write_test_media(store: &ClipboardStore, folder: &str, name: &str) -> PathBuf {
        let directory = store.data_dir.join("media").join(folder);
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join(name);
        std::fs::write(&path, b"image").unwrap();
        path
    }

    fn insert_test_image(store: &ClipboardStore, relative: &str) -> i64 {
        store
            .save_capture(Captured {
                kind: "image".into(),
                sub_kind: None,
                content: relative.into(),
                raw_payload: None,
                search_text: Some(String::new()),
                size: 5,
                dimensions: None,
                source: None,
            })
            .unwrap()
            .unwrap()
    }

    #[test]
    fn png_capture_returns_the_committed_sequence_and_reuses_media_and_ocr() {
        let store = media_store();
        let bytes = b"captured image";
        let seq = store
            .save_png_capture(bytes, (12, 34), None)
            .unwrap()
            .unwrap();
        let item = store.get(seq).unwrap().unwrap();
        assert_eq!(item.kind, "image");
        assert_eq!(item.content, image_relative_path(bytes));
        assert_eq!((item.width, item.height), (Some(12), Some(34)));
        assert_eq!(item.size, Some(bytes.len() as i64));
        let path = store.data_dir.join(&item.content);
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        store
            .set_ocr_text(seq, &item.content, "recognized text")
            .unwrap();

        assert_eq!(
            store.save_png_capture(bytes, (12, 34), None).unwrap(),
            Some(seq)
        );
        let reused = store.get(seq).unwrap().unwrap();
        assert_eq!(reused.use_count, item.use_count + 1);
        assert_eq!(reused.search_text.as_deref(), Some("recognized text"));
        assert_eq!(store.count(&ClipboardQuery::default()).unwrap(), 1);
        assert_eq!(
            std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
            1
        );
        std::fs::remove_dir_all(&store.data_dir).unwrap();
    }

    #[test]
    fn original_image_formats_deduplicate_by_raw_bytes_copy_as_file_and_clean_up() {
        let store = media_store();
        let gif_bytes = b"GIF89a-synthetic-animated-payload";
        let jpg_bytes = b"\xff\xd8\xff\xe0-synthetic-jpeg-payload";
        let webp_bytes = b"RIFF\x10\x00\x00\x00WEBPVP8L-synthetic";

        let gif_seq = store
            .save_image_capture(gif_bytes, StoredImageFormat::Gif, (16, 12), None)
            .unwrap()
            .unwrap();
        let jpg_seq = store
            .save_image_capture(jpg_bytes, StoredImageFormat::Jpeg, (20, 10), None)
            .unwrap()
            .unwrap();
        let webp_seq = store
            .save_image_capture(webp_bytes, StoredImageFormat::WebP, (8, 8), None)
            .unwrap()
            .unwrap();

        let gif_item = store.get(gif_seq).unwrap().unwrap();
        let jpg_item = store.get(jpg_seq).unwrap().unwrap();
        let webp_item = store.get(webp_seq).unwrap().unwrap();
        assert!(gif_item.content.ends_with(".gif"));
        assert_eq!(gif_item.sub_kind.as_deref(), Some("gif"));
        assert!(jpg_item.content.ends_with(".jpg"));
        assert_eq!(jpg_item.sub_kind.as_deref(), Some("jpeg"));
        assert!(webp_item.content.ends_with(".webp"));
        assert_eq!(webp_item.sub_kind.as_deref(), Some("webp"));

        // Re-capturing identical GIF bytes deduplicates to the same row and single file.
        assert_eq!(
            store
                .save_image_capture(gif_bytes, StoredImageFormat::Gif, (16, 12), None)
                .unwrap(),
            Some(gif_seq)
        );
        assert_eq!(store.get(gif_seq).unwrap().unwrap().use_count, 2);
        let media_dir = store.data_dir.join("media").join("clipboard_images");
        assert_eq!(std::fs::read_dir(&media_dir).unwrap().count(), 3);

        // Copy as original file yields CF_HDROP payload pointing to the stored GIF file.
        let WriteContent::Files(files) = store
            .write_content(
                gif_seq,
                WriteOptions {
                    image_as_file: true,
                    ..Default::default()
                },
            )
            .unwrap()
        else {
            panic!("expected file copy for image_as_file");
        };
        assert_eq!(files.len(), 1);
        assert!(files[0].is_absolute());
        assert_eq!(files[0].extension().and_then(|e| e.to_str()), Some("gif"));
        assert_eq!(std::fs::read(&files[0]).unwrap(), gif_bytes);

        // Deleting items reclaims all non-PNG original files.
        assert_eq!(
            store
                .delete(&[gif_seq, jpg_seq, webp_seq], DeleteOptions::default())
                .unwrap(),
            3
        );
        assert_eq!(std::fs::read_dir(&media_dir).unwrap().count(), 0);
        std::fs::remove_dir_all(&store.data_dir).unwrap();
    }

    #[test]
    fn media_resolution_uses_native_separators_for_mixed_database_paths() {
        let store = media_store();
        write_test_media(&store, "clipboard_images", "existing.png");
        for name in ["existing.png", "missing.png"] {
            let expected = store
                .data_dir
                .join("media")
                .join("clipboard_images")
                .join(name);
            for relative in [
                format!("media/clipboard_images/{name}"),
                format!(r"media\clipboard_images\{name}"),
                format!(r"media/clipboard_images\{name}"),
                format!(r"media\clipboard_images/{name}"),
            ] {
                let resolved = store.resolve_media(&relative).unwrap();
                assert_eq!(resolved.as_os_str(), expected.as_os_str(), "{relative}");
            }
        }
        std::fs::remove_dir_all(&store.data_dir).unwrap();
    }

    #[test]
    fn media_resolution_rejects_absolute_and_traversal_paths() {
        let store = media_store();
        for relative in [
            "",
            "../outside.png",
            "media/../outside.png",
            r"media\..\outside.png",
            r"media/clipboard_images\..\..\outside.png",
            "/media/clipboard_images/image.png",
            r"\media\clipboard_images\image.png",
            "C:/media/clipboard_images/image.png",
            r"\\server\media\clipboard_images\image.png",
            "other/image.png",
        ] {
            assert!(store.resolve_media(relative).is_err(), "{relative}");
        }
        #[cfg(windows)]
        for relative in [
            "media/C:/outside.png",
            r"media\C:outside.png",
            r"media\clipboard_images/C:outside.png",
        ] {
            assert!(store.resolve_media(relative).is_err(), "{relative}");
        }
    }

    #[test]
    fn cleanup_preserves_normalized_references_from_every_media_table() {
        let store = media_store();
        let retained = [
            write_test_media(&store, "clipboard_images", "item.png"),
            write_test_media(&store, "clipboard_icons", "app.png"),
            write_test_media(&store, "clipboard_icons", "filetype.png"),
            write_test_media(&store, "clipboard_images", "pin.png"),
        ];
        let orphans = [
            write_test_media(&store, "clipboard_images", "orphan.png"),
            write_test_media(&store, "clipboard_icons", "orphan.png"),
        ];
        insert_test_image(&store, r"MEDIA\CLIPBOARD_IMAGES\ITEM.PNG");
        store
            .insert_text("media/clipboard_images/orphan.png")
            .unwrap();
        store
            .write_connection()
            .unwrap()
            .execute_batch(
                r"INSERT INTO clipboard_apps(id,name,icon_file,created_at,updated_at)
                  VALUES('app','app','MEDIA\CLIPBOARD_ICONS\APP.PNG','t','t'),
                        ('no-icon','no-icon',NULL,'t','t');
                  INSERT INTO file_type_icons(cache_key,icon_file,created_at,updated_at)
                  VALUES('png','media\clipboard_icons/FILETYPE.PNG','t','t');
                  INSERT INTO pin_records(id,pin_kind,image_rel_path,pos_x,pos_y,width,height,created_at)
                  VALUES('pin','image','media/clipboard_images\PIN.PNG',0,0,1,1,'t'),
                        ('text-pin','text',NULL,0,0,1,1,'t');",
            )
            .unwrap();

        let report = store.cleanup().unwrap();
        assert_eq!(report.deleted_items, 0);
        assert_eq!(report.deleted_media, orphans.len());
        for path in retained {
            assert!(path.is_file(), "{}", path.display());
        }
        for path in orphans {
            assert!(!path.exists(), "{}", path.display());
        }
        std::fs::remove_dir_all(&store.data_dir).unwrap();
    }

    #[test]
    fn cleanup_after_capture_skips_orphan_scan_when_empty_but_reclaims_deleted_media() {
        let mut store = media_store();
        let mut config = (*store.config).clone();
        config.history.max_count = 1;
        store.config = Arc::new(config);
        let active = write_test_media(&store, "clipboard_images", "active.png");
        let orphan = write_test_media(&store, "clipboard_images", "orphan.png");
        insert_test_image(&store, "media/clipboard_images/active.png");

        let idle = store.cleanup_after_capture().unwrap();
        assert_eq!(idle.deleted_items, 0);
        assert_eq!(idle.deleted_media, 0);
        assert!(active.is_file());
        assert!(orphan.is_file());

        let full = store.cleanup().unwrap();
        assert_eq!(full.deleted_items, 0);
        assert_eq!(full.deleted_media, 1);
        assert!(active.is_file());
        assert!(!orphan.exists());

        store.insert_text("newer item").unwrap();
        let pruned = store.cleanup_after_capture().unwrap();
        assert_eq!(pruned.deleted_items, 1);
        assert_eq!(pruned.deleted_media, 1);
        assert!(!active.exists());
        std::fs::remove_dir_all(&store.data_dir).unwrap();
    }

    #[test]
    fn delete_reclaims_only_affected_images_without_remaining_references() {
        let store = media_store();
        let disposable = write_test_media(&store, "clipboard_images", "delete.png");
        let retained = [
            write_test_media(&store, "clipboard_images", "shared.png"),
            write_test_media(&store, "clipboard_images", "app.png"),
            write_test_media(&store, "clipboard_images", "filetype.png"),
            write_test_media(&store, "clipboard_images", "pin.png"),
            write_test_media(&store, "clipboard_images", "orphan.png"),
            write_test_media(&store, "clipboard_icons", "orphan.png"),
            write_test_media(&store, "clipboard_images", "text.png"),
        ];
        let selected = [
            insert_test_image(&store, r"media\clipboard_images\delete.png"),
            insert_test_image(&store, "media/clipboard_images/delete.png"),
            insert_test_image(&store, r"media\clipboard_images/shared.png"),
            insert_test_image(&store, "media/clipboard_images/app.png"),
            insert_test_image(&store, "media/clipboard_images/filetype.png"),
            insert_test_image(&store, "media/clipboard_images/pin.png"),
            insert_test_image(&store, r"media\clipboard_images\missing.png"),
            store
                .insert_text("media/clipboard_images/text.png")
                .unwrap()
                .unwrap(),
        ];
        let shared = insert_test_image(&store, r"MEDIA/CLIPBOARD_IMAGES\SHARED.PNG");
        store
            .write_connection()
            .unwrap()
            .execute_batch(
                r"INSERT INTO clipboard_apps(id,name,icon_file,created_at,updated_at)
                  VALUES('app','app','MEDIA\CLIPBOARD_IMAGES\APP.PNG','t','t');
                  INSERT INTO file_type_icons(cache_key,icon_file,created_at,updated_at)
                  VALUES('png','media\clipboard_images/FILETYPE.PNG','t','t');
                  INSERT INTO pin_records(id,pin_kind,image_rel_path,pos_x,pos_y,width,height,created_at)
                  VALUES('pin','image','media/clipboard_images\PIN.PNG',0,0,1,1,'t');",
            )
            .unwrap();
        let mut batch = selected.to_vec();
        batch.push(selected[0]);
        assert_eq!(
            store.delete(&batch, DeleteOptions::default()).unwrap(),
            selected.len()
        );
        assert_eq!(store.delete(&[], DeleteOptions::default()).unwrap(), 0);
        assert_eq!(
            store.delete(&[i64::MAX], DeleteOptions::default()).unwrap(),
            0
        );
        for seq in selected {
            assert!(store.get(seq).unwrap().is_none());
        }
        assert!(store.get(shared).unwrap().is_some());
        assert!(!disposable.exists());
        for path in retained {
            assert!(path.is_file(), "{}", path.display());
        }
        std::fs::remove_dir_all(&store.data_dir).unwrap();
    }

    #[test]
    fn delete_rejects_unsafe_image_paths_before_committing_the_batch() {
        let store = media_store();
        let image = write_test_media(&store, "clipboard_images", "safe.png");
        let outside = store.data_dir.join("outside.png");
        std::fs::write(&outside, b"outside").unwrap();
        let batch = [
            insert_test_image(&store, "media/clipboard_images/safe.png"),
            insert_test_image(&store, r"media\..\outside.png"),
        ];
        assert!(store.delete(&batch, DeleteOptions::default()).is_err());
        for seq in batch {
            assert!(store.get(seq).unwrap().is_some());
        }
        assert!(image.is_file());
        assert_eq!(std::fs::read(outside).unwrap(), b"outside");
        std::fs::remove_dir_all(&store.data_dir).unwrap();
    }

    #[test]
    fn trigram_and_short_queries_search_content_and_notes() {
        let mut connection = Connection::open_in_memory().unwrap();
        db::initialize(&mut connection).unwrap();
        image_tags::ensure_tables(&connection).unwrap();
        let connection = Arc::new(Mutex::new(connection));
        let store = ClipboardStore {
            write_connection: connection.clone(),
            read_connection: connection,
            data_dir: PathBuf::new(),
            config: Arc::new(ClipboardConfig::default()),
            on_change: Arc::new(Mutex::new(None)),
            index_state: Arc::new(LongTextIndexState::default()),
        };
        let seq = store.insert_text("alpha 中文内容").unwrap().unwrap();
        store.insert_text("unrelated").unwrap();
        store.set_note(seq, "备注 contains \"quoted\"").unwrap();
        for text in ["中文内", "中文", "中", "alpha", "备注", "\"quoted\""] {
            let matches = store
                .query(&ClipboardQuery {
                    text: text.into(),
                    ..Default::default()
                })
                .unwrap();
            assert_eq!(
                matches.iter().map(|item| item.seq).collect::<Vec<_>>(),
                [seq],
                "{text}"
            );
        }
    }

    #[test]
    fn listed_items_carry_their_source_application_name() {
        let mut connection = Connection::open_in_memory().unwrap();
        db::initialize(&mut connection).unwrap();
        image_tags::ensure_tables(&connection).unwrap();
        let connection = Arc::new(Mutex::new(connection));
        let store = ClipboardStore {
            write_connection: connection.clone(),
            read_connection: connection,
            data_dir: PathBuf::new(),
            config: Arc::new(ClipboardConfig::default()),
            on_change: Arc::new(Mutex::new(None)),
            index_state: Arc::new(LongTextIndexState::default()),
        };
        let sourced = store.insert_text("#3B82F6").unwrap().unwrap();
        let unknown = store.insert_text("no source").unwrap().unwrap();
        {
            let connection = store.write_connection().unwrap();
            connection
                .execute(
                    "INSERT INTO clipboard_apps(id,name,bundle_or_exe,created_at,updated_at) VALUES('app-1','Figma','figma.exe','t','t')",
                    [],
                )
                .unwrap();
            connection
                .execute(
                    "UPDATE clipboard_items SET source_app_id='app-1' WHERE seq=?1",
                    [sourced],
                )
                .unwrap();
        }
        let names: std::collections::BTreeMap<i64, Option<String>> = store
            .query(&ClipboardQuery::default())
            .unwrap()
            .into_iter()
            .map(|item| (item.seq, item.source_app_name))
            .collect();
        assert_eq!(names[&sourced].as_deref(), Some("Figma"));
        assert_eq!(names[&unknown], None);
        assert_eq!(
            store
                .get(sourced)
                .unwrap()
                .unwrap()
                .source_app_name
                .as_deref(),
            Some("Figma")
        );
    }

    #[test]
    fn delete_checks_the_whole_batch_before_removing_any_items() {
        let mut connection = Connection::open_in_memory().unwrap();
        db::initialize(&mut connection).unwrap();
        image_tags::ensure_tables(&connection).unwrap();
        let connection = Arc::new(Mutex::new(connection));
        let mut config = ClipboardConfig::default();
        config.content.delete_confirm = false;
        config.content.delete_favorite_items = true;
        config.content.delete_pinned_items = true;
        let store = ClipboardStore {
            write_connection: connection.clone(),
            read_connection: connection,
            data_dir: std::env::temp_dir().join(Uuid::new_v4().to_string()),
            config: Arc::new(config),
            on_change: Arc::new(Mutex::new(None)),
            index_state: Arc::new(LongTextIndexState::default()),
        };
        let image = write_test_media(&store, "clipboard_images", "ordinary.png");
        let plain = insert_test_image(&store, "media/clipboard_images/ordinary.png");
        let favorite = store.insert_text("favorite entry").unwrap().unwrap();
        let pinned = store.insert_text("pinned entry").unwrap().unwrap();
        store.set_favorite(favorite, true).unwrap();
        store.set_pinned(pinned, true).unwrap();
        let batch = [plain, favorite, pinned];
        for options in [
            DeleteOptions {
                confirmed: true,
                in_favorites_group: false,
            },
            DeleteOptions {
                confirmed: false,
                in_favorites_group: true,
            },
        ] {
            assert!(store.delete(&batch, options).is_err());
            assert!(image.is_file());
            for seq in batch {
                assert!(store.get(seq).unwrap().is_some());
            }
        }
        assert_eq!(
            store
                .delete(
                    &batch,
                    DeleteOptions {
                        confirmed: true,
                        in_favorites_group: true,
                    },
                )
                .unwrap(),
            batch.len()
        );
        for seq in batch {
            assert!(store.get(seq).unwrap().is_none());
        }
        assert!(!image.exists());
        std::fs::remove_dir_all(&store.data_dir).unwrap();
    }

    #[test]
    fn favorite_groups_multi_select_unstar_move_and_delete() {
        let mut connection = Connection::open_in_memory().unwrap();
        db::initialize(&mut connection).unwrap();
        image_tags::ensure_tables(&connection).unwrap();
        let connection = Arc::new(Mutex::new(connection));
        let mut config = ClipboardConfig::default();
        config.content.delete_confirm = false;
        config.content.delete_favorite_items = false;
        let store = ClipboardStore {
            write_connection: connection.clone(),
            read_connection: connection,
            data_dir: PathBuf::new(),
            config: Arc::new(config),
            on_change: Arc::new(Mutex::new(None)),
            index_state: Arc::new(LongTextIndexState::default()),
        };
        let g1 = store.create_group("Work", "").unwrap();
        let g2 = store.create_group("Docs", "").unwrap();
        let g3 = store.create_group("Archive", "").unwrap();

        let seq_a = store.insert_text("multi-group item").unwrap().unwrap();
        assert!(!store.get(seq_a).unwrap().unwrap().is_favorite);

        store.add_favorite_group(seq_a, &g1.id).unwrap();
        store.add_favorite_group(seq_a, &g2.id).unwrap();
        store.add_favorite_group(seq_a, &g1.id).unwrap();
        let item_a = store.get(seq_a).unwrap().unwrap();
        assert!(item_a.is_favorite);
        assert!(item_a.group_id.is_none());
        assert_eq!(item_a.group_ids.len(), 2);
        assert!(item_a.group_ids.contains(&g1.id));
        assert!(item_a.group_ids.contains(&g2.id));

        assert!(store.delete(&[seq_a], DeleteOptions::default()).is_err());

        for gid in [&g1.id, &g2.id] {
            let query = ClipboardQuery {
                group_id: Some(gid.clone()),
                ..Default::default()
            };
            let rows = store.query(&query).unwrap();
            assert_eq!(rows.iter().map(|i| i.seq).collect::<Vec<_>>(), vec![seq_a]);
            assert_eq!(store.count(&query).unwrap(), 1);
        }

        store.remove_favorite_group(seq_a, &g1.id).unwrap();
        let item_a = store.get(seq_a).unwrap().unwrap();
        assert!(item_a.is_favorite);
        assert_eq!(item_a.group_ids, vec![g2.id.clone()]);
        assert_eq!(
            store
                .count(&ClipboardQuery {
                    group_id: Some(g1.id.clone()),
                    ..Default::default()
                })
                .unwrap(),
            0
        );

        store.remove_favorite_group(seq_a, &g2.id).unwrap();
        let item_a = store.get(seq_a).unwrap().unwrap();
        assert!(item_a.is_favorite);
        assert!(item_a.group_ids.is_empty());

        let seq_b = store
            .insert_text("legacy grouped favorite")
            .unwrap()
            .unwrap();
        store.set_group(seq_b, Some(&g1.id)).unwrap();
        store.set_favorite(seq_b, true).unwrap();
        let item_b = store.get(seq_b).unwrap().unwrap();
        assert_eq!(item_b.group_id.as_deref(), Some(g1.id.as_str()));
        assert_eq!(item_b.group_ids, vec![g1.id.clone()]);

        store.add_favorite_group(seq_b, &g1.id).unwrap();
        store.add_favorite_group(seq_b, &g2.id).unwrap();
        let g1_query = ClipboardQuery {
            group_id: Some(g1.id.clone()),
            ..Default::default()
        };
        let g1_rows = store.query(&g1_query).unwrap();
        assert_eq!(g1_rows.len(), 1);
        assert_eq!(g1_rows[0].seq, seq_b);
        assert_eq!(g1_rows[0].group_ids.len(), 2);
        assert_eq!(store.count(&g1_query).unwrap(), 1);

        store.set_group(seq_b, Some(&g3.id)).unwrap();
        let item_b = store.get(seq_b).unwrap().unwrap();
        assert_eq!(item_b.group_id.as_deref(), Some(g3.id.as_str()));
        assert!(item_b.is_favorite);
        assert_eq!(item_b.group_ids.len(), 3);
        assert!(item_b.group_ids.contains(&g1.id));
        assert!(item_b.group_ids.contains(&g2.id));
        assert!(item_b.group_ids.contains(&g3.id));

        store.set_favorite(seq_b, false).unwrap();
        let item_b = store.get(seq_b).unwrap().unwrap();
        assert!(!item_b.is_favorite);
        assert_eq!(item_b.group_id.as_deref(), Some(g3.id.as_str()));
        assert_eq!(item_b.group_ids, vec![g3.id.clone()]);
        assert_eq!(store.count(&g1_query).unwrap(), 0);
        assert_eq!(
            store
                .count(&ClipboardQuery {
                    group_id: Some(g3.id.clone()),
                    ..Default::default()
                })
                .unwrap(),
            1
        );

        store.add_favorite_group(seq_b, &g2.id).unwrap();
        store.remove_favorite_group(seq_b, &g3.id).unwrap();
        let removed = store.get(seq_b).unwrap().unwrap();
        assert_eq!(removed.group_ids, vec![g2.id.clone()]);
        assert!(removed.group_id.is_none() && removed.is_favorite);

        let seq_c = store.insert_text("survives group delete").unwrap().unwrap();
        store.set_group(seq_c, Some(&g1.id)).unwrap();
        store.add_favorite_group(seq_c, &g1.id).unwrap();
        store.add_favorite_group(seq_c, &g2.id).unwrap();
        store.delete_group(&g1.id).unwrap();
        let item_c = store.get(seq_c).unwrap().unwrap();
        assert!(item_c.is_favorite);
        assert!(item_c.group_id.is_none());
        assert_eq!(item_c.group_ids, vec![g2.id.clone()]);
        store.delete_group(&g2.id).unwrap();
        let item_c = store.get(seq_c).unwrap().unwrap();
        assert!(item_c.is_favorite);
        assert!(item_c.group_ids.is_empty());

        assert!(store.add_favorite_group(seq_c, "missing").is_err());
        assert!(store.add_favorite_group(i64::MAX, &g3.id).is_err());
        assert!(store.remove_favorite_group(i64::MAX, &g3.id).is_err());
        assert!(store.remove_favorite_group(seq_c, " ").is_err());
    }

    #[test]
    fn write_transformed_text_uses_plain_text_and_preserves_history_original() {
        let store = media_store();
        let raw_html = b"<html><body><p>  First   para  </p><p>Second</p></body></html>".to_vec();
        let plain = "  第一段   有空白 \r\n\r\n\r\n  第二段\t续行  ";
        let html_seq = store
            .save_capture(Captured {
                kind: "text".into(),
                sub_kind: Some("html".into()),
                content: plain.into(),
                raw_payload: Some(raw_html.clone()),
                search_text: Some(plain.into()),
                size: plain.encode_utf16().count() as u64,
                dimensions: None,
                source: None,
            })
            .unwrap()
            .unwrap();

        match store
            .write_transformed_text(html_seq, TextTransform::CleanWhitespace)
            .unwrap()
        {
            WriteContent::Text(value) => assert_eq!(value, "第一段 有空白\n\n第二段 续行"),
            other => panic!("expected plain text output, got {other:?}"),
        }
        match store
            .write_transformed_text(html_seq, TextTransform::SingleLine)
            .unwrap()
        {
            WriteContent::Text(value) => assert_eq!(value, "第一段 有空白 第二段 续行"),
            other => panic!("expected plain text output, got {other:?}"),
        }
        let stored = store.get(html_seq).unwrap().unwrap();
        assert_eq!(stored.content, plain);
        assert_eq!(stored.raw_payload, Some(raw_html));

        let img_seq = insert_test_image(&store, "media/clipboard_images/no-transform.png");
        assert!(
            store
                .write_transformed_text(img_seq, TextTransform::SingleLine)
                .is_err()
        );
    }

    #[test]
    fn long_text_search_covers_tail_boundary_short_terms_edit_delete_and_list_preview() {
        let store = media_store();
        // Craft a >110 KiB body with explicit markers across the 64 KiB boundary, chunk seam and tail.
        let mut body = "a".repeat(SEARCH_TEXT_LIMIT - 8);
        body.push_str("SEAM_HEAD_TAIL_MARK");
        body.push_str(&"b".repeat(CHUNK_STEP_BYTES));
        body.push_str("CHUNK2_CROSS_TOKEN");
        body.push_str(&"c".repeat(20_000));
        body.push_str("FINAL_TAIL_MARKER 尾标");
        let seq = store.insert_text(&body).unwrap().unwrap();
        let img_seq = insert_test_image(&store, "media/clipboard_images/ocr-only.png");
        store
            .set_ocr_text(
                img_seq,
                "media/clipboard_images/ocr-only.png",
                "图中文字OCR",
            )
            .unwrap();

        // List query must not materialize the full >64 KiB body, while get() keeps it intact.
        let listed = store.query(&ClipboardQuery::default()).unwrap();
        let listed_text = listed.iter().find(|it| it.seq == seq).unwrap();
        assert_eq!(listed_text.content.chars().count(), LIST_TEXT_PREVIEW_CHARS);
        assert!(listed_text.search_text.is_none());
        assert_eq!(listed_text.size, Some(body.len() as i64));
        assert_eq!(store.get(seq).unwrap().unwrap().content, body);

        // OCR stays in search_text, never copied into image content or text chunks.
        let img = store.get(img_seq).unwrap().unwrap();
        assert_eq!(img.content, "media/clipboard_images/ocr-only.png");
        let img_chunks: i64 = store
            .read_connection()
            .unwrap()
            .query_row(
                "SELECT count(*) FROM clipboard_text_chunks WHERE item_seq=?1",
                [img_seq],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(img_chunks, 0);

        // Verify tail, 64 KiB boundary crossing, second chunk boundary, and 1-2 char short terms.
        for term in [
            "SEAM_HEAD_TAIL_MARK",
            "CHUNK2_CROSS_TOKEN",
            "FINAL_TAIL_MARKER",
            "尾标",
            "尾",
        ] {
            let query = ClipboardQuery {
                text: term.into(),
                ..Default::default()
            };
            let hits: Vec<i64> = store
                .query(&query)
                .unwrap()
                .into_iter()
                .map(|i| i.seq)
                .collect();
            assert_eq!(hits, vec![seq], "query={term}");
            assert_eq!(store.count(&query).unwrap(), 1, "count query={term}");
        }

        // Editing updates overflow chunks and removes stale tail matches.
        let mut updated = "x".repeat(SEARCH_TEXT_LIMIT + 1024);
        updated.push_str("EDITED_NEW_TAIL");
        store.update_text(seq, &updated).unwrap();
        assert!(
            store
                .query(&ClipboardQuery {
                    text: "FINAL_TAIL_MARKER".into(),
                    ..Default::default()
                })
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            store
                .query(&ClipboardQuery {
                    text: "EDITED_NEW_TAIL".into(),
                    ..Default::default()
                })
                .unwrap()
                .into_iter()
                .map(|i| i.seq)
                .collect::<Vec<_>>(),
            vec![seq]
        );

        // Deleting removes both chunk rows and FTS5 postings.
        assert_eq!(store.delete(&[seq], DeleteOptions::default()).unwrap(), 1);
        assert!(
            store
                .query(&ClipboardQuery {
                    text: "EDITED_NEW_TAIL".into(),
                    ..Default::default()
                })
                .unwrap()
                .is_empty()
        );
        let remaining_chunks: i64 = store
            .read_connection()
            .unwrap()
            .query_row(
                "SELECT count(*) FROM clipboard_text_chunks WHERE item_seq=?1",
                [seq],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(remaining_chunks, 0);
    }

    #[test]
    fn legacy_long_text_backfills_in_interruptible_batches_without_bumping_schema_version() {
        let dir = std::env::temp_dir().join(format!("orbment-legacy-backfill-{}", Uuid::new_v4()));
        // Populate a pre-existing v2 database without chunk tables.
        let mut legacy_a = "p".repeat(SEARCH_TEXT_LIMIT - 5);
        legacy_a.push_str("CROSS_LEGACY_A");
        legacy_a.push_str(&"q".repeat(12_000));
        legacy_a.push_str("TAIL_LEGACY_A 癸");
        let mut legacy_b = "m".repeat(SEARCH_TEXT_LIMIT + 2048);
        legacy_b.push_str("TAIL_LEGACY_B");
        {
            let conn = db::open(&dir).unwrap();
            for (id, body) in [
                ("short-1", "short legacy 1"),
                ("legacy-a", legacy_a.as_str()),
                ("short-2", "short legacy 2"),
                ("legacy-b", legacy_b.as_str()),
            ] {
                conn.execute(
                    "INSERT INTO clipboard_items(id,kind,sub_kind,content,content_hash,search_text,summary,size,created_at,updated_at)
                     VALUES(?1,'text','plain',?2,?1,?3,?4,?5,'2025-01-01T00:00:00.000Z','2025-01-01T00:00:00.000Z')",
                    params![
                        id,
                        body,
                        truncate_search_text(body),
                        body.chars().take(240).collect::<String>(),
                        body.encode_utf16().count() as i64
                    ],
                )
                .unwrap();
            }
        }

        let store = ClipboardStore::open(&dir, &ClipboardConfig::default()).unwrap();
        let version: u32 = store
            .read_connection()
            .unwrap()
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, db::SCHEMA_VERSION);
        assert!(!store.is_long_text_backfill_done());

        // Even before backfill completes, legacy tail and cross-boundary terms are searchable.
        for term in ["CROSS_LEGACY_A", "TAIL_LEGACY_A", "TAIL_LEGACY_B", "癸"] {
            assert_eq!(
                store
                    .count(&ClipboardQuery {
                        text: term.into(),
                        ..Default::default()
                    })
                    .unwrap(),
                1,
                "pre-backfill {term}"
            );
        }

        // First batch interrupts after scanning 2 items (short-1 + legacy-a), persisting progress.
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let first = store
            .backfill_long_text_batch(4, || calls.fetch_add(1, Ordering::Relaxed) >= 3)
            .unwrap();
        assert!(!first.done);
        assert_eq!(first.scanned, 2);
        assert_eq!(first.indexed, 1);
        assert!(!store.is_long_text_backfill_done());

        // Reopening resumes from the persisted cursor instead of restarting from seq 0.
        drop(store);
        let store = ClipboardStore::open(&dir, &ClipboardConfig::default()).unwrap();
        assert!(!store.is_long_text_backfill_done());
        let second = store.backfill_long_text_batch(16, || false).unwrap();
        assert!(second.done);
        assert_eq!(second.scanned, 2);
        assert_eq!(second.indexed, 1);
        assert!(store.is_long_text_backfill_done());

        // Post-backfill searches run purely through FTS5 + chunk table without fallback scans.
        for term in ["CROSS_LEGACY_A", "TAIL_LEGACY_A", "TAIL_LEGACY_B", "癸"] {
            assert_eq!(
                store
                    .query(&ClipboardQuery {
                        text: term.into(),
                        ..Default::default()
                    })
                    .unwrap()
                    .len(),
                1,
                "post-backfill {term}"
            );
        }
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
