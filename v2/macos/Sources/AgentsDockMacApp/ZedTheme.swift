import AppKit
import CoreText
import SwiftUI

/// Pixel-exact Zed One Dark / One Light design tokens from
/// `electron/src/renderer/src/zed-skin.css` and `mobile-react/src/theme.ts`.
public struct ZedPalette: Equatable, Sendable {
    public let isLight: Bool
    public let bg: Color             // --bg: editor.background (user card, composer, code blocks)
    public let surface: Color        // --surface: panel.background (sidebar, inspector, conversation pane)
    public let surface2: Color       // --surface-2: element.hover
    public let surface3: Color       // --surface-3: element.selected
    public let border: Color         // --border
    public let borderSoft: Color     // --border-soft
    public let borderFocused: Color  // --border-focused
    public let text: Color           // --text
    public let muted: Color          // --muted
    public let faint: Color          // --faint
    public let accent: Color         // --accent
    public let accentHover: Color    // --accent-hover
    public let textOnAccent: Color   // --text-on-accent
    public let green: Color
    public let greenSurface: Color
    public let greenBorder: Color
    public let amber: Color
    public let amberSurface: Color
    public let danger: Color
    public let dangerSurface: Color

    public static let oneDark = ZedPalette(
        isLight: false,
        bg: Color(hex: 0x282c33),
        surface: Color(hex: 0x2f343e),
        surface2: Color(hex: 0x363c46),
        surface3: Color(hex: 0x454a56),
        border: Color(hex: 0x464b57),
        borderSoft: Color(hex: 0x363c46),
        borderFocused: Color(hex: 0x47679e),
        text: Color(hex: 0xdce0e5),
        muted: Color(hex: 0xa9afbc),
        faint: Color(hex: 0x7c8290),
        accent: Color(hex: 0x74ade8),
        accentHover: Color(hex: 0x8dbdef),
        textOnAccent: Color(hex: 0x1b1f26),
        green: Color(hex: 0xa1c181),
        greenSurface: Color(hex: 0x303b32),
        greenBorder: Color(hex: 0x5f7a55),
        amber: Color(hex: 0xdec184),
        amberSurface: Color(hex: 0x3f3a2f),
        danger: Color(hex: 0xd07277),
        dangerSurface: Color(hex: 0x43333a)
    )

    public static let oneLight = ZedPalette(
        isLight: true,
        bg: Color(hex: 0xfafafa),
        surface: Color(hex: 0xebebec),
        surface2: Color(hex: 0xdfdfe0),
        surface3: Color(hex: 0xcacaca),
        border: Color(hex: 0xc9c9ca),
        borderSoft: Color(hex: 0xdfdfe0),
        borderFocused: Color(hex: 0x7d82e8),
        text: Color(hex: 0x242529),
        muted: Color(hex: 0x58585a),
        faint: Color(hex: 0x8b8b8d),
        accent: Color(hex: 0x5c78e2),
        accentHover: Color(hex: 0x4d68cf),
        textOnAccent: Color(hex: 0xffffff),
        green: Color(hex: 0x669f59),
        greenSurface: Color(hex: 0xe4efe0),
        greenBorder: Color(hex: 0xa9c9a0),
        amber: Color(hex: 0xa48819),
        amberSurface: Color(hex: 0xf5efd9),
        danger: Color(hex: 0xd36151),
        dangerSurface: Color(hex: 0xf8e4e0)
    )

    public static func forTheme(_ name: String) -> ZedPalette {
        name == "light" ? .oneLight : .oneDark
    }
}

public enum ZedMetrics {
    public static let sidebarWidth: CGFloat = 282
    public static let inspectorWidth: CGFloat = 350
    public static let reviewWidth: CGFloat = 820
    public static let timelineMaxWidth: CGFloat = 850
    public static let radiusCompact: CGFloat = 4
    public static let radiusControl: CGFloat = 4
    public static let radiusPopover: CGFloat = 6
    public static let radiusDialog: CGFloat = 8
    public static let sessionRowHeight: CGFloat = 40
    public static let activityRowHeight: CGFloat = 24
}

public enum ZedFonts {
    public static func registerBundledFonts() {
        guard let fontsDir = Bundle.module.resourceURL?.appendingPathComponent("Resources/Fonts") else {
            return
        }
        guard let files = try? FileManager.default.contentsOfDirectory(
            at: fontsDir,
            includingPropertiesForKeys: nil
        ) else { return }
        for url in files where url.pathExtension.lowercased() == "ttf" {
            CTFontManagerRegisterFontsForURL(url as CFURL, .process, nil)
        }
    }

    public static func ui(_ size: CGFloat, weight: Font.Weight = .regular) -> Font {
        let name = weight == .semibold || weight == .bold || weight == .medium
            ? "IBM Plex Sans SemiBold"
            : "IBM Plex Sans"
        if NSFont(name: name, size: size) != nil {
            return .custom(name, size: size)
        }
        return .system(size: size, weight: weight)
    }

    public static func mono(_ size: CGFloat, bold: Bool = false) -> Font {
        let name = bold ? "Lilex Bold" : "Lilex Regular"
        if NSFont(name: name, size: size) != nil {
            return .custom(name, size: size)
        }
        return .system(size: size, weight: bold ? .bold : .regular, design: .monospaced)
    }

    public static func nsMono(_ size: CGFloat, bold: Bool = false) -> NSFont {
        let name = bold ? "Lilex Bold" : "Lilex Regular"
        return NSFont(name: name, size: size)
            ?? NSFont.monospacedSystemFont(ofSize: size, weight: bold ? .bold : .regular)
    }
}

public enum BackendAssets {
    public static func icon(for backend: String) -> NSImage? {
        let fileName: String
        switch backend.lowercased() {
        case "claude": fileName = "backend-claude"
        case "codex": fileName = "backend-codex"
        case "cursor": fileName = "backend-cursor"
        case "gemini": fileName = "backend-gemini"
        default: fileName = "agentsdock-icon"
        }
        guard let url = Bundle.module.resourceURL?
            .appendingPathComponent("Resources/Icons")
            .appendingPathComponent("\(fileName).png")
        else { return nil }
        return NSImage(contentsOf: url)
    }
}

extension Color {
    init(hex: UInt32, opacity: Double = 1.0) {
        let r = Double((hex >> 16) & 0xFF) / 255.0
        let g = Double((hex >> 8) & 0xFF) / 255.0
        let b = Double(hex & 0xFF) / 255.0
        self.init(.sRGB, red: r, green: g, blue: b, opacity: opacity)
    }
}
