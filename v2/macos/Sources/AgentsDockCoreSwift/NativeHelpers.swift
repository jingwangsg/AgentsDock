import Foundation

/// Case-insensitive URL validation and WebKit navigation policy fencing.
public enum URLSchemeValidator {
    /// Validates a user-entered browser/canvas URL (only `http` and `https` with a host).
    public static func validatedHTTPURL(_ raw: String) -> URL? {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty,
              let components = URLComponents(string: trimmed),
              let scheme = components.scheme?.lowercased(),
              (scheme == "http" || scheme == "https"),
              let host = components.host, !host.isEmpty,
              let url = components.url
        else {
            return nil
        }
        return url
    }

    /// Validates a clickable markdown link URL (`http`, `https`, or `mailto`, case-insensitive).
    public static func validatedMarkdownLinkURL(_ raw: String?) -> URL? {
        guard let raw else { return nil }
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty,
              let components = URLComponents(string: trimmed),
              let scheme = components.scheme?.lowercased()
        else {
            return nil
        }
        switch scheme {
        case "http", "https":
            guard let host = components.host, !host.isEmpty else { return nil }
            return components.url
        case "mailto":
            guard !components.path.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
                return nil
            }
            return components.url
        default:
            return nil
        }
    }

    /// Navigation policy decision for `WKNavigationDelegate`:
    /// - In HTML mode, allows `about:blank` (initial `loadHTMLString`) and blocks all custom/file/javascript schemes.
    /// - In URL mode, allows only `http`/`https` navigations.
    public static func shouldAllowWebKitNavigation(to url: URL?, isHTMLMode: Bool) -> Bool {
        guard let url else { return false }
        let scheme = url.scheme?.lowercased() ?? ""
        if isHTMLMode && url.absoluteString.lowercased() == "about:blank" {
            return true
        }
        if scheme == "http" || scheme == "https" {
            return url.host?.isEmpty == false
        }
        return false
    }
}

/// Parsed style run from Rust `TerminalRowDiff.attrs` (`"col:fg:bg:bold;..."`).
public struct TerminalStyleRun: Equatable, Sendable {
    public let startCol: Int
    public let endCol: Int
    public let fgCode: UInt16
    public let bgCode: UInt16
    public let bold: Bool

    public init(startCol: Int, endCol: Int, fgCode: UInt16, bgCode: UInt16, bold: Bool) {
        self.startCol = startCol
        self.endCol = endCol
        self.fgCode = fgCode
        self.bgCode = bgCode
        self.bold = bold
    }
}

/// RGB triple (0...255) decoded from Rust `vt100::Color` compact code (`0` = default, `1..=256` = xterm 256-color index + 1).
public struct TerminalRGB: Equatable, Sendable {
    public let r: UInt8
    public let g: UInt8
    public let b: UInt8

    public init(_ r: UInt8, _ g: UInt8, _ b: UInt8) {
        self.r = r
        self.g = g
        self.b = b
    }
}

public enum TerminalAttrParser {
    /// Parses `attrs` (`"col:fg:bg:bold;..."`) into contiguous column runs covering `[0, lineLength)`.
    public static func parseRuns(attrs: String, lineLength: Int) -> [TerminalStyleRun] {
        guard lineLength > 0 else { return [] }
        if attrs.isEmpty {
            return [TerminalStyleRun(startCol: 0, endCol: lineLength, fgCode: 0, bgCode: 0, bold: false)]
        }

        struct RawTransition {
            let col: Int
            let fg: UInt16
            let bg: UInt16
            let bold: Bool
        }

        var transitions: [RawTransition] = []
        for token in attrs.split(separator: ";") {
            let parts = token.split(separator: ":")
            guard parts.count >= 4,
                  let col = Int(parts[0]),
                  let fg = UInt16(parts[1]),
                  let bg = UInt16(parts[2]),
                  let boldInt = Int(parts[3])
            else { continue }
            transitions.append(RawTransition(col: max(col, 0), fg: fg, bg: bg, bold: boldInt != 0))
        }
        transitions.sort { $0.col < $1.col }
        if transitions.isEmpty {
            return [TerminalStyleRun(startCol: 0, endCol: lineLength, fgCode: 0, bgCode: 0, bold: false)]
        }

        var runs: [TerminalStyleRun] = []
        if transitions[0].col > 0 {
            let end = min(transitions[0].col, lineLength)
            if end > 0 {
                runs.append(TerminalStyleRun(startCol: 0, endCol: end, fgCode: 0, bgCode: 0, bold: false))
            }
        }
        for i in transitions.indices {
            let start = transitions[i].col
            if start >= lineLength { break }
            let nextStart = (i + 1 < transitions.count) ? transitions[i + 1].col : lineLength
            let end = min(max(nextStart, start), lineLength)
            if end > start {
                runs.append(TerminalStyleRun(
                    startCol: start,
                    endCol: end,
                    fgCode: transitions[i].fg,
                    bgCode: transitions[i].bg,
                    bold: transitions[i].bold
                ))
            }
        }
        return runs.isEmpty
            ? [TerminalStyleRun(startCol: 0, endCol: lineLength, fgCode: 0, bgCode: 0, bold: false)]
            : runs
    }

    /// Maps Rust `color_code` (`0` = default, `1..=256` = ANSI xterm-256 index `code - 1`) to RGB.
    public static func rgb(forCode code: UInt16, isLight: Bool) -> TerminalRGB? {
        guard code >= 1 && code <= 256 else { return nil }
        let idx = Int(code - 1)
        if idx < 16 {
            let darkPalette: [TerminalRGB] = [
                TerminalRGB(0x28, 0x2c, 0x34), // 0 black
                TerminalRGB(0xd0, 0x72, 0x77), // 1 red
                TerminalRGB(0xa1, 0xc1, 0x81), // 2 green
                TerminalRGB(0xde, 0xc1, 0x84), // 3 yellow
                TerminalRGB(0x74, 0xad, 0xe8), // 4 blue
                TerminalRGB(0xc6, 0x78, 0xdd), // 5 magenta
                TerminalRGB(0x56, 0xb6, 0xc2), // 6 cyan
                TerminalRGB(0xdc, 0xe0, 0xe5), // 7 white
                TerminalRGB(0x5c, 0x63, 0x70), // 8 bright black
                TerminalRGB(0xe0, 0x6c, 0x75), // 9 bright red
                TerminalRGB(0x98, 0xc3, 0x79), // 10 bright green
                TerminalRGB(0xe5, 0xc0, 0x7b), // 11 bright yellow
                TerminalRGB(0x61, 0xaf, 0xef), // 12 bright blue
                TerminalRGB(0xd5, 0x8a, 0xeb), // 13 bright magenta
                TerminalRGB(0x66, 0xc8, 0xd4), // 14 bright cyan
                TerminalRGB(0xff, 0xff, 0xff), // 15 bright white
            ]
            let lightPalette: [TerminalRGB] = [
                TerminalRGB(0x24, 0x25, 0x29),
                TerminalRGB(0xd3, 0x61, 0x51),
                TerminalRGB(0x66, 0x9f, 0x59),
                TerminalRGB(0xa4, 0x88, 0x19),
                TerminalRGB(0x5c, 0x78, 0xe2),
                TerminalRGB(0xa6, 0x26, 0xa4),
                TerminalRGB(0x01, 0x84, 0xbc),
                TerminalRGB(0x8b, 0x8b, 0x8d),
                TerminalRGB(0x58, 0x58, 0x5a),
                TerminalRGB(0xe4, 0x56, 0x49),
                TerminalRGB(0x50, 0xa1, 0x4f),
                TerminalRGB(0xc1, 0x84, 0x01),
                TerminalRGB(0x40, 0x78, 0xf2),
                TerminalRGB(0xb4, 0x3b, 0xb2),
                TerminalRGB(0x09, 0x97, 0xb3),
                TerminalRGB(0x24, 0x25, 0x29),
            ]
            return isLight ? lightPalette[idx] : darkPalette[idx]
        }
        if idx < 232 {
            let cube = idx - 16
            let r = cube / 36
            let g = (cube % 36) / 6
            let b = cube % 6
            let levels: [UInt8] = [0, 95, 135, 175, 215, 255]
            return TerminalRGB(levels[r], levels[g], levels[b])
        }
        let gray = UInt8(8 + (idx - 232) * 10)
        return TerminalRGB(gray, gray, gray)
    }
}

/// Stateful client-side screen grid that preserves unchanged rows across incremental (`full_refresh == false`) diffs,
/// and resets cleanly when `snapshot == nil` or `snapshot.session_id` changes.
public struct TerminalScreenBuffer: Equatable, Sendable {
    public private(set) var sessionId: String? = nil
    public private(set) var cols: Int = 80
    public private(set) var rows: Int = 24
    public private(set) var lines: [String] = []
    public private(set) var rowAttrs: [String] = []
    public private(set) var cursorRow: Int = 0
    public private(set) var cursorCol: Int = 0
    public private(set) var cursorVisible: Bool = false

    public init() {}

    public mutating func apply(_ snapshot: TerminalScreenSnapshotModel?) {
        guard let snap = snapshot else {
            sessionId = nil
            lines = []
            rowAttrs = []
            cursorRow = 0
            cursorCol = 0
            cursorVisible = false
            return
        }

        let targetRows = max(Int(snap.rows), 1)
        let sessionChanged = sessionId != snap.session_id
        if sessionChanged || snap.full_refresh {
            lines = Array(repeating: "", count: targetRows)
            rowAttrs = Array(repeating: "", count: targetRows)
        } else if lines.count != targetRows {
            if lines.count < targetRows {
                lines.append(contentsOf: Array(repeating: "", count: targetRows - lines.count))
                rowAttrs.append(contentsOf: Array(repeating: "", count: targetRows - rowAttrs.count))
            } else {
                lines = Array(lines.prefix(targetRows))
                rowAttrs = Array(rowAttrs.prefix(targetRows))
            }
        }

        sessionId = snap.session_id
        cols = max(Int(snap.cols), 1)
        rows = targetRows

        for diff in snap.changed_rows {
            let idx = Int(diff.row)
            if idx >= 0 && idx < lines.count {
                lines[idx] = diff.text
                rowAttrs[idx] = diff.attrs
            }
        }

        cursorRow = min(max(Int(snap.cursor_row), 0), targetRows - 1)
        cursorCol = max(Int(snap.cursor_col), 0)
        cursorVisible = snap.cursor_visible
    }
}

/// Translates macOS hardware keyCode / modifier / character events into VT100/ANSI byte sequences.
public enum TerminalKeyTranslator {
    public static func translate(
        keyCode: UInt16,
        characters: String?,
        charactersIgnoringModifiers: String?,
        control: Bool,
        shift: Bool,
        command: Bool
    ) -> String? {
        if command { return nil }

        // Control-modified ASCII keys (Ctrl+A..Z -> 0x01..0x1A, Ctrl+C -> ETX 0x03, etc.)
        if control, let base = (charactersIgnoringModifiers ?? characters)?.unicodeScalars.first {
            let v = base.value
            if v >= 0x61 && v <= 0x7A { // a..z
                return String(UnicodeScalar(v - 0x60)!)
            }
            if v >= 0x41 && v <= 0x5A { // A..Z
                return String(UnicodeScalar(v - 0x40)!)
            }
            switch v {
            case 0x20, 0x40: return "\u{0000}" // Ctrl+Space / Ctrl+@
            case 0x5B: return "\u{001B}"       // Ctrl+[
            case 0x5C: return "\u{001C}"       // Ctrl+\
            case 0x5D: return "\u{001D}"       // Ctrl+]
            case 0x5E: return "\u{001E}"       // Ctrl+^
            case 0x5F: return "\u{001F}"       // Ctrl+_
            default: break
            }
        }

        // macOS virtual key codes for navigation & control keys
        switch keyCode {
        case 126: return "\u{001B}[A" // Up arrow
        case 125: return "\u{001B}[B" // Down arrow
        case 124: return "\u{001B}[C" // Right arrow
        case 123: return "\u{001B}[D" // Left arrow
        case 115: return "\u{001B}[H" // Home
        case 119: return "\u{001B}[F" // End
        case 116: return "\u{001B}[5~" // Page Up
        case 121: return "\u{001B}[6~" // Page Down
        case 117: return "\u{001B}[3~" // Forward Delete
        case 51: return "\u{007F}"    // Backspace / Delete
        case 48: return shift ? "\u{001B}[Z" : "\t" // Tab / Shift+Tab
        case 36, 76: return "\r"      // Return / Keypad Enter
        case 53: return "\u{001B}"    // Escape
        default: break
        }

        if let chars = characters, !chars.isEmpty {
            return chars
        }
        return nil
    }
}
