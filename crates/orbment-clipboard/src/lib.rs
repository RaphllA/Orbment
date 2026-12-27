//! Event-driven clipboard capture, persistence and native write/paste operations.
mod content;
mod listener;
mod native;
mod paste;
mod store;
mod types;

pub use content::{
    TextTransform, clean_whitespace_keep_paragraphs, collapse_to_single_line, display_text,
    is_sensitive, transform_text, truncate_search_text,
};
pub use listener::ClipboardService;
pub use orbment_core::config::ClipboardConfig;
pub use paste::paste_key_sequence;
pub use store::{BackfillProgress, ClipboardStore};
pub use types::{
    CleanupReport, ClipboardGroup, ClipboardItem, ClipboardQuery, DeleteOptions, WriteContent,
    WriteOptions,
};
