use pulldown_cmark::{CodeBlockKind, Event as MdEvent, Options, Parser, Tag, TagEnd};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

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

fn parse_cmark_segment(markdown: &str, out: &mut Vec<RenderBlock>) {
    let mut opts = Options::empty();
    opts.insert(Options::ENABLE_TABLES);
    opts.insert(Options::ENABLE_STRIKETHROUGH);
    opts.insert(Options::ENABLE_TASKLISTS);

    let parser = Parser::new_ext(markdown, opts);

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
                        active_link = Some((String::new(), dest_url.to_string()));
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
                if let Some((_, ref mut code)) = in_code_block {
                    code.push_str(&t);
                } else if in_table {
                    current_cell.push_str(&t);
                } else if in_blockquote {
                    blockquote_text.push_str(&t);
                } else if let Some((ref mut label, _)) = active_link {
                    label.push_str(&t);
                } else if bold {
                    inlines.push(RenderInline::Bold {
                        text: t.to_string(),
                    });
                } else if italic {
                    inlines.push(RenderInline::Italic {
                        text: t.to_string(),
                    });
                } else {
                    tokenize_mentions_and_math(&t, &mut inlines);
                }
            }
            MdEvent::Code(c) => {
                if in_table {
                    current_cell.push_str(&c);
                } else if in_blockquote {
                    blockquote_text.push_str(&c);
                } else if let Some((ref mut label, _)) = active_link {
                    label.push_str(&c);
                } else {
                    inlines.push(RenderInline::Code {
                        code: c.to_string(),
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
}
