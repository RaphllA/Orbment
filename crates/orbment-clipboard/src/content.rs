pub use orbment_core::clipboard_content::{
    html_plain, is_sensitive, rtf_plain, truncate_search_text,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextTransform {
    /// Collapse horizontal whitespace and repeated blank lines while preserving paragraphs.
    CleanWhitespace,
    /// Collapse every run of whitespace (including line breaks) into one ASCII space.
    SingleLine,
}

/// Cleans leading/trailing and intra-line excess whitespace while preserving line/paragraph breaks.
pub fn clean_whitespace_keep_paragraphs(text: &str) -> String {
    let mut out = String::with_capacity(text.len().min(4096));
    let mut pending_newlines = 0u8;
    let mut pending_space = false;
    let mut has_output = false;
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            if has_output {
                pending_newlines = pending_newlines.saturating_add(1).min(2);
            }
            pending_space = false;
        } else if ch == '\n' {
            if has_output {
                pending_newlines = pending_newlines.saturating_add(1).min(2);
            }
            pending_space = false;
        } else if ch.is_whitespace() {
            if has_output && pending_newlines == 0 {
                pending_space = true;
            }
        } else {
            if has_output {
                if pending_newlines > 0 {
                    for _ in 0..pending_newlines {
                        out.push('\n');
                    }
                } else if pending_space {
                    out.push(' ');
                }
            }
            pending_newlines = 0;
            pending_space = false;
            has_output = true;
            out.push(ch);
        }
    }
    out
}

/// Collapses all runs of whitespace into a single ASCII space and trims both ends.
pub fn collapse_to_single_line(text: &str) -> String {
    let mut out = String::with_capacity(text.len().min(4096));
    let mut pending_space = false;
    let mut has_output = false;
    for ch in text.chars() {
        if ch.is_whitespace() {
            if has_output {
                pending_space = true;
            }
        } else {
            if pending_space {
                out.push(' ');
                pending_space = false;
            }
            has_output = true;
            out.push(ch);
        }
    }
    out
}

pub fn transform_text(text: &str, transform: TextTransform) -> String {
    match transform {
        TextTransform::CleanWhitespace => clean_whitespace_keep_paragraphs(text),
        TextTransform::SingleLine => collapse_to_single_line(text),
    }
}

/// Redaction is a presentation boundary; the database and clipboard retain the original.
pub fn display_text(text: &str, sensitive: bool, redact: bool) -> String {
    if sensitive && redact {
        "••••••••".to_owned()
    } else {
        text.to_owned()
    }
}

pub(crate) fn sub_kind(text: &str) -> &'static str {
    let value = text.trim();
    if value.starts_with("https://") || value.starts_with("http://") {
        "url"
    } else if value.starts_with('#')
        && matches!(value.len(), 4 | 7 | 9)
        && value[1..].bytes().all(|b| b.is_ascii_hexdigit())
    {
        "color"
    } else if !value.contains(char::is_whitespace)
        && value.contains('@')
        && value.rsplit('@').next().is_some_and(|v| v.contains('.'))
    {
        "email"
    } else if value.starts_with("\\\\")
        || value
            .as_bytes()
            .get(1..3)
            .is_some_and(|s| s == b":\\" || s == b":/")
    {
        "path"
    } else {
        "plain"
    }
}

/// Returns true when the CF_HTML fragment contains visible text outside markup
/// attributes, comments and non-rendered blocks. Used to keep mixed text+image
/// HTML while still preferring the actual image for image-only (or linked-image)
/// HTML snippets, without any network fetches.
pub(crate) fn html_has_visible_text(raw: &[u8]) -> bool {
    let fragment = html_fragment(raw);
    let text = String::from_utf8_lossy(fragment);
    let bytes = text.as_bytes();
    let mut index = 0usize;
    let mut skip_tag: Option<&'static str> = None;

    while index < bytes.len() {
        if bytes[index] == b'<' {
            if bytes[index..].starts_with(b"<!--") {
                index = match find_subslice(&bytes[index + 4..], b"-->") {
                    Some(rel) => index + 4 + rel + 3,
                    None => bytes.len(),
                };
                continue;
            }
            if let Some(&next) = bytes.get(index + 1)
                && (next.is_ascii_alphabetic() || matches!(next, b'/' | b'!' | b'?'))
            {
                let tag_end = find_tag_end(bytes, index + 1);
                let tag_body = &bytes[index + 1..tag_end];
                let closing = tag_body.first() == Some(&b'/');
                let name_start = usize::from(closing);
                let mut name_end = name_start;
                while name_end < tag_body.len()
                    && (tag_body[name_end].is_ascii_alphanumeric() || tag_body[name_end] == b'-')
                {
                    name_end += 1;
                }
                let name = &tag_body[name_start..name_end];
                let self_closing = tag_body
                    .iter()
                    .rev()
                    .find(|byte| !byte.is_ascii_whitespace())
                    == Some(&b'/');
                if let Some(expected) = skip_tag {
                    if closing && name.eq_ignore_ascii_case(expected.as_bytes()) {
                        skip_tag = None;
                    }
                } else if !closing && !self_closing {
                    skip_tag = non_visible_container(name);
                }
                index = (tag_end + 1).min(bytes.len());
                continue;
            }
        }
        let next_lt = bytes[index..]
            .iter()
            .position(|&byte| byte == b'<')
            .map_or(bytes.len(), |rel| index + rel);
        let chunk_end = if next_lt == index { index + 1 } else { next_lt };
        if skip_tag.is_none() && text_node_has_visible(&text[index..chunk_end]) {
            return true;
        }
        index = chunk_end;
    }
    false
}

fn html_fragment(raw: &[u8]) -> &[u8] {
    let text = String::from_utf8_lossy(raw);
    let offset = |key: &str| -> Option<usize> {
        text.lines()
            .find_map(|line| line.strip_prefix(key).and_then(|v| v.trim().parse().ok()))
    };
    if let (Some(start), Some(end)) = (offset("StartFragment:"), offset("EndFragment:"))
        && start <= end
        && end <= raw.len()
    {
        return &raw[start..end];
    }
    const START_MARKER: &[u8] = b"<!--StartFragment-->";
    const END_MARKER: &[u8] = b"<!--EndFragment-->";
    if let Some(start) = find_subslice(raw, START_MARKER) {
        let body_start = start + START_MARKER.len();
        if let Some(rel_end) = find_subslice(&raw[body_start..], END_MARKER) {
            return &raw[body_start..body_start + rel_end];
        }
    }
    let start = raw.iter().position(|byte| *byte == b'<').unwrap_or(0);
    &raw[start..]
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn find_tag_end(bytes: &[u8], mut index: usize) -> usize {
    let mut quote: Option<u8> = None;
    while index < bytes.len() {
        let byte = bytes[index];
        match quote {
            Some(q) if byte == q => quote = None,
            Some(_) => {}
            None if byte == b'"' || byte == b'\'' => quote = Some(byte),
            None if byte == b'>' => return index,
            None => {}
        }
        index += 1;
    }
    bytes.len()
}

fn non_visible_container(name: &[u8]) -> Option<&'static str> {
    [
        "script", "style", "noscript", "template", "head", "title", "svg",
    ]
    .into_iter()
    .find(|tag| name.eq_ignore_ascii_case(tag.as_bytes()))
}

fn is_ignorable_html_char(ch: char) -> bool {
    ch.is_whitespace()
        || ch.is_control()
        || matches!(
            ch,
            '\u{00A0}' | '\u{200B}'..='\u{200F}' | '\u{2060}' | '\u{FEFF}' | '\u{FFFC}'
        )
}

fn is_ignorable_entity(entity: &str) -> bool {
    if let Some(rest) = entity.strip_prefix('#') {
        let code = if let Some(hex) = rest.strip_prefix(['x', 'X']) {
            u32::from_str_radix(hex, 16).ok()
        } else {
            rest.parse::<u32>().ok()
        };
        return code
            .and_then(char::from_u32)
            .is_some_and(is_ignorable_html_char);
    }
    matches!(
        entity.to_ascii_lowercase().as_str(),
        "nbsp"
            | "ensp"
            | "emsp"
            | "thinsp"
            | "hairsp"
            | "zwnj"
            | "zwj"
            | "lrm"
            | "rlm"
            | "tab"
            | "newline"
    )
}

fn text_node_has_visible(segment: &str) -> bool {
    let mut rest = segment;
    while let Some(ch) = rest.chars().next() {
        if ch == '&'
            && let Some(semi) = rest[1..].find(';')
            && semi > 0
            && semi <= 16
        {
            let entity = &rest[1..1 + semi];
            if entity
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'#')
            {
                if !is_ignorable_entity(entity) {
                    return true;
                }
                rest = &rest[2 + semi..];
                continue;
            }
        }
        if !is_ignorable_html_char(ch) {
            return true;
        }
        rest = &rest[ch.len_utf8()..];
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sensitive_original_survives_display_redaction() {
        let secret = "api_key=abcdefghijklmno";
        assert!(is_sensitive(secret));
        assert_ne!(display_text(secret, true, true), secret);
        assert_eq!(display_text(secret, true, false), secret);
    }

    #[test]
    fn html_visible_text_distinguishes_mixed_rich_html_from_single_linked_image() {
        let cf_html = |fragment: &str| {
            let prefix = "<html><body><!--StartFragment-->";
            let suffix = "<!--EndFragment--></body></html>";
            let header_len = 97usize;
            let start_html = header_len;
            let start_fragment = start_html + prefix.len();
            let end_fragment = start_fragment + fragment.len();
            let end_html = end_fragment + suffix.len();
            format!(
                "Version:0.9\r\nStartHTML:{start_html:08}\r\nEndHTML:{end_html:08}\r\nStartFragment:{start_fragment:08}\r\nEndFragment:{end_fragment:08}\r\n{prefix}{fragment}{suffix}"
            )
        };
        let single_gif = cf_html(r#"<img src="https://example.com/a.gif" alt="大笑">"#);
        let linked_jpg = cf_html(
            r#"<a href="https://example.com/post">  <img src="https://example.com/p.jpg" alt="封面" title="点击">&nbsp;</a>"#,
        );
        let styled_picture = cf_html(
            r#"<style>.x{color:red}</style><!-- 注释 --><figure><a href="https://example.com"><picture><source srcset="a.webp"><img src="a.png" alt="a>b"></picture></a></figure>&#x200b;"#,
        );
        let object_placeholder = cf_html("<span>\u{FFFC}\u{200B}</span><img src=\"a.png\">");
        for image_only in [single_gif, linked_jpg, styled_picture, object_placeholder] {
            assert!(
                !html_has_visible_text(image_only.as_bytes()),
                "expected image-only html: {image_only}"
            );
        }

        for fragment in [
            r#"<p>今天的数据报告</p><img src="https://example.com/chart.png">"#,
            r#"<a href="https://example.com"><img src="icon.png">查看详情</a>"#,
            r#"<figure><img src="a.png"><figcaption>图 1：系统架构</figcaption></figure>"#,
            r#"&copy; <img src="a.png">"#,
        ] {
            let mixed = cf_html(fragment);
            assert!(
                html_has_visible_text(mixed.as_bytes()),
                "expected visible text in html: {mixed}"
            );
        }
    }

    #[test]
    fn clean_whitespace_preserves_paragraphs_and_normalizes_spaces() {
        let input = "  \r\n  第一段\t\t有　　多余   空格  \r\n  第二行   续写 \n \t \r\n\n\n   第二段   结尾  \n\n";
        assert_eq!(
            clean_whitespace_keep_paragraphs(input),
            "第一段 有 多余 空格\n第二行 续写\n\n第二段 结尾"
        );
        assert_eq!(clean_whitespace_keep_paragraphs("a\rb\r\rc"), "a\nb\n\nc");
        assert_eq!(clean_whitespace_keep_paragraphs("  \t\r\n\u{3000} "), "");
    }

    #[test]
    fn collapse_to_single_line_replaces_every_whitespace_run_with_one_space() {
        let input = " \r\n 第一段   有\t空白 \n\n 第二段\u{3000}第三段 \r\n ";
        assert_eq!(
            collapse_to_single_line(input),
            "第一段 有 空白 第二段 第三段"
        );
        assert_eq!(collapse_to_single_line(" \n\t\r "), "");
        assert_eq!(
            transform_text("  a \n\n b  ", TextTransform::SingleLine),
            "a b"
        );
        assert_eq!(
            transform_text("  a \n\n\n b  ", TextTransform::CleanWhitespace),
            "a\n\nb"
        );
    }
}
