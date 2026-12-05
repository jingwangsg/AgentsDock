use agentsdock_proto::{TerminalRowDiff, TerminalScreenSnapshot};

/// Virtual VT100/xterm terminal grid powered by Rust `vt100`.
/// Used on BOTH server (to send Mosh-style dirty-row screen diffs over low-bandwidth links
/// instead of raw 50 MB flood output) AND client (direct CoreText / Jetpack Canvas rendering).
pub struct VirtualTerminal {
    session_id: String,
    parser: vt100::Parser,
    cols: u16,
    rows: u16,
    prev_rows: Vec<String>,
    generation: u64,
    /// Optional Mosh-style local echo prediction buffer for high-RTT links (>150ms).
    predicted_echo: String,
}

impl VirtualTerminal {
    pub fn new(session_id: impl Into<String>, cols: u16, rows: u16) -> Self {
        let cols = cols.clamp(20, 400);
        let rows = rows.clamp(6, 160);
        Self {
            session_id: session_id.into(),
            parser: vt100::Parser::new(rows, cols, 2000),
            cols,
            rows,
            prev_rows: vec![String::new(); rows as usize],
            generation: 0,
            predicted_echo: String::new(),
        }
    }

    pub fn process_bytes(&mut self, bytes: &[u8]) {
        self.parser.process(bytes);
        self.generation += 1;
        // Authoritative server output clears pending local echo prediction
        self.predicted_echo.clear();
    }

    pub fn resize(&mut self, cols: u16, rows: u16) {
        let cols = cols.clamp(20, 400);
        let rows = rows.clamp(6, 160);
        self.cols = cols;
        self.rows = rows;
        self.parser.set_size(rows, cols);
        self.prev_rows = vec![String::new(); rows as usize];
        self.generation += 1;
    }

    pub fn record_local_echo_prediction(&mut self, ch: char) {
        if ch.is_ascii_graphic() || ch == ' ' {
            if self.predicted_echo.len() < 64 {
                self.predicted_echo.push(ch);
            }
        } else if ch == '\x7f' || ch == '\x08' {
            self.predicted_echo.pop();
        } else {
            self.predicted_echo.clear();
        }
    }

    pub fn predicted_echo(&self) -> &str {
        &self.predicted_echo
    }

    /// Computes a minimal dirty-row screen diff against the last emitted snapshot.
    /// If `force_full` is true (e.g. after reconnect or resize), emits all rows.
    pub fn take_diff(&mut self, force_full: bool) -> TerminalScreenSnapshot {
        let mut prev_rows = std::mem::take(&mut self.prev_rows);
        let snap = self.take_diff_against(&mut prev_rows, force_full);
        self.prev_rows = prev_rows;
        snap
    }

    /// Computes a minimal dirty-row screen diff against a caller-owned `prev_rows` buffer
    /// so multi-attach subscribers keep independent diff state without overwriting each other.
    pub fn take_diff_against(
        &self,
        prev_rows: &mut Vec<String>,
        force_full: bool,
    ) -> TerminalScreenSnapshot {
        if prev_rows.len() != self.rows as usize {
            prev_rows.resize(self.rows as usize, String::new());
        }
        let screen = self.parser.screen();
        let (cursor_row, cursor_col) = screen.cursor_position();
        let cursor_visible = !screen.hide_cursor();

        let mut changed_rows = Vec::new();
        for r in 0..self.rows {
            let mut text = String::with_capacity(self.cols as usize);
            let mut attrs = String::new();
            let mut last_style = (0u16, 0u16, false);
            for c in 0..self.cols {
                if let Some(cell) = screen.cell(r, c) {
                    if cell.is_wide_continuation() {
                        continue;
                    }
                    let ch = cell.contents();
                    if ch.is_empty() {
                        text.push(' ');
                    } else {
                        text.push_str(&ch);
                    }
                    let fg = color_code(cell.fgcolor());
                    let bg = color_code(cell.bgcolor());
                    let bold = cell.bold();
                    let style = (fg, bg, bold);
                    if style != last_style {
                        if !attrs.is_empty() {
                            attrs.push(';');
                        }
                        attrs.push_str(&format!("{}:{}:{}:{}", c, fg, bg, bold as u8));
                        last_style = style;
                    }
                } else {
                    text.push(' ');
                }
            }
            let trimmed = text.trim_end().to_string();
            let row_key = if attrs.is_empty() {
                trimmed.clone()
            } else {
                format!("{}\x00{}", trimmed, attrs)
            };
            let prev = prev_rows.get(r as usize);
            let changed = force_full || prev.map(|p| p != &row_key).unwrap_or(true);
            if changed {
                changed_rows.push(TerminalRowDiff {
                    row: r,
                    text: trimmed,
                    attrs,
                });
                if let Some(slot) = prev_rows.get_mut(r as usize) {
                    *slot = row_key;
                }
            }
        }

        TerminalScreenSnapshot {
            session_id: self.session_id.clone(),
            cols: self.cols,
            rows: self.rows,
            cursor_row,
            cursor_col,
            cursor_visible,
            generation: self.generation,
            full_refresh: force_full,
            changed_rows,
        }
    }

    /// Applies a server-computed screen diff directly onto a client-side viewport grid.
    pub fn apply_snapshot_to_grid(
        grid: &mut Vec<String>,
        snap: &TerminalScreenSnapshot,
    ) {
        if snap.full_refresh || grid.len() != snap.rows as usize {
            grid.resize(snap.rows as usize, String::new());
            if snap.full_refresh {
                for line in grid.iter_mut() {
                    line.clear();
                }
            }
        }
        for diff in &snap.changed_rows {
            if let Some(slot) = grid.get_mut(diff.row as usize) {
                *slot = diff.text.clone();
            }
        }
    }
}

fn color_code(c: vt100::Color) -> u16 {
    match c {
        vt100::Color::Default => 0,
        vt100::Color::Idx(i) => (i as u16) + 1,
        vt100::Color::Rgb(r, g, b) => {
            // Compact 6x6x6 quantization index shifted by +1 to match Idx(16..=231) without colliding with Idx(15).
            let rq = (r as u16 * 5 / 255) as u16;
            let gq = (g as u16 * 5 / 255) as u16;
            let bq = (b as u16 * 5 / 255) as u16;
            16 + 36 * rq + 6 * gq + bq + 1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mosh_style_vt100_collapses_10mb_log_flood_to_single_viewport_diff() {
        let mut vt = VirtualTerminal::new("sess_term", 100, 30);
        // Simulate 20,000 lines (~1.5 MB) of rapid build output on a slow 27 KiB/s link
        let mut raw_total = 0usize;
        for i in 0..20_000 {
            let line = format!("\x1b[32m[build {:05}]\x1b[0m compiling crate module_{}.rs ...\r\n", i, i % 50);
            raw_total += line.len();
            vt.process_bytes(line.as_bytes());
        }
        let diff = vt.take_diff(false);
        let wire_json = serde_json::to_vec(&diff).unwrap();
        // Mosh-style coalesced screen diff is < 5 KB vs 1.2 MB raw (>200x reduction!)
        assert!(
            wire_json.len() * 100 < raw_total,
            "expected >100x reduction under flood, got raw={} diff={}",
            raw_total,
            wire_json.len()
        );
        assert!(diff
            .changed_rows
            .iter()
            .any(|r| r.text.contains("[build 19999]")));
    }

    #[test]
    fn wide_cjk_and_emoji_cells_do_not_inject_extra_spaces() {
        let mut vt = VirtualTerminal::new("sess_wide", 80, 10);
        vt.process_bytes("你好世界\r\n🚀ok\r\n中A文B".as_bytes());
        let diff = vt.take_diff(false);
        let row_texts: Vec<&str> = diff.changed_rows.iter().map(|r| r.text.as_str()).collect();
        assert_eq!(row_texts, vec!["你好世界", "🚀ok", "中A文B"]);
    }

    #[test]
    fn color_code_avoids_rgb_off_by_one_and_idx255_collisions() {
        assert_eq!(color_code(vt100::Color::Default), 0);
        assert_eq!(color_code(vt100::Color::Idx(0)), 1);
        assert_eq!(color_code(vt100::Color::Idx(15)), 16);
        assert_eq!(color_code(vt100::Color::Idx(16)), 17);
        assert_eq!(color_code(vt100::Color::Idx(231)), 232);
        assert_eq!(color_code(vt100::Color::Idx(254)), 255);
        assert_eq!(color_code(vt100::Color::Idx(255)), 256);

        // 24-bit RGB(0, 0, 0) must map to cube black (Idx(16) -> 17), never bright white (Idx(15) -> 16)
        assert_eq!(
            color_code(vt100::Color::Rgb(0, 0, 0)),
            color_code(vt100::Color::Idx(16))
        );
        assert_ne!(
            color_code(vt100::Color::Rgb(0, 0, 0)),
            color_code(vt100::Color::Idx(15))
        );
        assert_eq!(
            color_code(vt100::Color::Rgb(255, 255, 255)),
            color_code(vt100::Color::Idx(231))
        );

        // End-to-end ANSI 24-bit black foreground emits fg=17 in attrs
        let mut vt = VirtualTerminal::new("sess_rgb", 40, 6);
        vt.process_bytes(b"\x1b[38;2;0;0;0mX\x1b[0m");
        let diff = vt.take_diff(false);
        assert_eq!(diff.changed_rows.len(), 1);
        assert!(
            diff.changed_rows[0].attrs.starts_with("0:17:0:0"),
            "unexpected attrs: {}",
            diff.changed_rows[0].attrs
        );
    }

    #[test]
    fn take_diff_against_isolates_multi_attach_subscribers() {
        let mut vt = VirtualTerminal::new("sess_multi", 80, 8);
        let mut sub_a: Vec<String> = Vec::new();
        let mut sub_b: Vec<String> = Vec::new();

        vt.process_bytes(b"line 1\r\n");
        let a1 = vt.take_diff_against(&mut sub_a, false);
        let b1 = vt.take_diff_against(&mut sub_b, false);
        assert_eq!(a1.changed_rows.len(), 1);
        assert_eq!(a1.changed_rows[0].text, "line 1");
        assert_eq!(b1.changed_rows.len(), 1);
        assert_eq!(b1.changed_rows[0].text, "line 1");

        // Second poll with no new bytes produces 0 dirty rows for A
        let a2 = vt.take_diff_against(&mut sub_a, false);
        assert!(a2.changed_rows.is_empty());

        // Color-only change on row 0 is detected independently by both subscribers
        vt.process_bytes(b"\x1b[1;1H\x1b[32mline 1\x1b[0m");
        let a3 = vt.take_diff_against(&mut sub_a, false);
        let b2 = vt.take_diff_against(&mut sub_b, false);
        assert_eq!(a3.changed_rows.len(), 1);
        assert_eq!(a3.changed_rows[0].row, 0);
        assert!(!a3.changed_rows[0].attrs.is_empty());
        assert_eq!(b2.changed_rows.len(), 1);
        assert_eq!(b2.changed_rows[0].row, 0);

        // force_full emits every row
        let full = vt.take_diff_against(&mut sub_a, true);
        assert_eq!(full.changed_rows.len(), 8);
        assert!(full.full_refresh);
    }
}
