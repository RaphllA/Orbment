//! Read-only external history. Never serialize ClipboardItem or load raw payloads.
use super::{ClipboardStore, ITEMS, LongTextSearchState, query_filter};
use crate::ClipboardQuery;
use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Local, NaiveDate, NaiveDateTime, SecondsFormat, TimeZone};
use orbment_core::clipboard_content::is_sensitive_for_export;
use rusqlite::{Row, params_from_iter, types::Value};
use serde::Deserialize;
use serde_json::{Value as Json, json};

// Supported kinds cover most records. Let SQLite cost selective filters independently.
const VISIBLE: &str = "i.is_sensitive=0 AND likely(i.kind IN ('text','files','image'))
    AND (i.group_id IS NULL OR EXISTS
         (SELECT 1 FROM clipboard_groups g WHERE g.id=i.group_id AND g.is_hidden=0))
    AND NOT EXISTS
         (SELECT 1 FROM clipboard_favorite_groups fg
          LEFT JOIN clipboard_groups g ON g.id=fg.group_id
          WHERE fg.item_seq=i.seq AND coalesce(g.is_hidden,1)<>0)";
const FIELDS: &str = "i.id,i.kind,i.sub_kind,i.created_at,i.is_favorite,a.name,
    i.source_app_id,a.bundle_or_exe,i.content,i.search_text,i.note,i.summary,t.tags_text";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Search {
    query: Option<String>,
    source_app: Option<String>,
    content_type: Option<String>,
    favorite: Option<bool>,
    start: Option<String>,
    end: Option<String>,
    limit: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Get {
    history_id: String,
    offset: Option<usize>,
    max_chars: Option<usize>,
}

// Both the importer and live capture normalize timestamps to UTC with millisecond precision.
fn boundary(value: &str, end: bool) -> Result<String> {
    let utc = if let Ok(time) = DateTime::parse_from_rfc3339(value) {
        time.to_utc()
    } else {
        let local = if let Ok(date) = NaiveDate::parse_from_str(value, "%Y-%m-%d") {
            if end {
                date.and_hms_milli_opt(23, 59, 59, 999)
            } else {
                date.and_hms_opt(0, 0, 0)
            }
        } else {
            let value = value.replace('T', " ");
            NaiveDateTime::parse_from_str(&value, "%Y-%m-%d %H:%M:%S%.f")
                .or_else(|_| NaiveDateTime::parse_from_str(&value, "%Y-%m-%d %H:%M"))
                .ok()
        }
        .context("Invalid history date or time")?;
        Local
            .from_local_datetime(&local)
            .single()
            .context("Ambiguous or invalid local date. Supply an explicit UTC offset")?
            .to_utc()
    };
    Ok(utc.to_rfc3339_opts(SecondsFormat::Millis, true))
}

impl ClipboardStore {
    pub fn history_search(&self, params: Json) -> Result<Json> {
        let search: Search = serde_json::from_value(params)
            .map_err(|_| anyhow::anyhow!("Invalid clipboard history search parameters"))?;
        let limit = search.limit.unwrap_or(10);
        ensure!((1..=50).contains(&limit), "limit must be 1 to 50");
        let text = search.query.unwrap_or_default();
        ensure!(
            text.chars().count() <= 512 && !text.contains('\0'),
            "Invalid query"
        );
        // Sort only sequence numbers and dates. Do not copy large bodies into
        // a temporary sort table. All statements share a single read snapshot.
        let conn = self.read_connection()?;
        let long_text = if text.is_empty() {
            LongTextSearchState::IndexedOnly
        } else {
            self.long_text_search_state(&conn)?
        };
        let (mut filter, mut values) = query_filter(
            &ClipboardQuery {
                text,
                ..Default::default()
            },
            long_text,
        );
        if let Some(source) = search.source_app {
            ensure!(
                !source.trim().is_empty()
                    && source.chars().count() <= 128
                    && !source.contains('\0'),
                "Invalid source_app"
            );
            filter.push_str(" AND instr(lower(a.name),lower(?))>0");
            values.push(Value::Text(source));
        }
        if let Some(kind) = search.content_type {
            match kind.as_str() {
                "text" | "image" | "files" => filter.push_str(" AND i.kind=?"),
                "plain" | "html" | "rtf" | "url" | "path" | "email" | "color" => {
                    filter.push_str(" AND i.kind='text' AND coalesce(i.sub_kind,'plain')=?")
                }
                _ => bail!("Unsupported content_type"),
            }
            values.push(Value::Text(kind));
        }
        if let Some(favorite) = search.favorite {
            filter.push_str(" AND i.is_favorite=?");
            values.push(Value::Integer(i64::from(favorite)));
        }
        let start = search.start.map(|v| boundary(&v, false)).transpose()?;
        let end = search.end.map(|v| boundary(&v, true)).transpose()?;
        if let (Some(start), Some(end)) = (&start, &end) {
            ensure!(start <= end, "start must not be after end");
        }
        if let Some(start) = start {
            filter.push_str(" AND i.created_at>=?");
            values.push(Value::Text(start));
        }
        if let Some(end) = end {
            filter.push_str(" AND i.created_at<=?");
            values.push(Value::Text(end));
        }

        let mut candidates = conn.prepare_cached(&format!(
            "SELECT i.seq FROM {ITEMS} WHERE {VISIBLE} AND {filter}
             ORDER BY i.created_at DESC,i.seq DESC"
        ))?;
        let mut select = conn.prepare_cached(&format!(
            "SELECT {FIELDS} FROM {ITEMS} WHERE i.seq=? AND {VISIBLE}"
        ))?;
        let mut items = Vec::with_capacity(limit);
        let mut rows = candidates.query(params_from_iter(values))?;
        while let Some(row) = rows.next()? {
            let mut details = select.query([row.get::<_, i64>(0)?])?;
            if let Some(row) = details.next()?
                && let Some(item) = self.history_item(row, None)?
            {
                items.push(item);
                if items.len() == limit {
                    break;
                }
            }
        }
        Ok(json!({"items":items,"returned":items.len(),"limit":limit}))
    }

    pub fn history_get(&self, params: Json) -> Result<Json> {
        let get: Get = serde_json::from_value(params)
            .map_err(|_| anyhow::anyhow!("Invalid clipboard history item parameters"))?;
        ensure!(valid_id(&get.history_id), "Invalid history_id");
        let page = (get.offset.unwrap_or(0), get.max_chars.unwrap_or(4000));
        ensure!(
            (1..=12000).contains(&page.1),
            "max_chars must be 1 to 12000"
        );
        let conn = self.read_connection()?;
        let mut select = conn.prepare(&format!(
            "SELECT {FIELDS} FROM {ITEMS} WHERE i.id=? AND {VISIBLE}"
        ))?;
        let mut rows = select.query([get.history_id])?;
        // Same response for absent, hidden and sensitive IDs.
        rows.next()?
            .map(|row| self.history_item(row, Some(page)))
            .transpose()?
            .flatten()
            .context("Clipboard history item unavailable")
    }

    fn history_item(&self, row: &Row<'_>, page: Option<(usize, usize)>) -> Result<Option<Json>> {
        let field = |n: usize| -> Result<&str> {
            Ok(row.get_ref(n)?.as_str_or_null()?.unwrap_or_default())
        };
        let id = field(0)?;
        let name = field(5)?;
        let app = [name, field(6)?, field(7)?];
        if !valid_id(id)
            || self
                .config
                .filters
                .excluded_app_ids
                .iter()
                .any(|excluded| app.iter().any(|part| excluded.eq_ignore_ascii_case(part)))
        {
            return Ok(None);
        }
        // Imported items and editable notes can predate current secret detection.
        // Scan full fields before slicing a page or a short preview.
        for index in [0, 2, 3, 5, 8, 9, 10, 11, 12] {
            if is_sensitive_for_export(field(index)?) {
                return Ok(None);
            }
        }
        let kind = field(1)?;
        let subtype = field(2)?;
        // Tags participate in search and privacy filtering, not the MCP payload.
        let content = if kind == "image" {
            field(9)?
        } else {
            field(8)?
        };
        let mut item = json!({
            "history_id":id, "kind":kind,
            "sub_kind":subtype.chars().take(32).collect::<String>(),
            "created_at":field(3)?.chars().take(40).collect::<String>(),
            "favorite":row.get::<_,bool>(4)?,
            "source_app":(!name.is_empty()).then(|| name.chars().take(128).collect::<String>()),
        });
        if let Some((offset, max_chars)) = page {
            let mut chars = content.chars().skip(offset);
            let value: String = chars.by_ref().take(max_chars).collect();
            item["content_offset"] = json!(offset);
            item["has_more"] = json!(chars.next().is_some());
            item["content"] = Json::String(value);
        } else {
            item["preview"] = Json::String(content.chars().take(160).collect());
        }
        Ok(Some(item))
    }
}

fn valid_id(value: &str) -> bool {
    !value.trim().is_empty() && value.chars().count() <= 128 && !value.contains(char::is_control)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ClipboardConfig;
    use rusqlite::params;
    use uuid::Uuid;

    #[test]
    fn history_filters_and_pages_without_exposing_private_rows_or_writing() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("orbment-history-{}", Uuid::new_v4()));
        let mut config = ClipboardConfig::default();
        config.filters.excluded_app_ids.push("blocked.exe".into());
        let store = ClipboardStore::open(&dir, &config)?;
        let created = boundary("2025-01-01 23:59:59.999", false)?;
        let long = format!("甲🍵乙测试项{}", "文".repeat(200));
        {
            let conn = store.write_connection()?;
            conn.execute_batch("
                INSERT INTO clipboard_groups(id,name,icon,is_hidden,created_at,updated_at)
                   VALUES ('hidden','Hidden','',1,'','');
                INSERT INTO clipboard_apps(id,name,bundle_or_exe,created_at,updated_at) VALUES
                   ('ok','Sample Editor','editor.exe','',''), ('excluded','Private','blocked.exe','','');
            ")?;
            for (id, body) in [
                ("safe", long.as_str()),
                ("flagged", "测试项 private"),
                ("token", "测试项 Bearer synthetic_secret_000000"),
                ("note", "测试项 safe body"),
                ("hidden", "测试项 hidden"),
                ("excluded", "测试项 excluded"),
                ("late", &format!("{long} password=synthetic123")),
            ] {
                conn.execute("INSERT INTO clipboard_items(id,kind,sub_kind,content,search_text,content_hash,created_at,updated_at,
                         is_sensitive,is_favorite,note,source_app_id,group_id,raw_payload)
                     VALUES(?1,'text','html',?2,?2,?1,?3,?3,?1='flagged',1,
                         CASE WHEN ?1='note' THEN 'api_key=synthetic_token' ELSE '备注文字' END,
                         CASE WHEN ?1='excluded' THEN 'excluded' ELSE 'ok' END,
                         CASE WHEN ?1='hidden' THEN 'hidden' END, X'FFAA')",params![id,body,created])?;
            }
            conn.execute("INSERT INTO clipboard_items(id,kind,content,search_text,content_hash,created_at,updated_at)
              VALUES('img','image','never-export.png','图中文字','img',?1,?1)",[created])?;
        }
        let changes = store.write_connection()?.total_changes();
        let hits = store.history_search(
            json!({"query":"测试项","start":"2025-01-01","end":"2025-01-01",
            "content_type":"html","favorite":true,"source_app":"EDITOR","limit":1}),
        )?;
        assert_eq!(hits["items"][0]["history_id"], "safe");
        assert_eq!(
            hits["items"][0]["preview"]
                .as_str()
                .unwrap()
                .chars()
                .count(),
            160
        );
        assert_eq!(
            store.history_search(json!({"query":"测试"}))?["returned"],
            1
        );
        assert_eq!(
            store.history_search(json!({"query":"备注文字"}))?["returned"],
            1
        );
        assert_eq!(
            store.history_search(json!({"favorite":false}))?["returned"],
            1
        );
        assert_eq!(
            store.history_search(json!({"start":"2025-01-02"}))?["returned"],
            0
        );
        let item = store.history_get(json!({"history_id":"safe","offset":1,"max_chars":2}))?;
        assert_eq!(item["content"], "🍵乙");
        assert_eq!(item["has_more"], true);
        assert!(item.get("note").is_none() && item.get("raw_payload").is_none());
        let img = store.history_get(json!({"history_id":"img"}))?;
        assert_eq!(img["content"], "图中文字");
        assert!(!img.to_string().contains("never-export.png"));
        for id in [
            "flagged",
            "token",
            "note",
            "hidden",
            "late",
            "excluded",
            "absent",
            "safe' OR 1=1",
        ] {
            assert_eq!(
                store
                    .history_get(json!({"history_id":id}))
                    .unwrap_err()
                    .to_string(),
                "Clipboard history item unavailable"
            );
        }
        for invalid in [
            json!({"limit":51}),
            json!({"start":"bad-date"}),
            json!({"include_sensitive":true}),
            json!({"content_type":"other"}),
        ] {
            assert!(store.history_search(invalid).is_err());
        }
        for invalid in [
            json!({}),
            json!({"history_id":""}),
            json!({"history_id":"safe","max_chars":12001}),
            json!({"history_id":"safe","offset":-1}),
        ] {
            assert!(store.history_get(invalid).is_err());
        }
        assert_eq!(store.write_connection()?.total_changes(), changes);
        assert!(store.read_connection()?.is_readonly(rusqlite::MAIN_DB)?);
        drop(store);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn history_search_keeps_going_when_all_leading_rows_are_filtered() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("orbment-history-batch-{}", Uuid::new_v4()));
        let mut config = ClipboardConfig::default();
        config.filters.excluded_app_ids.push("blocked.exe".into());
        let store = ClipboardStore::open(&dir, &config)?;
        {
            let conn = store.write_connection()?;
            conn.execute_batch(
                "
                INSERT INTO clipboard_apps(id,name,bundle_or_exe,created_at,updated_at) VALUES
                   ('ok','Sample Editor','editor.exe','',''),
                   ('excluded','Private','blocked.exe','','');
            ",
            )?;
            for index in 1..=3 {
                let id = format!("older-{index}");
                let created = format!("2025-01-01T00:00:0{index}.000Z");
                let body = format!("测试历史保留项 {index}");
                conn.execute(
                    "INSERT INTO clipboard_items(id,kind,sub_kind,content,search_text,content_hash,created_at,updated_at,
                         is_sensitive,is_favorite,note,source_app_id)
                     VALUES(?1,'text','plain',?2,?2,?1,?3,?3,0,0,'','ok')",
                    params![id, body, created],
                )?;
            }
            for index in 1..=40 {
                let id = format!("blocked-{index:02}");
                let created = format!("2025-01-01T00:01:{index:02}.000Z");
                let (body, note, app) = if index % 2 == 0 {
                    (format!("测试历史屏蔽项 {index}"), "备注", "excluded")
                } else {
                    (
                        format!("测试历史屏蔽项 {index} Bearer synthetic_secret_{index:06}"),
                        "备注",
                        "ok",
                    )
                };
                conn.execute(
                    "INSERT INTO clipboard_items(id,kind,sub_kind,content,search_text,content_hash,created_at,updated_at,
                         is_sensitive,is_favorite,note,source_app_id)
                     VALUES(?1,'text','plain',?2,?2,?1,?3,?3,0,0,?4,?5)",
                    params![id, body, created, note, app],
                )?;
            }
        }
        let changes = store.write_connection()?.total_changes();
        let hits = store.history_search(json!({"query": "测试历史", "limit": 3}))?;
        assert_eq!(hits["returned"], 3);
        let ids: Vec<&str> = hits["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["history_id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, vec!["older-3", "older-2", "older-1"]);
        assert_eq!(store.write_connection()?.total_changes(), changes);

        {
            let conn = store.write_connection()?;
            conn.execute(
                "INSERT INTO clipboard_items(id,kind,sub_kind,content,search_text,content_hash,created_at,updated_at,
                     is_sensitive,is_favorite,note,source_app_id)
                 VALUES('mid-valid','text','plain','测试历史首批合法项','测试历史首批合法项','mid-valid',
                     '2025-01-01T00:01:20.500Z','2025-01-01T00:01:20.500Z',0,0,'','ok')",
                [],
            )?;
        }
        let changes_after_mid = store.write_connection()?.total_changes();
        let mixed = store.history_search(json!({"query": "测试历史", "limit": 3}))?;
        assert_eq!(mixed["returned"], 3);
        let mixed_ids: Vec<&str> = mixed["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["history_id"].as_str().unwrap())
            .collect();
        assert_eq!(mixed_ids, vec!["mid-valid", "older-3", "older-2"]);

        let empty = store.history_search(json!({"query": "测试历史屏蔽项", "limit": 5}))?;
        assert_eq!(empty["returned"], 0);
        assert_eq!(empty["items"], json!([]));

        assert_eq!(store.write_connection()?.total_changes(), changes_after_mid);
        assert!(store.read_connection()?.is_readonly(rusqlite::MAIN_DB)?);
        drop(store);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn history_excludes_items_in_hidden_original_or_favorite_groups_even_with_public_groups()
    -> Result<()> {
        let dir = std::env::temp_dir().join(format!("orbment-history-groups-{}", Uuid::new_v4()));
        let store = ClipboardStore::open(&dir, &ClipboardConfig::default())?;
        let public_a = store.create_group("Public A", "")?;
        let public_b = store.create_group("Public B", "")?;
        let mut hidden = store.create_group("Hidden Group", "")?;
        hidden.is_hidden = true;
        store.save_group(&hidden)?;

        let pub_only = store.insert_text("多组测试 公开条目")?.unwrap();
        store.set_group(pub_only, Some(&public_a.id))?;
        store.add_favorite_group(pub_only, &public_b.id)?;

        let orig_hidden = store.insert_text("多组测试 原始隐藏但加入公开组")?.unwrap();
        store.set_group(orig_hidden, Some(&hidden.id))?;
        store.add_favorite_group(orig_hidden, &public_a.id)?;

        let fav_hidden = store.insert_text("多组测试 公开原始但关联隐藏组")?.unwrap();
        store.set_group(fav_hidden, Some(&public_a.id))?;
        store.add_favorite_group(fav_hidden, &hidden.id)?;

        let mixed_fav = store
            .insert_text("多组测试 无原始组但关联公开与隐藏组")?
            .unwrap();
        store.add_favorite_group(mixed_fav, &public_a.id)?;
        store.add_favorite_group(mixed_fav, &hidden.id)?;

        let id_of = |seq: i64| -> Result<String> { Ok(store.get(seq)?.unwrap().id) };
        let pub_id = id_of(pub_only)?;
        let orig_hidden_id = id_of(orig_hidden)?;
        let fav_hidden_id = id_of(fav_hidden)?;
        let mixed_fav_id = id_of(mixed_fav)?;

        let changes = store.write_connection()?.total_changes();
        let hits = store.history_search(json!({"query": "多组测试", "limit": 10}))?;
        assert_eq!(hits["returned"], 1);
        assert_eq!(hits["items"][0]["history_id"], pub_id);
        assert!(hits["items"][0].get("group_ids").is_none());
        assert!(hits["items"][0].get("group_id").is_none());

        let visible_item = store.history_get(json!({"history_id": pub_id}))?;
        assert_eq!(visible_item["history_id"], pub_id);
        assert!(visible_item.get("group_ids").is_none());
        assert!(visible_item.get("group_id").is_none());
        for blocked_id in [&orig_hidden_id, &fav_hidden_id, &mixed_fav_id] {
            assert_eq!(
                store
                    .history_get(json!({"history_id": blocked_id}))
                    .unwrap_err()
                    .to_string(),
                "Clipboard history item unavailable"
            );
        }
        assert_eq!(store.write_connection()?.total_changes(), changes);

        store.remove_favorite_group(mixed_fav, &hidden.id)?;
        let after_remove = store.history_search(json!({"query": "多组测试", "limit": 10}))?;
        assert_eq!(after_remove["returned"], 2);
        assert_eq!(
            store.history_get(json!({"history_id": mixed_fav_id}))?["history_id"],
            mixed_fav_id
        );

        drop(store);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn history_search_covers_long_text_tail_and_boundary_while_staying_read_only_and_private()
    -> Result<()> {
        let dir = std::env::temp_dir().join(format!("orbment-history-long-{}", Uuid::new_v4()));
        let mut config = ClipboardConfig::default();
        config.filters.excluded_app_ids.push("blocked.exe".into());

        let mut safe_body = "a".repeat(orbment_core::clipboard_content::SEARCH_TEXT_LIMIT - 6);
        safe_body.push_str("MCP_CROSS_SEAM");
        safe_body.push_str(&"b".repeat(8_000));
        safe_body.push_str("MCP_TAIL_OK 尾");

        let mut secret_tail = "s".repeat(orbment_core::clipboard_content::SEARCH_TEXT_LIMIT + 1000);
        secret_tail.push_str("MCP_TAIL_OK Bearer synthetic_secret_999999");

        let mut hidden_body = "h".repeat(orbment_core::clipboard_content::SEARCH_TEXT_LIMIT + 1000);
        hidden_body.push_str("MCP_TAIL_OK");

        // Pre-populate legacy rows before ClipboardStore::open so backfill has not run yet.
        {
            let conn = orbment_core::db::open(&dir)?;
            conn.execute_batch(
                "INSERT INTO clipboard_groups(id,name,icon,is_hidden,created_at,updated_at)
                   VALUES ('hidden','Hidden','',1,'','');
                 INSERT INTO clipboard_apps(id,name,bundle_or_exe,created_at,updated_at) VALUES
                   ('ok','Editor','editor.exe','',''),
                   ('excluded','Blocked','blocked.exe','','');",
            )?;
            for (id, body, group_id, app_id) in [
                ("legacy-safe", safe_body.as_str(), None, "ok"),
                ("legacy-secret", secret_tail.as_str(), None, "ok"),
                ("legacy-hidden", hidden_body.as_str(), Some("hidden"), "ok"),
                ("legacy-excluded", hidden_body.as_str(), None, "excluded"),
            ] {
                conn.execute(
                    "INSERT INTO clipboard_items(id,kind,sub_kind,content,search_text,content_hash,created_at,updated_at,source_app_id,group_id)
                     VALUES(?1,'text','plain',?2,?3,?1,'2025-01-01T00:00:00.000Z','2025-01-01T00:00:00.000Z',?4,?5)",
                    params![
                        id,
                        body,
                        orbment_core::clipboard_content::truncate_search_text(body),
                        app_id,
                        group_id
                    ],
                )?;
            }
        }

        let store = ClipboardStore::open(&dir, &config)?;
        assert!(!store.is_long_text_backfill_done());
        let changes = store.write_connection()?.total_changes();
        for term in ["MCP_CROSS_SEAM", "MCP_TAIL_OK", "尾"] {
            let hits = store.history_search(json!({"query": term, "limit": 10}))?;
            assert_eq!(hits["returned"], 1, "pre-backfill {term}");
            assert_eq!(hits["items"][0]["history_id"], "legacy-safe");
            assert_eq!(
                hits["items"][0]["preview"]
                    .as_str()
                    .unwrap()
                    .chars()
                    .count(),
                160
            );
        }
        assert_eq!(store.write_connection()?.total_changes(), changes);
        assert!(store.read_connection()?.is_readonly(rusqlite::MAIN_DB)?);

        // Complete backfill and verify read-only MCP search matches identically via FTS5.
        assert!(store.backfill_long_text_batch(32, || false)?.done);
        let changes_after = store.write_connection()?.total_changes();
        for term in ["MCP_CROSS_SEAM", "MCP_TAIL_OK", "尾"] {
            let hits = store.history_search(json!({"query": term, "limit": 10}))?;
            assert_eq!(hits["returned"], 1, "post-backfill {term}");
            assert_eq!(hits["items"][0]["history_id"], "legacy-safe");
        }
        assert_eq!(store.write_connection()?.total_changes(), changes_after);

        drop(store);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn history_search_matches_image_tags_while_preserving_shape_and_privacy() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("orbment-history-tags-{}", Uuid::new_v4()));
        let store = ClipboardStore::open(&dir, &ClipboardConfig::default())?;
        let mut hidden = store.create_group("Hidden Images", "")?;
        hidden.is_hidden = true;
        store.save_group(&hidden)?;

        let public_seq = store
            .save_png_capture(b"public-img-bytes", (20, 20), None)?
            .unwrap();
        let (public_content, _) = store.image_tags(public_seq)?.unwrap();
        store.set_ocr_text(public_seq, &public_content, "summer")?;
        store.set_image_tags(public_seq, &public_content, "海边 日落 帆船")?;
        let public_id = store.get(public_seq)?.unwrap().id;

        let hidden_seq = store
            .save_png_capture(b"hidden-img-bytes", (20, 20), None)?
            .unwrap();
        let (hidden_content, _) = store.image_tags(hidden_seq)?.unwrap();
        store.set_group(hidden_seq, Some(&hidden.id))?;
        store.set_image_tags(hidden_seq, &hidden_content, "海边 隐藏照片")?;
        let hidden_id = store.get(hidden_seq)?.unwrap().id;

        let secret_seq = store
            .save_png_capture(b"secret-img-bytes", (20, 20), None)?
            .unwrap();
        let (secret_content, _) = store.image_tags(secret_seq)?.unwrap();
        store.set_image_tags(
            secret_seq,
            &secret_content,
            "海边 password=synthetic_secret_999",
        )?;
        let secret_id = store.get(secret_seq)?.unwrap().id;

        let hits = store.history_search(json!({"query": "海边", "limit": 10}))?;
        assert_eq!(hits["returned"], 1);
        let hit = &hits["items"][0];
        assert_eq!(hit["history_id"], public_id);
        assert_eq!(hit["preview"], "summer");
        assert!(hit.get("image_tags").is_none());
        assert!(!hit.to_string().contains(&public_content));

        let detail = store.history_get(json!({"history_id": public_id}))?;
        assert_eq!(detail["content"], "summer");
        assert!(detail.get("image_tags").is_none());
        assert!(!detail.to_string().contains(&public_content));

        for blocked in [hidden_id, secret_id] {
            assert!(store.history_get(json!({"history_id": blocked})).is_err());
        }

        drop(store);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }
}
