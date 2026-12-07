use pulldown_cmark::{CodeBlockKind, Event as MdEvent, Options, Parser, Tag, TagEnd};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::borrow::Cow;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RenderInline {
    Text { text: String },
    Bold { text: String },
    Italic { text: String },
    Code { code: String },
    Link { label: String, url: String },
    Mention { prefix: String, target: String }, // @chat or @@team
    MathInline { latex: String },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RenderBlock {
    Heading {
        level: u8,
        inlines: Vec<RenderInline>,
    },
    Paragraph {
        inlines: Vec<RenderInline>,
    },
    CodeBlock {
        language: String,
        code: String,
        line_count: usize,
    },
    Table {
        headers: Vec<String>,
        rows: Vec<Vec<String>>,
    },
    List {
        ordered: bool,
        items: Vec<Vec<RenderInline>>,
    },
    BlockQuote {
        text: String,
    },
    MathBlock {
        latex: String,
    },
    ThematicBreak,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CachedMarkdownBlock {
    pub block_hash: String,
    pub block: RenderBlock,
}

/// Off-main-thread incremental Markdown AST cache.
/// Splits streaming output into stable completed segments (which freeze immutably) and only
/// re-parses the trailing active segment -> O(1) work per streamed token instead of O(N^2)!
#[derive(Debug, Default)]
pub struct IncrementalMarkdownCache {
    frozen_prefix: String,
    frozen_blocks: Vec<CachedMarkdownBlock>,
    last_tail_blocks: Vec<CachedMarkdownBlock>,
    tail_reparses: u64,
}

impl IncrementalMarkdownCache {
    pub fn update(&mut self, full_markdown: &str) -> Vec<CachedMarkdownBlock> {
        let prefix_len = self.frozen_prefix.len();
        let prefix_valid = full_markdown.len() >= prefix_len
            && full_markdown.is_char_boundary(prefix_len)
            && full_markdown.as_bytes().starts_with(self.frozen_prefix.as_bytes());
        if !prefix_valid {
            // Rewind, replacement, or UTF-8 boundary shift: reset cleanly with zero stale blocks.
            self.frozen_prefix.clear();
            self.frozen_blocks.clear();
        }

        // Find the latest safe split boundary (blank line outside fenced code & display-math blocks)
        let split_at = find_safe_freeze_boundary(full_markdown);
        if split_at > self.frozen_prefix.len() {
            let newly_frozen = &full_markdown[self.frozen_prefix.len()..split_at];
            let parsed = parse_markdown_blocks(newly_frozen);
            for block in parsed {
                let hash = hash_block(&block);
                self.frozen_blocks.push(CachedMarkdownBlock {
                    block_hash: hash,
                    block,
                });
            }
            self.frozen_prefix.push_str(newly_frozen);
        }

        let tail = &full_markdown[self.frozen_prefix.len()..];
        self.tail_reparses += 1;
        self.last_tail_blocks = parse_markdown_blocks(tail)
            .into_iter()
            .map(|block| CachedMarkdownBlock {
                block_hash: hash_block(&block),
                block,
            })
            .collect();

        let mut all = Vec::with_capacity(self.frozen_blocks.len() + self.last_tail_blocks.len());
        all.extend(self.frozen_blocks.iter().cloned());
        all.extend(self.last_tail_blocks.iter().cloned());
        all
    }

    pub fn frozen_count(&self) -> usize {
        self.frozen_blocks.len()
    }

    pub fn tail_reparses(&self) -> u64 {
        self.tail_reparses
    }
}

fn update_code_fence_state(line: &str, fence: &mut Option<(char, usize)>) {
    let trimmed = line.trim_start();
    if let Some((open_ch, open_len)) = *fence {
        let close = trimmed.trim_end();
        if close.len() >= open_len && close.bytes().all(|b| b == open_ch as u8) {
            *fence = None;
        }
        return;
    }
    let first = match trimmed.bytes().next() {
        Some(b'`') => '`',
        Some(b'~') => '~',
        _ => return,
    };
    let count = trimmed.bytes().take_while(|&b| b == first as u8).count();
    if count >= 3 {
        let rest = &trimmed[count..];
        if first == '`' && rest.contains('`') {
            return;
        }
        *fence = Some((first, count));
    }
}

fn find_safe_freeze_boundary(src: &str) -> usize {
    let mut fence: Option<(char, usize)> = None;
    let mut in_math = false;
    let mut last_safe = 0usize;
    let mut offset = 0usize;

    for line in src.split_inclusive('\n') {
        let trimmed = line.trim();
        if !in_math {
            if fence.is_none() && trimmed == "$$" {
                in_math = true;
            } else {
                update_code_fence_state(line, &mut fence);
            }
        } else if trimmed == "$$" {
            in_math = false;
        }
        offset += line.len();
        if fence.is_none() && !in_math && trimmed.is_empty() {
            last_safe = offset;
        }
    }
    last_safe
}

fn hash_block(block: &RenderBlock) -> String {
    let json = serde_json::to_vec(block).unwrap_or_default();
    hex::encode(&Sha256::digest(&json)[..8])
}

pub fn parse_markdown_blocks(markdown: &str) -> Vec<RenderBlock> {
    if markdown.trim().is_empty() {
        return Vec::new();
    }

    // Handle standalone $$ ... $$ math blocks cleanly before pulldown-cmark,
    // ignoring $$ lines inside fenced code blocks (``` / ~~~).
    let mut blocks = Vec::new();
    let mut current_md = String::new();
    let mut fence: Option<(char, usize)> = None;
    let mut in_math = false;
    let mut math_buf = String::new();

    for line in markdown.lines() {
        if !in_math {
            if fence.is_none() && line.trim() == "$$" {
                if !current_md.trim().is_empty() {
                    parse_cmark_segment(&current_md, &mut blocks);
                    current_md.clear();
                }
                in_math = true;
                continue;
            }
            update_code_fence_state(line, &mut fence);
            current_md.push_str(line);
            current_md.push('\n');
        } else if line.trim() == "$$" {
            blocks.push(RenderBlock::MathBlock {
                latex: math_buf.trim().to_string(),
            });
            math_buf.clear();
            in_math = false;
        } else {
            math_buf.push_str(line);
            math_buf.push('\n');
        }
    }
    if in_math && !math_buf.trim().is_empty() {
        blocks.push(RenderBlock::MathBlock {
            latex: math_buf.trim().to_string(),
        });
    }
    if !current_md.trim().is_empty() {
        parse_cmark_segment(&current_md, &mut blocks);
    }
    blocks
}

fn pick_bold_sentinel(s: &str) -> Option<char> {
    // Private Use Area scalar (Unicode category Co: neither whitespace nor punctuation in CommonMark).
    (0xE000u32..=0xF8FFu32)
        .filter_map(char::from_u32)
        .find(|&ch| !s.contains(ch))
}

fn strip_sentinel<'a>(s: &'a str, sentinel: Option<char>) -> Cow<'a, str> {
    match sentinel {
        Some(ch) if s.contains(ch) => Cow::Owned(s.replace(ch, "")),
        _ => Cow::Borrowed(s),
    }
}

fn is_thematic_break_line(trimmed: &str) -> bool {
    let mut marker: Option<u8> = None;
    let mut count = 0usize;
    for b in trimmed.bytes() {
        match b {
            b'*' | b'-' | b'_' => {
                if let Some(m) = marker {
                    if m != b {
                        return false;
                    }
                } else {
                    marker = Some(b);
                }
                count += 1;
            }
            b' ' | b'\t' => {}
            _ => return false,
        }
    }
    count >= 3
}

fn is_list_item_start(trimmed: &str) -> bool {
    if trimmed.starts_with("- ") || trimmed.starts_with("* ") || trimmed.starts_with("+ ") {
        return true;
    }
    let bytes = trimmed.as_bytes();
    let digits = bytes.iter().take_while(|b| b.is_ascii_digit()).count();
    digits > 0
        && digits <= 9
        && bytes.get(digits).is_some_and(|&b| b == b'.' || b == b')')
        && bytes.get(digits + 1).is_some_and(|&b| b == b' ' || b == b'\t')
}

fn find_inline_code_close(bytes: &[u8], after_open: usize, tick_len: usize) -> Option<usize> {
    let mut j = after_open;
    while j < bytes.len() {
        if bytes[j] == b'`' {
            let mut run = 1usize;
            while j + run < bytes.len() && bytes[j + run] == b'`' {
                run += 1;
            }
            if run == tick_len {
                return Some(j);
            }
            j += run;
        } else {
            j += 1;
        }
    }
    None
}

fn normalize_cjk_bold_chunk(chunk: &str, sentinel: char, out: &mut String) {
    if !chunk.contains("**") {
        out.push_str(chunk);
        return;
    }

    let bytes = chunk.as_bytes();
    let mut open_bold: Vec<usize> = Vec::new();
    let mut open_bold_italic: Vec<usize> = Vec::new();
    let mut insertions: Vec<usize> = Vec::new();
    let mut i = 0usize;

    while i < bytes.len() {
        match bytes[i] {
            b'\\' => {
                if i + 1 < bytes.len() && bytes[i + 1].is_ascii_punctuation() {
                    i += 2;
                } else {
                    i += 1;
                }
            }
            b'`' => {
                let mut tick_len = 1usize;
                while i + tick_len < bytes.len() && bytes[i + tick_len] == b'`' {
                    tick_len += 1;
                }
                if let Some(close) = find_inline_code_close(bytes, i + tick_len, tick_len) {
                    i = close + tick_len;
                } else {
                    i += tick_len;
                }
            }
            b'*' => {
                let mut run_len = 1usize;
                while i + run_len < bytes.len() && bytes[i + run_len] == b'*' {
                    run_len += 1;
                }
                if run_len == 2 || run_len == 3 {
                    let prev_char = chunk[..i].chars().next_back();
                    let next_char = chunk[i + run_len..].chars().next();
                    let can_open = next_char.is_some_and(|c| !c.is_whitespace());
                    let can_close = prev_char.is_some_and(|c| !c.is_whitespace());
                    let stack = if run_len == 2 {
                        &mut open_bold
                    } else {
                        &mut open_bold_italic
                    };
                    if can_close && !stack.is_empty() {
                        let open_end = stack.pop().unwrap();
                        insertions.push(open_end);
                        insertions.push(i);
                    } else if can_open {
                        stack.push(i + run_len);
                    }
                }
                i += run_len;
            }
            _ => {
                let ch_len = chunk[i..].chars().next().map_or(1, char::len_utf8);
                i += ch_len;
            }
        }
    }

    if insertions.is_empty() {
        out.push_str(chunk);
        return;
    }

    insertions.sort_unstable();
    let mut cursor = 0usize;
    for pos in insertions {
        out.push_str(&chunk[cursor..pos]);
        out.push(sentinel);
        cursor = pos;
    }
    out.push_str(&chunk[cursor..]);
}

/// Code-fence and inline-code aware CJK-friendly bold normalizer.
/// CommonMark refuses `**...**` when punctuation adjoins CJK characters (e.g. `**原因：**测试`,
/// `**「测试」**内容`, `**本机 Hub（`127.0.0.1:7850`）**：**是新 Rust Hub**`). Wrapping matched
/// delimiters internally with an unused PUA sentinel ensures pulldown-cmark treats them as valid
/// left/right-flanking emphasis runs; the sentinel is stripped from every emitted text node.
fn normalize_cjk_bold<'a>(markdown: &'a str) -> (Cow<'a, str>, Option<char>) {
    if !markdown.contains("**") {
        return (Cow::Borrowed(markdown), None);
    }
    let Some(sentinel) = pick_bold_sentinel(markdown) else {
        return (Cow::Borrowed(markdown), None);
    };

    let mut out = String::with_capacity(markdown.len() + 32);
    let mut chunk = String::new();
    let mut fence: Option<(char, usize)> = None;

    for line in markdown.split_inclusive('\n') {
        let was_in_fence = fence.is_some();
        update_code_fence_state(line, &mut fence);
        if was_in_fence || fence.is_some() {
            if !chunk.is_empty() {
                normalize_cjk_bold_chunk(&chunk, sentinel, &mut out);
                chunk.clear();
            }
            out.push_str(line);
            continue;
        }

        let trimmed = line.trim();
        if trimmed.is_empty() || is_thematic_break_line(trimmed) {
            if !chunk.is_empty() {
                normalize_cjk_bold_chunk(&chunk, sentinel, &mut out);
                chunk.clear();
            }
            out.push_str(line);
        } else if trimmed.starts_with('#') {
            if !chunk.is_empty() {
                normalize_cjk_bold_chunk(&chunk, sentinel, &mut out);
                chunk.clear();
            }
            normalize_cjk_bold_chunk(line, sentinel, &mut out);
        } else if is_list_item_start(trimmed) {
            if !chunk.is_empty() {
                normalize_cjk_bold_chunk(&chunk, sentinel, &mut out);
                chunk.clear();
            }
            chunk.push_str(line);
        } else {
            chunk.push_str(line);
        }
    }
    if !chunk.is_empty() {
        normalize_cjk_bold_chunk(&chunk, sentinel, &mut out);
    }

    (Cow::Owned(out), Some(sentinel))
}

fn parse_cmark_segment(markdown: &str, out: &mut Vec<RenderBlock>) {
    let (normalized, sentinel) = normalize_cjk_bold(markdown);
    let mut opts = Options::empty();
    opts.insert(Options::ENABLE_TABLES);
    opts.insert(Options::ENABLE_STRIKETHROUGH);
    opts.insert(Options::ENABLE_TASKLISTS);

    let parser = Parser::new_ext(&normalized, opts);

    let mut heading_level: Option<u8> = None;
    let mut in_paragraph = false;
    let mut in_code_block: Option<(String, String)> = None;
    let mut in_blockquote = false;
    let mut blockquote_text = String::new();

    let mut list_stack: Vec<(bool, Vec<Vec<RenderInline>>)> = Vec::new();
    let mut item_inlines_stack: Vec<Vec<RenderInline>> = Vec::new();

    let mut in_table = false;
    let mut in_table_head = false;
    let mut table_headers: Vec<String> = Vec::new();
    let mut table_rows: Vec<Vec<String>> = Vec::new();
    let mut current_row: Vec<String> = Vec::new();
    let mut current_cell = String::new();

    let mut inlines: Vec<RenderInline> = Vec::new();
    let mut bold = false;
    let mut italic = false;
    let mut active_link: Option<(String, String)> = None;

    for event in parser {
        match event {
            MdEvent::Start(tag) => match tag {
                Tag::Heading { level, .. } => {
                    heading_level = Some(level as u8);
                    inlines.clear();
                }
                Tag::Paragraph => {
                    if !in_blockquote && item_inlines_stack.is_empty() {
                        in_paragraph = true;
                        inlines.clear();
                    } else if !in_blockquote && !item_inlines_stack.is_empty() && !inlines.is_empty() {
                        inlines.push(RenderInline::Text { text: "\n".into() });
                    }
                }
                Tag::CodeBlock(kind) => {
                    let lang = match kind {
                        CodeBlockKind::Fenced(l) => l.to_string(),
                        CodeBlockKind::Indented => String::new(),
                    };
                    in_code_block = Some((lang, String::new()));
                }
                Tag::BlockQuote(_) => {
                    in_blockquote = true;
                    blockquote_text.clear();
                }
                Tag::List(start) => {
                    list_stack.push((start.is_some(), Vec::new()));
                }
                Tag::Item => {
                    item_inlines_stack.push(std::mem::take(&mut inlines));
                }
                Tag::Table(_) => {
                    in_table = true;
                    table_headers.clear();
                    table_rows.clear();
                }
                Tag::TableHead => {
                    in_table_head = true;
                    current_row.clear();
                }
                Tag::TableRow => {
                    current_row.clear();
                }
                Tag::TableCell => {
                    current_cell.clear();
                }
                Tag::Strong => bold = true,
                Tag::Emphasis => italic = true,
                Tag::Link { dest_url, .. } => {
                    if !in_table && !in_blockquote {
                        active_link = Some((
                            String::new(),
                            strip_sentinel(&dest_url, sentinel).into_owned(),
                        ));
                    }
                }
                _ => {}
            },
            MdEvent::End(tag) => match tag {
                TagEnd::Heading(_) => {
                    if let Some(level) = heading_level.take() {
                        out.push(RenderBlock::Heading {
                            level,
                            inlines: std::mem::take(&mut inlines),
                        });
                    }
                }
                TagEnd::Paragraph => {
                    if in_paragraph {
                        in_paragraph = false;
                        if !inlines.is_empty() {
                            out.push(RenderBlock::Paragraph {
                                inlines: std::mem::take(&mut inlines),
                            });
                        }
                    }
                }
                TagEnd::CodeBlock => {
                    if let Some((language, code)) = in_code_block.take() {
                        let line_count = code.lines().count().max(1);
                        out.push(RenderBlock::CodeBlock {
                            language,
                            code,
                            line_count,
                        });
                    }
                }
                TagEnd::BlockQuote(_) => {
                    in_blockquote = false;
                    out.push(RenderBlock::BlockQuote {
                        text: blockquote_text.trim().to_string(),
                    });
                    blockquote_text.clear();
                }
                TagEnd::Item => {
                    let finished = std::mem::replace(
                        &mut inlines,
                        item_inlines_stack.pop().unwrap_or_default(),
                    );
                    if let Some((_, ref mut items)) = list_stack.last_mut() {
                        items.push(finished);
                    }
                }
                TagEnd::List(_) => {
                    if let Some((ordered, items)) = list_stack.pop() {
                        if list_stack.is_empty() {
                            out.push(RenderBlock::List { ordered, items });
                        } else {
                            let indent = "  ".repeat(list_stack.len());
                            for (idx, sub_item) in items.into_iter().enumerate() {
                                let marker = if ordered {
                                    format!("{}. ", idx + 1)
                                } else {
                                    "• ".to_string()
                                };
                                let prefix = if inlines.is_empty() {
                                    format!("{}{}", indent, marker)
                                } else {
                                    format!("\n{}{}", indent, marker)
                                };
                                inlines.push(RenderInline::Text { text: prefix });
                                inlines.extend(sub_item);
                            }
                        }
                    }
                }
                TagEnd::TableCell => {
                    current_row.push(current_cell.trim().to_string());
                    current_cell.clear();
                }
                TagEnd::TableHead => {
                    in_table_head = false;
                    table_headers = std::mem::take(&mut current_row);
                }
                TagEnd::TableRow => {
                    if !in_table_head {
                        table_rows.push(std::mem::take(&mut current_row));
                    }
                }
                TagEnd::Table => {
                    in_table = false;
                    out.push(RenderBlock::Table {
                        headers: std::mem::take(&mut table_headers),
                        rows: std::mem::take(&mut table_rows),
                    });
                }
                TagEnd::Strong => bold = false,
                TagEnd::Emphasis => italic = false,
                TagEnd::Link => {
                    if let Some((label, url)) = active_link.take() {
                        inlines.push(RenderInline::Link { label, url });
                    }
                }
                _ => {}
            },
            MdEvent::Text(t) => {
                let cleaned = strip_sentinel(&t, sentinel);
                if let Some((_, ref mut code)) = in_code_block {
                    code.push_str(&cleaned);
                } else if cleaned.is_empty() {
                    continue;
                } else if in_table {
                    current_cell.push_str(&cleaned);
                } else if in_blockquote {
                    blockquote_text.push_str(&cleaned);
                } else if let Some((ref mut label, _)) = active_link {
                    label.push_str(&cleaned);
                } else if bold {
                    inlines.push(RenderInline::Bold {
                        text: cleaned.into_owned(),
                    });
                } else if italic {
                    inlines.push(RenderInline::Italic {
                        text: cleaned.into_owned(),
                    });
                } else {
                    tokenize_mentions_and_math(&cleaned, &mut inlines);
                }
            }
            MdEvent::Code(c) => {
                let cleaned = strip_sentinel(&c, sentinel);
                if in_table {
                    current_cell.push_str(&cleaned);
                } else if in_blockquote {
                    blockquote_text.push_str(&cleaned);
                } else if let Some((ref mut label, _)) = active_link {
                    label.push_str(&cleaned);
                } else {
                    inlines.push(RenderInline::Code {
                        code: cleaned.into_owned(),
                    });
                }
            }
            MdEvent::SoftBreak | MdEvent::HardBreak => {
                if in_blockquote {
                    blockquote_text.push('\n');
                } else if let Some((ref mut label, _)) = active_link {
                    label.push(' ');
                } else if !in_table {
                    inlines.push(RenderInline::Text { text: " ".into() });
                }
            }
            MdEvent::Rule => out.push(RenderBlock::ThematicBreak),
            _ => {}
        }
    }
}

fn tokenize_mentions_and_math(input: &str, out: &mut Vec<RenderInline>) {
    let mut rest = input;
    let mut prev_char: Option<char> = None;
    while !rest.is_empty() {
        let next_at = rest.find('@');
        let next_dollar = rest.find('$');
        let pick = match (next_at, next_dollar) {
            (Some(a), Some(d)) if d < a => Some((d, '$')),
            (Some(a), _) => Some((a, '@')),
            (None, Some(d)) => Some((d, '$')),
            (None, None) => None,
        };
        let Some((pos, sym)) = pick else {
            out.push(RenderInline::Text {
                text: rest.to_string(),
            });
            break;
        };

        if pos > 0 {
            let before = &rest[..pos];
            prev_char = before.chars().last();
            out.push(RenderInline::Text {
                text: before.to_string(),
            });
        }

        if sym == '$' {
            let after = &rest[pos + 1..];
            if let Some(close) = after.find('$') {
                let inner = &after[..close];
                if !inner.is_empty() && !inner.starts_with(' ') && !inner.ends_with(' ') {
                    out.push(RenderInline::MathInline {
                        latex: inner.to_string(),
                    });
                    prev_char = Some('$');
                    rest = &after[close + 1..];
                    continue;
                }
            }
            out.push(RenderInline::Text { text: "$".into() });
            prev_char = Some('$');
            rest = after;
            continue;
        }

        // Only treat @ / @@ as a mention when preceded by start-of-text or non-alphanumeric (avoiding emails like a@b.com).
        let boundary_ok = prev_char
            .map(|c| !(c.is_alphanumeric() || c == '_' || c == '.'))
            .unwrap_or(true);
        let after = &rest[pos..];
        let prefix = if after.starts_with("@@") { "@@" } else { "@" };
        let name_start = prefix.len();
        if boundary_ok {
            let name_end = after[name_start..]
                .find(|c: char| !(c.is_alphanumeric() || c == '_' || c == '-' || c == '.'))
                .map(|i| name_start + i)
                .unwrap_or(after.len());
            if name_end > name_start {
                out.push(RenderInline::Mention {
                    prefix: prefix.to_string(),
                    target: after[name_start..name_end].to_string(),
                });
                prev_char = after[name_start..name_end].chars().last();
                rest = &after[name_end..];
                continue;
            }
        }
        out.push(RenderInline::Text {
            text: prefix.to_string(),
        });
        prev_char = Some('@');
        rest = &after[name_start..];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incremental_markdown_freezes_completed_blocks_and_parses_mentions_tables_math() {
        let mut cache = IncrementalMarkdownCache::default();
        let doc1 = "# Architecture\n\nAsk @TestingChat and @@bulletin about `QUIC`.\n\n| Layer | Stack |\n|---|---|\n| Core | Rust |\n\n$$\nE = mc^2\n$$\n\nStreaming tail...";
        let blocks = cache.update(doc1);
        assert!(cache.frozen_count() >= 4);
        assert!(blocks.iter().any(|b| matches!(b.block, RenderBlock::Table { .. })));
        assert!(blocks.iter().any(|b| matches!(b.block, RenderBlock::MathBlock { .. })));
        assert!(blocks.iter().any(|b| match &b.block {
            RenderBlock::Paragraph { inlines } => inlines
                .iter()
                .any(|i| matches!(i, RenderInline::Mention { prefix, target } if prefix == "@@" && target == "bulletin")),
            _ => false,
        }));

        // Appending tokens to tail must NOT change frozen block count
        let frozen_before = cache.frozen_count();
        let doc2 = format!("{} more tokens!", doc1);
        let blocks2 = cache.update(&doc2);
        assert_eq!(cache.frozen_count(), frozen_before);
        assert_eq!(blocks2.len(), blocks.len());
    }

    #[test]
    fn incremental_cache_resets_cleanly_on_prefix_mismatch_and_utf8_boundary_shift() {
        let mut cache = IncrementalMarkdownCache::default();
        // 11-byte frozen prefix ("hello\n\n" = 7 bytes; "abcdef\n\n" = 8 bytes)
        let first = "abcdef\n\nTrailing";
        let b1 = cache.update(first);
        assert_eq!(cache.frozen_count(), 1);
        assert_eq!(b1.len(), 2);

        // Replace with a LONGER multi-byte UTF-8 string where byte offset 8 is INSIDE a 4-byte emoji!
        // "aaaa" (4 bytes) + "🚀" (4 bytes, bytes 4..8) + "🔥" (4 bytes, bytes 8..12) -> shift by 1 byte:
        // "aaa" (3 bytes) + "🚀🚀" (bytes 3..11) -> byte offset 8 falls inside the second 🚀!
        let replaced_utf8 = "aaa🚀🚀\n\nFresh content";
        assert!(!replaced_utf8.is_char_boundary(8));
        let b2 = cache.update(replaced_utf8);
        assert_eq!(b2.len(), 2);
        assert!(matches!(
            &b2[0].block,
            RenderBlock::Paragraph { inlines }
                if matches!(inlines.first(), Some(RenderInline::Text { text }) if text == "aaa🚀🚀")
        ));
        assert!(matches!(
            &b2[1].block,
            RenderBlock::Paragraph { inlines }
                if matches!(inlines.first(), Some(RenderInline::Text { text }) if text == "Fresh content")
        ));

        // Same-length completely different ASCII prefix must also drop stale frozen blocks
        let replaced_ascii = "ZZZZZZ\n\nNew tail";
        let b3 = cache.update(replaced_ascii);
        assert_eq!(b3.len(), 2);
        assert!(matches!(
            &b3[0].block,
            RenderBlock::Paragraph { inlines }
                if matches!(inlines.first(), Some(RenderInline::Text { text }) if text == "ZZZZZZ")
        ));
    }

    #[test]
    fn ignores_display_math_fences_inside_code_blocks() {
        let md = "```markdown\n$$\nE = mc^2\n$$\n```\n\n~~~tex\n$$\n\\int_0^1 x dx\n$$\n~~~\n\n$$\na^2 + b^2 = c^2\n$$\n";
        let blocks = parse_markdown_blocks(md);
        assert_eq!(blocks.len(), 3);
        assert!(matches!(
            &blocks[0],
            RenderBlock::CodeBlock { language, code, .. }
                if language == "markdown" && code.contains("$$") && code.contains("E = mc^2")
        ));
        assert!(matches!(
            &blocks[1],
            RenderBlock::CodeBlock { language, code, .. }
                if language == "tex" && code.contains("$$") && code.contains("\\int_0^1")
        ));
        assert!(matches!(
            &blocks[2],
            RenderBlock::MathBlock { latex } if latex == "a^2 + b^2 = c^2"
        ));

        // Verify IncrementalMarkdownCache agrees and freezes cleanly after code fences
        let mut cache = IncrementalMarkdownCache::default();
        let cached = cache.update(md);
        assert_eq!(cached.len(), 3);
        assert!(matches!(cached[0].block, RenderBlock::CodeBlock { .. }));
        assert!(matches!(cached[1].block, RenderBlock::CodeBlock { .. }));
        assert!(matches!(cached[2].block, RenderBlock::MathBlock { .. }));
    }

    #[test]
    fn preserves_outer_and_inner_items_in_nested_lists() {
        let md = "1. Outer 1\n   - Inner A\n   - Inner B\n2. Outer 2\n";
        let blocks = parse_markdown_blocks(md);
        assert_eq!(blocks.len(), 1);
        let RenderBlock::List { ordered, items } = &blocks[0] else {
            panic!("expected List block, got {:?}", blocks[0]);
        };
        assert!(*ordered);
        assert_eq!(items.len(), 2);
        let item0_text: String = items[0]
            .iter()
            .map(|inline| match inline {
                RenderInline::Text { text } => text.as_str(),
                _ => "",
            })
            .collect();
        let item1_text: String = items[1]
            .iter()
            .map(|inline| match inline {
                RenderInline::Text { text } => text.as_str(),
                _ => "",
            })
            .collect();
        assert!(item0_text.contains("Outer 1"), "got: {:?}", item0_text);
        assert!(item0_text.contains("Inner A"), "got: {:?}", item0_text);
        assert!(item0_text.contains("Inner B"), "got: {:?}", item0_text);
        assert_eq!(item1_text, "Outer 2");
    }

    #[test]
    fn preserves_inline_code_and_formatted_spans_inside_links() {
        let md = "Open [`timeline.rs`](file:///timeline.rs) and [**bold** *italic* `code`](https://example.com).";
        let blocks = parse_markdown_blocks(md);
        assert_eq!(blocks.len(), 1);
        let RenderBlock::Paragraph { inlines } = &blocks[0] else {
            panic!("expected Paragraph, got {:?}", blocks[0]);
        };
        // Must have zero detached RenderInline::Code elements
        assert!(
            !inlines.iter().any(|i| matches!(i, RenderInline::Code { .. })),
            "unexpected detached inline code: {:?}",
            inlines
        );
        let links: Vec<(&str, &str)> = inlines
            .iter()
            .filter_map(|i| match i {
                RenderInline::Link { label, url } => Some((label.as_str(), url.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(
            links,
            vec![
                ("timeline.rs", "file:///timeline.rs"),
                ("bold italic code", "https://example.com"),
            ]
        );
    }

    fn assert_no_leaked_markers(blocks: &[RenderBlock]) {
        let json = serde_json::to_string(blocks).unwrap();
        assert!(
            !json.chars().any(|c| ('\u{E000}'..='\u{F8FF}').contains(&c)),
            "leaked PUA sentinel in blocks: {json}"
        );
    }

    #[test]
    fn normalizes_cjk_bold_with_punctuation_and_inline_code_without_leaks() {
        // Case 1: bold containing inline code followed by CJK colon and another bold span
        let md1 = "**本机 Hub（`127.0.0.1:7850`，`HOST_A`）**：**是新 Rust Hub**";
        let blocks1 = parse_markdown_blocks(md1);
        assert_no_leaked_markers(&blocks1);
        assert_eq!(blocks1.len(), 1);
        let RenderBlock::Paragraph { inlines } = &blocks1[0] else {
            panic!("expected Paragraph, got {:?}", blocks1[0]);
        };
        assert_eq!(
            inlines,
            &vec![
                RenderInline::Bold { text: "本机 Hub（".into() },
                RenderInline::Code { code: "127.0.0.1:7850".into() },
                RenderInline::Bold { text: "，".into() },
                RenderInline::Code { code: "HOST_A".into() },
                RenderInline::Bold { text: "）".into() },
                RenderInline::Text { text: "：".into() },
                RenderInline::Bold { text: "是新 Rust Hub".into() },
            ]
        );

        // Case 2: bold ending with ASCII ellipsis followed by fullwidth question mark
        let md2 = "**是否同时授权...**？";
        let blocks2 = parse_markdown_blocks(md2);
        assert_no_leaked_markers(&blocks2);
        assert_eq!(
            blocks2,
            vec![RenderBlock::Paragraph {
                inlines: vec![
                    RenderInline::Bold { text: "是否同时授权...".into() },
                    RenderInline::Text { text: "？".into() },
                ]
            }]
        );

        // Case 3: bold wrapping CJK corner brackets followed directly by CJK text
        let md3 = "**「测试」**内容";
        let blocks3 = parse_markdown_blocks(md3);
        assert_no_leaked_markers(&blocks3);
        assert_eq!(
            blocks3,
            vec![RenderBlock::Paragraph {
                inlines: vec![
                    RenderInline::Bold { text: "「测试」".into() },
                    RenderInline::Text { text: "内容".into() },
                ]
            }]
        );

        // Case 4: bold ending with fullwidth colon followed directly by CJK text
        let md4 = "**原因：**测试";
        let blocks4 = parse_markdown_blocks(md4);
        assert_no_leaked_markers(&blocks4);
        assert_eq!(
            blocks4,
            vec![RenderBlock::Paragraph {
                inlines: vec![
                    RenderInline::Bold { text: "原因：".into() },
                    RenderInline::Text { text: "测试".into() },
                ]
            }]
        );

        // Case 5: fenced code block and inline code spans containing `**` stay literal
        let md5 = "Inline `**原因：**测试` and **含 `**literal**` 的粗体：**正文\n\n```markdown\n**「测试」**内容\n```\n";
        let blocks5 = parse_markdown_blocks(md5);
        assert_no_leaked_markers(&blocks5);
        assert_eq!(blocks5.len(), 2);
        assert_eq!(
            blocks5[0],
            RenderBlock::Paragraph {
                inlines: vec![
                    RenderInline::Text { text: "Inline ".into() },
                    RenderInline::Code { code: "**原因：**测试".into() },
                    RenderInline::Text { text: " and ".into() },
                    RenderInline::Bold { text: "含 ".into() },
                    RenderInline::Code { code: "**literal**".into() },
                    RenderInline::Bold { text: " 的粗体：".into() },
                    RenderInline::Text { text: "正文".into() },
                ]
            }
        );
        assert!(matches!(
            &blocks5[1],
            RenderBlock::CodeBlock { language, code, .. }
                if language == "markdown" && code == "**「测试」**内容\n"
        ));
    }
}
