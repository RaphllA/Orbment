use super::{COLUMNS, ClipboardStore, ITEMS, attach_group_ids, item_from_row, now};
use crate::types::ClipboardItem;
use anyhow::{Result, ensure};
use chrono::Local;
use orbment_core::{clipboard_content::is_sensitive_for_export, i18n::tr};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

const IMAGE_TAG_TABLES: &str = r#"
CREATE TABLE IF NOT EXISTS clipboard_image_tags (
    item_seq INTEGER PRIMARY KEY REFERENCES clipboard_items(seq) ON DELETE CASCADE,
    tags_text TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS clipboard_image_tag_daily_quota (
    day_date TEXT PRIMARY KEY,
    used_count INTEGER NOT NULL DEFAULT 0,
    updated_at TEXT NOT NULL
);
"#;

pub(super) fn ensure_tables(connection: &Connection) -> Result<()> {
    let existing: i64 = connection.query_row(
        "SELECT count(*) FROM sqlite_master
         WHERE type='table' AND name IN ('clipboard_image_tags','clipboard_image_tag_daily_quota')",
        [],
        |row| row.get(0),
    )?;
    if existing == 2 {
        return Ok(());
    }
    connection.execute_batch(IMAGE_TAG_TABLES)?;
    Ok(())
}

fn local_day() -> String {
    Local::now().format("%Y-%m-%d").to_string()
}

impl ClipboardStore {
    pub fn image_tags(&self, seq: i64) -> Result<Option<(String, String)>> {
        let connection = self.read_connection()?;
        Ok(connection
            .query_row(
                "SELECT i.content, coalesce(t.tags_text, '')
                 FROM clipboard_items i
                 LEFT JOIN clipboard_image_tags t ON t.item_seq=i.seq
                 WHERE i.seq=?1 AND i.kind='image'",
                [seq],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?)
    }

    pub fn set_image_tags(&self, seq: i64, expected_content: &str, text: &str) -> Result<()> {
        ensure!(
            !text.contains('\0'),
            "{}",
            tr("clipboard.error.invalid_content")
        );
        ensure!(
            text.len() <= 64 * 1024,
            "{}",
            tr("clipboard.error.too_large")
        );
        let trimmed = text.trim();
        let mut connection = self.write_connection()?;
        let transaction = connection.transaction()?;
        let matches: bool = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM clipboard_items WHERE seq=?1 AND kind='image' AND content=?2)",
            params![seq, expected_content],
            |row| row.get(0),
        )?;
        if !matches {
            return Ok(());
        }
        let changed = if trimmed.is_empty() {
            transaction.execute("DELETE FROM clipboard_image_tags WHERE item_seq=?1", [seq])? > 0
        } else {
            transaction.execute(
                "INSERT INTO clipboard_image_tags(item_seq, tags_text, updated_at)
                 VALUES(?1, ?2, ?3)
                 ON CONFLICT(item_seq) DO UPDATE
                 SET tags_text=excluded.tags_text, updated_at=excluded.updated_at",
                params![seq, trimmed, now()],
            )?;
            true
        };
        transaction.commit()?;
        drop(connection);
        if changed {
            self.kind_changed("image");
        }
        Ok(())
    }

    pub fn taggable_image(&self, seq: i64) -> Result<Option<ClipboardItem>> {
        let connection = self.read_connection()?;
        let item = connection
            .query_row(
                &format!(
                    "SELECT {COLUMNS} FROM {ITEMS}
                     WHERE i.seq=?1 AND i.kind='image' AND i.is_sensitive=0
                       AND (i.group_id IS NULL OR EXISTS(
                            SELECT 1 FROM clipboard_groups g
                            WHERE g.id=i.group_id AND g.is_hidden=0))
                       AND NOT EXISTS(
                            SELECT 1 FROM clipboard_favorite_groups fg
                            LEFT JOIN clipboard_groups g ON g.id=fg.group_id
                            WHERE fg.item_seq=i.seq AND coalesce(g.is_hidden,1)<>0)"
                ),
                [seq],
                item_from_row,
            )
            .optional()?;
        let Some(mut item) = item else {
            return Ok(None);
        };
        for field in [
            item.search_text.as_deref(),
            item.note.as_deref(),
            item.summary.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            if is_sensitive_for_export(field) {
                return Ok(None);
            }
        }
        let Ok(Some(path)) = self.media_path(&item) else {
            return Ok(None);
        };
        if !path.is_file() {
            return Ok(None);
        }
        attach_group_ids(&connection, std::slice::from_mut(&mut item))?;
        Ok(Some(item))
    }

    pub fn reserve_tag_request(&self, limit: u32) -> Result<bool> {
        if limit == 0 {
            return Ok(false);
        }
        let day = local_day();
        let timestamp = now();
        let mut connection = self.write_connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current: i64 = transaction
            .query_row(
                "SELECT used_count FROM clipboard_image_tag_daily_quota WHERE day_date=?1",
                [&day],
                |row| row.get(0),
            )
            .optional()?
            .unwrap_or(0);
        if current >= i64::from(limit) {
            return Ok(false);
        }
        transaction.execute(
            "INSERT INTO clipboard_image_tag_daily_quota(day_date, used_count, updated_at)
             VALUES(?1, 1, ?2)
             ON CONFLICT(day_date) DO UPDATE
             SET used_count=used_count+1, updated_at=excluded.updated_at",
            params![day, timestamp],
        )?;
        transaction.commit()?;
        Ok(true)
    }

    pub fn release_tag_request(&self) -> Result<()> {
        let day = local_day();
        let timestamp = now();
        let mut connection = self.write_connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        transaction.execute(
            "UPDATE clipboard_image_tag_daily_quota
             SET used_count=max(0, used_count-1), updated_at=?2
             WHERE day_date=?1 AND used_count>0",
            params![day, timestamp],
        )?;
        transaction.commit()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{ClipboardQuery, DeleteOptions};
    use orbment_core::{config::ClipboardConfig, db};
    use uuid::Uuid;

    fn temp_dir(prefix: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()))
    }

    #[test]
    fn auxiliary_tables_preserve_schema_version_and_legacy_records() -> Result<()> {
        let dir = temp_dir("orbment-image-tags-legacy");
        let legacy = db::open(&dir)?;
        legacy.execute(
            "INSERT INTO clipboard_items(seq,id,kind,content,content_hash,search_text,note,created_at,updated_at)
             VALUES(7,'legacy-img','image','media/clipboard_images/legacy.png','hash-legacy','旧OCR文字','旧备注','2026-01-01','2026-01-01')",
            [],
        )?;
        drop(legacy);

        let store = ClipboardStore::open(&dir, &ClipboardConfig::default())?;
        let version: u32 =
            store
                .read_connection()?
                .query_row("PRAGMA user_version", [], |row| row.get(0))?;
        assert_eq!(version, db::SCHEMA_VERSION);

        let item = store.get(7)?.unwrap();
        assert_eq!(item.image_tags, None);
        assert_eq!(
            store.image_tags(7)?,
            Some(("media/clipboard_images/legacy.png".into(), String::new()))
        );

        store.set_image_tags(7, "media/clipboard_images/wrong.png", "猫 窗台")?;
        assert_eq!(
            store.image_tags(7)?,
            Some(("media/clipboard_images/legacy.png".into(), String::new()))
        );

        store.set_image_tags(7, "media/clipboard_images/legacy.png", "橘猫 窗台 晒太阳")?;
        let updated = store.get(7)?.unwrap();
        assert_eq!(updated.image_tags.as_deref(), Some("橘猫 窗台 晒太阳"));
        assert_eq!(updated.search_text.as_deref(), Some("旧OCR文字"));
        assert_eq!(updated.note.as_deref(), Some("旧备注"));

        for query in ["橘猫", "晒太阳", "旧OCR", "旧备注"] {
            let hits = store.query(&ClipboardQuery {
                text: query.into(),
                ..Default::default()
            })?;
            assert_eq!(
                hits.iter().map(|it| it.seq).collect::<Vec<_>>(),
                vec![7],
                "{query}"
            );
            assert_eq!(hits[0].image_tags.as_deref(), Some("橘猫 窗台 晒太阳"));
        }

        store.set_image_tags(7, "media/clipboard_images/legacy.png", "   ")?;
        assert_eq!(store.get(7)?.unwrap().image_tags, None);
        assert_eq!(
            store
                .query(&ClipboardQuery {
                    text: "晒太阳".into(),
                    ..Default::default()
                })?
                .len(),
            0
        );
        assert_eq!(
            store
                .query(&ClipboardQuery {
                    text: "旧OCR".into(),
                    ..Default::default()
                })?
                .len(),
            1
        );

        drop(store);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn deleting_item_cascades_tags_and_taggable_image_filters_hidden_sensitive_and_missing()
    -> Result<()> {
        let dir = temp_dir("orbment-image-tags-filter");
        let mut config = ClipboardConfig::default();
        config.content.delete_confirm = false;
        let store = ClipboardStore::open(&dir, &config)?;

        let text_seq = store.insert_text("plain text")?.unwrap();
        assert!(store.image_tags(text_seq)?.is_none());
        assert!(store.taggable_image(text_seq)?.is_none());

        let seq = store
            .save_png_capture(b"synthetic-png-bytes", (10, 10), None)?
            .unwrap();
        let (content, _) = store.image_tags(seq)?.unwrap();
        assert!(store.taggable_image(seq)?.is_some());

        let mut hidden = store.create_group("Secret Group", "")?;
        hidden.is_hidden = true;
        store.save_group(&hidden)?;
        store.set_group(seq, Some(&hidden.id))?;
        assert!(store.taggable_image(seq)?.is_none());
        store.set_group(seq, None)?;
        assert!(store.taggable_image(seq)?.is_some());

        store.add_favorite_group(seq, &hidden.id)?;
        assert!(store.taggable_image(seq)?.is_none());
        store.set_favorite(seq, false)?;
        assert!(store.taggable_image(seq)?.is_some());

        store.set_note(seq, "api_key=synthetic_secret_123456")?;
        assert!(store.taggable_image(seq)?.is_none());
        store.set_note(seq, "")?;
        assert!(store.taggable_image(seq)?.is_some());

        store.set_image_tags(seq, &content, "UI界面 截图")?;
        store.delete(&[seq], DeleteOptions::default())?;
        let remaining: i64 = store.read_connection()?.query_row(
            "SELECT count(*) FROM clipboard_image_tags WHERE item_seq=?1",
            [seq],
            |row| row.get(0),
        )?;
        assert_eq!(remaining, 0);

        let missing_seq = store
            .save_png_capture(b"missing-file-bytes", (8, 8), None)?
            .unwrap();
        let item = store.get(missing_seq)?.unwrap();
        std::fs::remove_file(store.media_path(&item)?.unwrap())?;
        assert!(store.taggable_image(missing_seq)?.is_none());

        drop(store);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn daily_quota_reserves_enforces_limit_and_releases_safely() -> Result<()> {
        let dir = temp_dir("orbment-image-tags-quota");
        let store = ClipboardStore::open(&dir, &ClipboardConfig::default())?;

        assert!(!store.reserve_tag_request(0)?);
        store.release_tag_request()?;

        assert!(store.reserve_tag_request(2)?);
        assert!(store.reserve_tag_request(2)?);
        assert!(!store.reserve_tag_request(2)?);

        store.release_tag_request()?;
        assert!(store.reserve_tag_request(2)?);
        assert!(!store.reserve_tag_request(2)?);

        store.release_tag_request()?;
        store.release_tag_request()?;
        store.release_tag_request()?;
        assert!(store.reserve_tag_request(1)?);
        assert!(!store.reserve_tag_request(1)?);

        drop(store);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }
}
