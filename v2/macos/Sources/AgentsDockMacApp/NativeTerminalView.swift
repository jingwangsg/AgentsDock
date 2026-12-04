import AgentsDockCoreSwift
import AppKit
import SwiftUI

/// Native CoreText/CGContext VT100 Terminal Grid Renderer (Zero xterm.js DOM/WebView overhead).
/// Renders Rust `TerminalScreenSnapshotModel` directly on `--bg` (#282c33) at native 120fps.
public struct NativeTerminalView: View {
    @Bindable var vm: AppViewModel
    @State private var commandInput: String = ""

    public var body: some View {
        let p = vm.palette
        VStack(spacing: 0) {
            HStack(spacing: 8) {
                Image(systemName: "terminal")
                    .font(.system(size: 12))
                    .foregroundColor(p.green)
                Text("Native VT100 Terminal · Mosh Diff Engine")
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
                onInput: { text in vm.sendTerminalInput(text) }
            )
            .frame(maxWidth: .infinity, maxHeight: .infinity)
            .background(p.bg)

            HStack(spacing: 8) {
                Text("$")
                    .font(ZedFonts.mono(12.5, bold: true))
                    .foregroundColor(p.green)
                TextField("Send terminal input (or type directly above)...", text: $commandInput)
                    .textFieldStyle(.plain)
                    .font(ZedFonts.mono(12.5))
                    .foregroundColor(p.text)
                    .onSubmit {
                        guard !commandInput.isEmpty else { return }
                        vm.sendTerminalInput("$ \(commandInput)\r\n")
                        commandInput = ""
                    }
                Button("Ctrl+C") {
                    vm.sendTerminalInput("^C\r\n")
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

    func makeNSView(context: Context) -> TerminalGridNSView {
        let v = TerminalGridNSView()
        v.onInput = onInput
        v.update(snapshot: snapshot, isLight: isLight)
        return v
    }

    func updateNSView(_ nsView: TerminalGridNSView, context: Context) {
        nsView.onInput = onInput
        nsView.update(snapshot: snapshot, isLight: isLight)
    }
}

final class TerminalGridNSView: NSView {
    private var lines: [String] = ["AgentsDock v2 Native Terminal ready (Rust VT100 screen-diff mode)."]
    private var cursorRow: Int = 0
    private var cursorCol: Int = 0
    private var isLight: Bool = false
    var onInput: ((String) -> Void)?

    override var acceptsFirstResponder: Bool { true }
    override var isFlipped: Bool { true }

    func update(snapshot: TerminalScreenSnapshotModel?, isLight: Bool) {
        self.isLight = isLight
        if let snap = snapshot {
            var next = Array(repeating: "", count: max(Int(snap.rows), 1))
            for row in snap.changed_rows where Int(row.row) < next.count {
                next[Int(row.row)] = row.text
            }
            self.lines = next
            self.cursorRow = Int(snap.cursor_row)
            self.cursorCol = Int(snap.cursor_col)
        }
        needsDisplay = true
    }

    override func keyDown(with event: NSEvent) {
        if let chars = event.characters, !chars.isEmpty {
            onInput?(chars)
        }
    }

    override func draw(_ dirtyRect: NSRect) {
        let bgColor = isLight
            ? NSColor(srgbRed: 0.98, green: 0.98, blue: 0.98, alpha: 1)
            : NSColor(srgbRed: 0x28 / 255.0, green: 0x2c / 255.0, blue: 0x33 / 255.0, alpha: 1)
        let fgColor = isLight
            ? NSColor(srgbRed: 0x24 / 255.0, green: 0x25 / 255.0, blue: 0x29 / 255.0, alpha: 1)
            : NSColor(srgbRed: 0xdc / 255.0, green: 0xe0 / 255.0, blue: 0xe5 / 255.0, alpha: 1)
        let cursorColor = NSColor(srgbRed: 0x74 / 255.0, green: 0xad / 255.0, blue: 0xe8 / 255.0, alpha: 0.75)

        bgColor.setFill()
        dirtyRect.fill()

        let font = ZedFonts.nsMono(12.5)
        let attrs: [NSAttributedString.Key: Any] = [
            .font: font,
            .foregroundColor: fgColor,
        ]
        let lineHeight: CGFloat = 18.0
        let charWidth: CGFloat = ("M" as NSString).size(withAttributes: attrs).width
        let insetX: CGFloat = 12.0
        let insetY: CGFloat = 10.0

        for (idx, line) in lines.enumerated() {
            let y = insetY + CGFloat(idx) * lineHeight
            if y > dirtyRect.maxY { break }
            if !line.isEmpty {
                (line as NSString).draw(at: NSPoint(x: insetX, y: y), withAttributes: attrs)
            }
        }

        let cx = insetX + CGFloat(cursorCol) * charWidth
        let cy = insetY + CGFloat(cursorRow) * lineHeight
        cursorColor.setFill()
        NSRect(x: cx, y: cy, width: max(charWidth, 7), height: lineHeight - 2).fill()
    }
}
