import AgentsDockCoreSwift
import AppKit
import SwiftUI

/// Native CoreText/CGContext VT100 Terminal Grid Renderer (Zero xterm.js DOM/WebView overhead).
/// Renders Rust `TerminalScreenSnapshotModel` directly on `--bg` (#282c33) at native 120fps.
public struct NativeTerminalView: View {
    @Bindable var vm: AppViewModel
    @State private var commandInput: String = ""

    private var activeSurfaceLabel: String {
        if let surfId = vm.activeTerminalSurfaceId,
           let surf = vm.snapshot.surfaces.first(where: { $0.id == surfId }) {
            return surf.name ?? "Terminal"
        }
        return "Native VT100 Terminal · Mosh Diff Engine"
    }

    public var body: some View {
        let p = vm.palette
        VStack(spacing: 0) {
            HStack(spacing: 8) {
                Image(systemName: "terminal")
                    .font(.system(size: 12))
                    .foregroundColor(p.green)
                Text(activeSurfaceLabel)
                    .font(ZedFonts.ui(12, weight: .medium))
                    .foregroundColor(p.text)
                Spacer()
                Text("BW: \(vm.snapshot.bandwidth_mode.uppercased())")
                    .font(ZedFonts.mono(10.5))
                    .foregroundColor(p.muted)
                    .padding(.horizontal, 6)
                    .padding(.vertical, 2)
                    .background(p.surface2, in: RoundedRectangle(cornerRadius: 3))
            }
            .padding(.horizontal, 12)
            .frame(height: 32)
            .background(p.surface)
            .overlay(alignment: .bottom) { Rectangle().fill(p.border).frame(height: 1) }

            TerminalGridRepresentable(
                snapshot: vm.snapshot.terminal,
                isLight: p.isLight,
                onInput: { text in vm.sendTerminalInput(text) },
                onResize: { cols, rows in vm.resizeTerminal(cols: cols, rows: rows) }
            )
            .frame(maxWidth: .infinity, maxHeight: .infinity)
            .background(p.bg)

            HStack(spacing: 8) {
                Text("$")
                    .font(ZedFonts.mono(12.5, bold: true))
                    .foregroundColor(p.green)
                TextField("Send terminal input (or click above to type directly)...", text: $commandInput)
                    .textFieldStyle(.plain)
                    .font(ZedFonts.mono(12.5))
                    .foregroundColor(p.text)
                    .onSubmit {
                        guard !commandInput.isEmpty else { return }
                        // Send raw command + newline without prepending literal "$ "
                        vm.sendTerminalInput("\(commandInput)\n")
                        commandInput = ""
                    }
                Button("Ctrl+C") {
                    // Send real ETX (0x03) interrupt signal
                    vm.sendTerminalInput("\u{0003}")
                }
                .buttonStyle(.plain)
                .font(ZedFonts.mono(11))
                .foregroundColor(p.danger)
                .padding(.horizontal, 6)
                .padding(.vertical, 3)
                .background(p.dangerSurface, in: RoundedRectangle(cornerRadius: 3))
            }
            .padding(.horizontal, 12)
            .frame(height: 34)
            .background(p.surface)
            .overlay(alignment: .top) { Rectangle().fill(p.border).frame(height: 1) }
        }
    }
}

struct TerminalGridRepresentable: NSViewRepresentable {
    let snapshot: TerminalScreenSnapshotModel?
    let isLight: Bool
    let onInput: (String) -> Void
    let onResize: (Int, Int) -> Void

    func makeNSView(context: Context) -> TerminalGridNSView {
        let v = TerminalGridNSView()
        v.onInput = onInput
        v.onResize = onResize
        v.update(snapshot: snapshot, isLight: isLight)
        return v
    }

    func updateNSView(_ nsView: TerminalGridNSView, context: Context) {
        nsView.onInput = onInput
        nsView.onResize = onResize
        nsView.update(snapshot: snapshot, isLight: isLight)
    }
}

final class TerminalGridNSView: NSView {
    private var buffer = TerminalScreenBuffer()
    private var isLight: Bool = false
    private var lastReportedGrid: (cols: Int, rows: Int) = (0, 0)
    var onInput: ((String) -> Void)?
    var onResize: ((Int, Int) -> Void)?

    private let lineHeight: CGFloat = 18.0
    private let insetX: CGFloat = 12.0
    private let insetY: CGFloat = 10.0

    override var acceptsFirstResponder: Bool { true }
    override var isFlipped: Bool { true }

    func update(snapshot: TerminalScreenSnapshotModel?, isLight: Bool) {
        self.isLight = isLight
        buffer.apply(snapshot)
        needsDisplay = true
    }

    override func mouseDown(with event: NSEvent) {
        window?.makeFirstResponder(self)
        super.mouseDown(with: event)
    }

    override func setFrameSize(_ newSize: NSSize) {
        super.setFrameSize(newSize)
        reportGridResizeIfNeeded(size: newSize)
    }

    override func layout() {
        super.layout()
        reportGridResizeIfNeeded(size: bounds.size)
    }

    private func reportGridResizeIfNeeded(size: NSSize) {
        let usableW = size.width - insetX * 2
        let usableH = size.height - insetY * 2
        guard usableW > 40, usableH > 36 else { return }
        let font = ZedFonts.nsMono(12.5)
        let charW = max(("M" as NSString).size(withAttributes: [.font: font]).width, 6.0)
        let cols = max(20, min(400, Int(floor(usableW / charW))))
        let rows = max(6, min(160, Int(floor(usableH / lineHeight))))
        if cols != lastReportedGrid.cols || rows != lastReportedGrid.rows {
            lastReportedGrid = (cols, rows)
            onResize?(cols, rows)
        }
    }

    override func keyDown(with event: NSEvent) {
        let flags = event.modifierFlags
        if flags.contains(.command) {
            super.keyDown(with: event)
            return
        }
        if let seq = TerminalKeyTranslator.translate(
            keyCode: event.keyCode,
            characters: event.characters,
            charactersIgnoringModifiers: event.charactersIgnoringModifiers,
            control: flags.contains(.control),
            shift: flags.contains(.shift),
            command: flags.contains(.command)
        ) {
            onInput?(seq)
        }
    }

    override func draw(_ dirtyRect: NSRect) {
        let bgColor = isLight
            ? NSColor(srgbRed: 0.98, green: 0.98, blue: 0.98, alpha: 1)
            : NSColor(srgbRed: 0x28 / 255.0, green: 0x2c / 255.0, blue: 0x33 / 255.0, alpha: 1)
        let defaultFg = isLight
            ? NSColor(srgbRed: 0x24 / 255.0, green: 0x25 / 255.0, blue: 0x29 / 255.0, alpha: 1)
            : NSColor(srgbRed: 0xdc / 255.0, green: 0xe0 / 255.0, blue: 0xe5 / 255.0, alpha: 1)
        let cursorColor = NSColor(srgbRed: 0x74 / 255.0, green: 0xad / 255.0, blue: 0xe8 / 255.0, alpha: 0.75)

        bgColor.setFill()
        dirtyRect.fill()

        let regularFont = ZedFonts.nsMono(12.5, bold: false)
        let boldFont = ZedFonts.nsMono(12.5, bold: true)
        let charWidth = max(("M" as NSString).size(withAttributes: [.font: regularFont]).width, 6.0)

        if buffer.lines.isEmpty {
            let placeholder = "AgentsDock v2 Native Terminal ready (Rust VT100 screen-diff mode)."
            (placeholder as NSString).draw(
                at: NSPoint(x: insetX, y: insetY),
                withAttributes: [.font: regularFont, .foregroundColor: defaultFg.withAlphaComponent(0.65)]
            )
            return
        }

        for (idx, line) in buffer.lines.enumerated() {
            let y = insetY + CGFloat(idx) * lineHeight
            if y > dirtyRect.maxY { break }
            if y + lineHeight < dirtyRect.minY { continue }
            guard !line.isEmpty else { continue }

            let attrStr = idx < buffer.rowAttrs.count ? buffer.rowAttrs[idx] : ""
            if attrStr.isEmpty {
                (line as NSString).draw(
                    at: NSPoint(x: insetX, y: y),
                    withAttributes: [.font: regularFont, .foregroundColor: defaultFg]
                )
            } else {
                let chars = Array(line)
                let runs = TerminalAttrParser.parseRuns(attrs: attrStr, lineLength: chars.count)
                for run in runs {
                    let slice = String(chars[run.startCol..<run.endCol])
                    let x = insetX + CGFloat(run.startCol) * charWidth
                    if let bgRGB = TerminalAttrParser.rgb(forCode: run.bgCode, isLight: isLight) {
                        NSColor(
                            srgbRed: CGFloat(bgRGB.r) / 255.0,
                            green: CGFloat(bgRGB.g) / 255.0,
                            blue: CGFloat(bgRGB.b) / 255.0,
                            alpha: 1.0
                        ).setFill()
                        NSRect(
                            x: x,
                            y: y,
                            width: CGFloat(run.endCol - run.startCol) * charWidth,
                            height: lineHeight
                        ).fill()
                    }
                    let fgColor: NSColor
                    if let fgRGB = TerminalAttrParser.rgb(forCode: run.fgCode, isLight: isLight) {
                        fgColor = NSColor(
                            srgbRed: CGFloat(fgRGB.r) / 255.0,
                            green: CGFloat(fgRGB.g) / 255.0,
                            blue: CGFloat(fgRGB.b) / 255.0,
                            alpha: 1.0
                        )
                    } else {
                        fgColor = defaultFg
                    }
                    (slice as NSString).draw(
                        at: NSPoint(x: x, y: y),
                        withAttributes: [
                            .font: run.bold ? boldFont : regularFont,
                            .foregroundColor: fgColor,
                        ]
                    )
                }
            }
        }

        if buffer.cursorVisible {
            let cx = insetX + CGFloat(buffer.cursorCol) * charWidth
            let cy = insetY + CGFloat(buffer.cursorRow) * lineHeight
            cursorColor.setFill()
            NSRect(x: cx, y: cy, width: max(charWidth, 7), height: lineHeight - 2).fill()
        }
    }
}
