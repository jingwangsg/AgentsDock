import AgentsDockCoreSwift
import AppKit
import SwiftUI

/// Pixel-matched Zed-skin Conversation Timeline (`zed-skin.timeline.css`):
/// - `max-width: 850px`, `20px` horizontal padding, `--surface` background
/// - User message: full-width `--bg` card, `1px` `--border`, `6px` radius, Lilex 13px/1.55, floating hover actions
/// - Assistant message: plain markdown (Rust pre-parsed `CachedMarkdownBlockModel`s), NO box
/// - Reasoning / Tool rows: `24px` muted row, 14px icon left, hover-only chevron right, `1px` left-rail expanded body
public struct NativeTimelineView: View {
    @Bindable var vm: AppViewModel
    public let isSecondary: Bool
    @State private var expandedRows: Set<String> = []
    @State private var hoveredRowId: String? = nil

    public init(vm: AppViewModel, isSecondary: Bool = false) {
        self.vm = vm
        self.isSecondary = isSecondary
    }

    private var targetSessionId: String? {
        isSecondary ? vm.snapshot.secondary_session_id : vm.snapshot.active_session_id
    }

    private var targetSession: SessionModel? {
        isSecondary ? vm.secondarySession : vm.activeSession
    }

    private var targetTimeline: SemanticTimelineModel {
        isSecondary ? vm.snapshot.secondary_timeline : vm.snapshot.timeline
    }

    private var targetMarkdownBySeq: [String: [CachedMarkdownBlockModel]] {
        isSecondary ? vm.snapshot.secondary_rendered_markdown_by_seq : vm.snapshot.rendered_markdown_by_seq
    }

    private var rowScopeKey: String {
        "\(vm.snapshot.active_profile_id ?? "")::\(targetSessionId ?? "")"
    }

    private func scopedRowKey(_ row: TimelineRowModel) -> String {
        "\(rowScopeKey)::\(row.id)"
    }

    public var body: some View {
        let p = vm.palette
        let timeline = targetTimeline
        ScrollViewReader { proxy in
            ScrollView(.vertical, showsIndicators: true) {
                LazyVStack(alignment: .leading, spacing: 4) {
                    if timeline.rows.isEmpty {
                        emptyStateView(p)
                    } else {
                        ForEach(timeline.rows) { row in
                            timelineRowView(row, p: p)
                                .id(scopedRowKey(row))
                        }
                        if targetSession?.running == true {
                            HStack(spacing: 8) {
                                ProgressView()
                                    .controlSize(.mini)
                                    .scaleEffect(0.75)
                                Text("Running...")
                                    .font(ZedFonts.ui(12))
                                    .foregroundColor(p.muted)
                            }
                            .padding(.top, 6)
                            .padding(.horizontal, 6)
                        }
                    }
                    Color.clear.frame(height: 12).id("timeline-bottom")
                }
                .frame(maxWidth: ZedMetrics.timelineMaxWidth, alignment: .leading)
                .padding(.horizontal, 20)
                .padding(.vertical, 12)
                .frame(maxWidth: .infinity)
            }
            .background(p.surface)
            .onChange(of: rowScopeKey) { _, _ in
                expandedRows.removeAll()
                hoveredRowId = nil
            }
            .onChange(of: timeline.latest_seq) { _, _ in
                withAnimation(.easeOut(duration: 0.12)) {
                    proxy.scrollTo("timeline-bottom", anchor: .bottom)
                }
            }
        }
    }

    @ViewBuilder
    private func timelineRowView(_ row: TimelineRowModel, p: ZedPalette) -> some View {
        switch row.kind {
        case "user_message":
            userCard(row, p: p)
        case "assistant_message":
            assistantProse(row, p: p)
        case "reasoning_trace":
            reasoningRow(row, p: p)
        case "tool_activity":
            toolRow(row, p: p)
        case "cross_chat_card":
            crossChatCard(row, p: p)
        case "subagent_summary_row":
            subagentRow(row, p: p)
        case "system_notice":
            systemNoticeRow(row, p: p)
        default:
            EmptyView()
        }
    }

    // Exact Zed user message: full-width --bg card, 1px --border, 6px radius, Lilex 13px
    private func userCard(_ row: TimelineRowModel, p: ZedPalette) -> some View {
        let rowKey = scopedRowKey(row)
        let hovered = hoveredRowId == rowKey
        return ZStack(alignment: .topTrailing) {
            VStack(alignment: .leading, spacing: 6) {
                if let refs = row.chat_refs, !refs.isEmpty {
                    HStack(spacing: 6) {
                        ForEach(refs, id: \.self) { r in
                            Text("@\(r)")
                                .font(ZedFonts.mono(11.5, bold: true))
                                .foregroundColor(p.accent)
                                .padding(.horizontal, 6)
                                .padding(.vertical, 2)
                                .background(p.surface2, in: RoundedRectangle(cornerRadius: 4))
                        }
                    }
                }
                Text(row.text ?? "")
                    .font(ZedFonts.mono(13))
                    .lineSpacing(5)
                    .foregroundColor(p.text)
                    .textSelection(.enabled)
                    .frame(maxWidth: .infinity, alignment: .leading)
            }
            .padding(.horizontal, 12)
            .padding(.vertical, 12)
            .background(p.bg, in: RoundedRectangle(cornerRadius: ZedMetrics.radiusPopover))
            .overlay(
                RoundedRectangle(cornerRadius: ZedMetrics.radiusPopover)
                    .stroke(hovered ? p.borderFocused : p.border, lineWidth: 1)
            )
            .shadow(color: .black.opacity(p.isLight ? 0.06 : 0.14), radius: 3, y: 2)

            // Hover-only floating action pill at top-right (matching zed-skin.timeline.css:39-50)
            if hovered {
                HStack(spacing: 6) {
                    miniAction("doc.on.doc", help: "Copy") {
                        NSPasteboard.general.clearContents()
                        NSPasteboard.general.setString(row.text ?? "", forType: .string)
                    }
                    if let seq = row.seq, let sid = targetSessionId {
                        miniAction("pin", help: "Pin message") {
                            vm.dispatch([
                                "type": "add_pin",
                                "session_id": sid,
                                "event_seq": seq,
                                "label": String((row.text ?? "").prefix(48)),
                            ])
                        }
                        miniAction("arrow.uturn.backward", help: "Rewind here") {
                            vm.dispatch([
                                "type": "rewind_session",
                                "session_id": sid,
                                "through_seq": max(0, seq - 1),
                            ])
                        }
                        miniAction("bubble.left.and.bubble.right", help: "Side chat") {
                            vm.dispatch([
                                "type": "create_side_chat",
                                "parent_session_id": sid,
                                "question": "Explain turn #\(seq)",
                                "anchor_event_seq": seq,
                            ])
                            vm.inspectorVisible = true
                            vm.inspectorTab = .sideChat
                        }
                    }
                }
                .padding(.horizontal, 6)
                .frame(height: 24)
                .background(p.bg, in: RoundedRectangle(cornerRadius: 4))
                .overlay(RoundedRectangle(cornerRadius: 4).stroke(p.border, lineWidth: 1))
                .offset(x: -10, y: -11)
            }
        }
        .padding(.top, 8)
        .padding(.bottom, 10)
        .onHover { inside in hoveredRowId = inside ? rowKey : nil }
    }

    // Exact Zed assistant message: plain markdown, no card box, Rust pre-parsed blocks
    private func assistantProse(_ row: TimelineRowModel, p: ZedPalette) -> some View {
        let seqKey = "\(row.seq ?? 0)"
        let blocks = targetMarkdownBySeq[seqKey] ?? []
        let rowKey = scopedRowKey(row)
        let hovered = hoveredRowId == rowKey

        return VStack(alignment: .leading, spacing: 8) {
            if blocks.isEmpty {
                Text(row.text ?? "")
                    .font(ZedFonts.ui(14))
                    .foregroundColor(p.text)
                    .textSelection(.enabled)
            } else {
                ForEach(blocks) { item in
                    renderMarkdownBlock(item.block, p: p)
                }
            }

            HStack(spacing: 10) {
                Spacer()
                Button {
                    NSPasteboard.general.clearContents()
                    NSPasteboard.general.setString(row.text ?? "", forType: .string)
                } label: {
                    Label("Copy", systemImage: "doc.on.doc")
                        .font(ZedFonts.ui(11))
                        .foregroundColor(p.muted)
                }
                .buttonStyle(.plain)
                if let seq = row.seq, let sid = targetSessionId {
                    Button {
                        vm.dispatch([
                            "type": "add_pin",
                            "session_id": sid,
                            "event_seq": seq,
                            "label": String((row.text ?? "").prefix(48)),
                        ])
                    } label: {
                        Label("Pin", systemImage: "pin")
                            .font(ZedFonts.ui(11))
                            .foregroundColor(p.muted)
                    }
                    .buttonStyle(.plain)
                }
            }
            .opacity(hovered ? 1.0 : 0.35)
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 6)
        .onHover { inside in hoveredRowId = inside ? rowKey : nil }
    }

    @ViewBuilder
    private func renderMarkdownBlock(_ block: RenderBlockModel, p: ZedPalette) -> some View {
        switch block.kind {
        case "heading":
            let sz: CGFloat = block.level == 1 ? 19 : (block.level == 2 ? 16 : 14.5)
            inlineText(block.inlines ?? [], p: p, baseFont: ZedFonts.ui(sz, weight: .semibold))
                .padding(.top, 4)
        case "paragraph":
            inlineText(block.inlines ?? [], p: p, baseFont: ZedFonts.ui(14))
                .lineSpacing(4)
        case "code_block":
            VStack(alignment: .leading, spacing: 0) {
                HStack {
                    Text((block.language?.isEmpty == false ? block.language! : "code").lowercased())
                        .font(ZedFonts.mono(10.5))
                        .foregroundColor(p.faint)
                    Spacer()
                    Button {
                        NSPasteboard.general.clearContents()
                        NSPasteboard.general.setString(block.code ?? "", forType: .string)
                    } label: {
                        Text("Copy")
                            .font(ZedFonts.ui(11))
                            .foregroundColor(p.muted)
                    }
                    .buttonStyle(.plain)
                }
                .padding(.horizontal, 10)
                .padding(.vertical, 5)
                .overlay(alignment: .bottom) { Rectangle().fill(p.borderSoft).frame(height: 1) }

                ScrollView(.horizontal, showsIndicators: true) {
                    Text(block.code ?? "")
                        .font(ZedFonts.mono(12.5))
                        .foregroundColor(p.text)
                        .textSelection(.enabled)
                        .padding(10)
                }
            }
            .background(p.bg, in: RoundedRectangle(cornerRadius: ZedMetrics.radiusCompact))
        case "table":
            VStack(alignment: .leading, spacing: 0) {
                if let headers = block.headers, !headers.isEmpty {
                    HStack(spacing: 0) {
                        ForEach(headers.indices, id: \.self) { i in
                            Text(headers[i])
                                .font(ZedFonts.ui(12, weight: .semibold))
                                .foregroundColor(p.text)
                                .frame(maxWidth: .infinity, alignment: .leading)
                                .padding(.horizontal, 8)
                                .padding(.vertical, 6)
                        }
                    }
                    .background(p.surface2)
                }
                ForEach((block.rows ?? []).indices, id: \.self) { r in
                    let cols = block.rows?[r] ?? []
                    HStack(spacing: 0) {
                        ForEach(cols.indices, id: \.self) { c in
                            Text(cols[c])
                                .font(ZedFonts.ui(12))
                                .foregroundColor(p.muted)
                                .frame(maxWidth: .infinity, alignment: .leading)
                                .padding(.horizontal, 8)
                                .padding(.vertical, 5)
                        }
                    }
                    .overlay(alignment: .top) { Rectangle().fill(p.borderSoft).frame(height: 1) }
                }
            }
            .background(p.bg, in: RoundedRectangle(cornerRadius: ZedMetrics.radiusCompact))
            .overlay(RoundedRectangle(cornerRadius: ZedMetrics.radiusCompact).stroke(p.border, lineWidth: 1))
        case "list":
            VStack(alignment: .leading, spacing: 4) {
                ForEach((block.items ?? []).indices, id: \.self) { idx in
                    HStack(alignment: .top, spacing: 6) {
                        Text(block.ordered == true ? "\(idx + 1)." : "•")
                            .font(ZedFonts.ui(13))
                            .foregroundColor(p.faint)
                        inlineText(block.items?[idx] ?? [], p: p, baseFont: ZedFonts.ui(14))
                    }
                }
            }
        case "block_quote":
            Text(block.text ?? "")
                .font(ZedFonts.ui(13.5))
                .foregroundColor(p.muted)
                .padding(.leading, 12)
                .overlay(alignment: .leading) { Rectangle().fill(p.border).frame(width: 2) }
        case "math_block":
            Text(block.latex ?? "")
                .font(ZedFonts.mono(13))
                .foregroundColor(p.accent)
                .padding(10)
                .frame(maxWidth: .infinity, alignment: .center)
                .background(p.bg, in: RoundedRectangle(cornerRadius: ZedMetrics.radiusCompact))
        case "thematic_break":
            Rectangle().fill(p.borderSoft).frame(height: 1).padding(.vertical, 4)
        default:
            EmptyView()
        }
    }

    private func inlineText(_ inlines: [RenderInlineModel], p: ZedPalette, baseFont: Font) -> Text {
        var result = AttributedString()
        for item in inlines {
            switch item.kind {
            case "bold":
                var seg = AttributedString(item.text ?? "")
                seg.font = baseFont.bold()
                seg.foregroundColor = p.text
                result.append(seg)
            case "italic":
                var seg = AttributedString(item.text ?? "")
                seg.font = baseFont.italic()
                seg.foregroundColor = p.text
                result.append(seg)
            case "code":
                var seg = AttributedString(" \(item.code ?? "") ")
                seg.font = ZedFonts.mono(12.5)
                seg.foregroundColor = p.accent
                result.append(seg)
            case "math_inline":
                var seg = AttributedString(item.latex ?? item.text ?? "")
                seg.font = ZedFonts.mono(12.5)
                seg.foregroundColor = p.accent
                result.append(seg)
            case "mention":
                var seg = AttributedString("\(item.prefix ?? "@")\(item.target ?? "")")
                seg.font = ZedFonts.mono(12.5, bold: true)
                seg.foregroundColor = p.accent
                result.append(seg)
            case "link":
                let labelText = (item.label?.isEmpty == false ? item.label! : (item.url ?? ""))
                var seg = AttributedString(labelText)
                seg.font = baseFont
                if let validURL = URLSchemeValidator.validatedMarkdownLinkURL(item.url) {
                    seg.link = validURL
                    seg.foregroundColor = p.accent
                    seg.underlineStyle = .single
                } else {
                    seg.foregroundColor = p.muted
                }
                result.append(seg)
            default:
                var seg = AttributedString(item.text ?? "")
                seg.font = baseFont
                seg.foregroundColor = p.text
                result.append(seg)
            }
        }
        return Text(result)
    }

    // Exact Zed 24px muted row + 1px left-rail expanded body (no box)
    private func reasoningRow(_ row: TimelineRowModel, p: ZedPalette) -> some View {
        let rowKey = scopedRowKey(row)
        let isOpen = expandedRows.contains(rowKey)
        let hovered = hoveredRowId == rowKey
        return VStack(alignment: .leading, spacing: 2) {
            Button {
                if isOpen { expandedRows.remove(rowKey) } else { expandedRows.insert(rowKey) }
            } label: {
                HStack(spacing: 6) {
                    Image(systemName: "brain")
                        .font(.system(size: 12))
                        .foregroundColor(p.muted)
                    Text(row.summary ?? "Thought trace")
                        .font(ZedFonts.ui(13))
                        .foregroundColor(p.muted)
                        .lineLimit(1)
                    if row.partial == true {
                        Text("partial")
                            .font(ZedFonts.ui(10.5))
                            .foregroundColor(p.faint)
                    }
                    Spacer()
                    Image(systemName: isOpen ? "chevron.down" : "chevron.right")
                        .font(.system(size: 10))
                        .foregroundColor(p.muted)
                        .opacity((hovered || isOpen) ? 0.8 : 0)
                }
                .padding(.horizontal, 4)
                .frame(minHeight: ZedMetrics.activityRowHeight)
                .background(hovered ? p.surface2.opacity(0.5) : Color.clear, in: RoundedRectangle(cornerRadius: 3))
            }
            .buttonStyle(.plain)
            .onHover { inside in hoveredRowId = inside ? rowKey : nil }

            if isOpen {
                let blocks = targetMarkdownBySeq["\(row.seq ?? 0)"] ?? []
                VStack(alignment: .leading, spacing: 6) {
                    if blocks.isEmpty {
                        Text(row.body ?? "")
                            .font(ZedFonts.ui(13))
                            .lineSpacing(4)
                            .foregroundColor(p.muted)
                            .textSelection(.enabled)
                    } else {
                        ForEach(blocks) { item in
                            renderMarkdownBlock(item.block, p: p)
                        }
                    }
                }
                .padding(.leading, 14)
                .overlay(alignment: .leading) {
                    Rectangle().fill(p.border).frame(width: 1)
                }
                .padding(.leading, 10)
                .padding(.bottom, 6)
            }
        }
    }

    private func toolRow(_ row: TimelineRowModel, p: ZedPalette) -> some View {
        let rowKey = scopedRowKey(row)
        let isOpen = expandedRows.contains(rowKey)
        let hovered = hoveredRowId == rowKey
        return VStack(alignment: .leading, spacing: 2) {
            Button {
                if isOpen { expandedRows.remove(rowKey) } else { expandedRows.insert(rowKey) }
            } label: {
                HStack(spacing: 6) {
                    Image(systemName: "terminal")
                        .font(.system(size: 12))
                        .foregroundColor(p.muted)
                    Text(row.tool_name ?? "tool")
                        .font(ZedFonts.ui(13))
                        .foregroundColor(p.muted)
                    if let inp = row.input_preview, !inp.isEmpty {
                        Text(inp)
                            .font(ZedFonts.mono(11.5))
                            .foregroundColor(p.faint)
                            .lineLimit(1)
                    }
                    Spacer()
                    if let blob = row.output_blob {
                        Text("\(blob.byte_size / 1024) KB")
                            .font(ZedFonts.mono(10.5))
                            .foregroundColor(p.amber)
                    }
                    Image(systemName: isOpen ? "chevron.down" : "chevron.right")
                        .font(.system(size: 10))
                        .foregroundColor(p.muted)
                        .opacity((hovered || isOpen) ? 0.8 : 0)
                }
                .padding(.horizontal, 4)
                .frame(minHeight: ZedMetrics.activityRowHeight)
                .background(hovered ? p.surface2.opacity(0.5) : Color.clear, in: RoundedRectangle(cornerRadius: 3))
            }
            .buttonStyle(.plain)
            .onHover { inside in hoveredRowId = inside ? rowKey : nil }

            if isOpen {
                VStack(alignment: .leading, spacing: 6) {
                    if let blob = row.output_blob {
                        if let full = vm.expandedBlobs[blob.sha256] {
                            Text(full)
                                .font(ZedFonts.mono(12))
                                .foregroundColor(p.muted)
                                .textSelection(.enabled)
                        } else {
                            Text("\(blob.head_preview)\n... [\(blob.byte_size) bytes truncated for low bandwidth] ...\n\(blob.tail_preview)")
                                .font(ZedFonts.mono(12))
                                .foregroundColor(p.muted)
                            if let err = vm.blobErrors[blob.sha256] {
                                Text("Blob unavailable: \(err)")
                                    .font(ZedFonts.ui(11.5))
                                    .foregroundColor(p.danger)
                            }
                            if vm.loadingBlobs.contains(blob.sha256) {
                                Text("Fetching full output...")
                                    .font(ZedFonts.ui(11.5))
                                    .foregroundColor(p.muted)
                            } else {
                                Button(vm.blobErrors[blob.sha256] == nil
                                       ? "Expand full output (\(blob.byte_size) B via SHA-256 Blob)"
                                       : "Retry full output (\(blob.byte_size) B)") {
                                    vm.expandBlob(blob.sha256)
                                }
                                .buttonStyle(.plain)
                                .font(ZedFonts.ui(11.5, weight: .medium))
                                .foregroundColor(p.accent)
                            }
                        }
                    } else if let out = row.output_preview, !out.isEmpty {
                        Text(out)
                            .font(ZedFonts.mono(12))
                            .foregroundColor(p.muted)
                            .textSelection(.enabled)
                    }
                }
                .padding(.leading, 14)
                .overlay(alignment: .leading) {
                    Rectangle().fill(p.border).frame(width: 1)
                }
                .padding(.leading, 10)
                .padding(.bottom, 6)
            }
        }
    }

    private func crossChatCard(_ row: TimelineRowModel, p: ZedPalette) -> some View {
        HStack(spacing: 10) {
            Image(systemName: row.direction == "incoming" ? "envelope.arrow.triangle.branch" : "paperplane")
                .foregroundColor(p.accent)
            VStack(alignment: .leading, spacing: 2) {
                Text("\(row.direction == "incoming" ? "From" : "To") @\(row.peer_title ?? "Peer") · \(row.status ?? "")")
                    .font(ZedFonts.ui(12, weight: .semibold))
                    .foregroundColor(p.text)
                Text(row.preview ?? "")
                    .font(ZedFonts.ui(12.5))
                    .foregroundColor(p.muted)
                    .lineLimit(3)
            }
            Spacer()
        }
        .padding(10)
        .background(p.bg, in: RoundedRectangle(cornerRadius: ZedMetrics.radiusCompact))
        .overlay(RoundedRectangle(cornerRadius: ZedMetrics.radiusCompact).stroke(p.border, lineWidth: 1))
        .padding(.vertical, 4)
    }

    private func subagentRow(_ row: TimelineRowModel, p: ZedPalette) -> some View {
        VStack(alignment: .leading, spacing: 2) {
            HStack(spacing: 8) {
                Image(systemName: "cpu")
                    .font(.system(size: 11.5))
                    .foregroundColor(p.accent)
                Text("Subagent \(row.subagent_id ?? "") · \(row.step_count ?? 0) steps · \(row.status ?? "")")
                    .font(ZedFonts.ui(12))
                    .foregroundColor(p.muted)
                Spacer()
            }
            if let latest = row.latest_text, !latest.isEmpty {
                Text(latest)
                    .font(ZedFonts.ui(11.5))
                    .foregroundColor(p.faint)
                    .lineLimit(2)
                    .padding(.leading, 20)
            }
        }
        .padding(.horizontal, 6)
        .padding(.vertical, 3)
    }

    private func systemNoticeRow(_ row: TimelineRowModel, p: ZedPalette) -> some View {
        let fg = row.level == "error" || row.level == "emergency" ? p.danger : (row.level == "warning" ? p.amber : p.muted)
        let bg = row.level == "error" || row.level == "emergency" ? p.dangerSurface : (row.level == "warning" ? p.amberSurface : p.surface2)
        return HStack(spacing: 6) {
            Image(systemName: row.level == "emergency" ? "exclamationmark.triangle.fill" : "info.circle")
                .font(.system(size: 11.5))
                .foregroundColor(fg)
            Text(row.message ?? "")
                .font(ZedFonts.ui(12))
                .foregroundColor(fg)
            Spacer()
        }
        .padding(.horizontal, 10)
        .padding(.vertical, 6)
        .background(bg, in: RoundedRectangle(cornerRadius: ZedMetrics.radiusCompact))
        .padding(.vertical, 4)
    }

    private func emptyStateView(_ p: ZedPalette) -> some View {
        VStack(spacing: 10) {
            Image(systemName: "bolt.horizontal.circle")
                .font(.system(size: 32))
                .foregroundColor(p.accent)
            Text("AgentsDock Native v2")
                .font(ZedFonts.ui(16, weight: .semibold))
                .foregroundColor(p.text)
            Text("Rust Core · QUIC + Stateful Zstd · SQLite WAL + FTS5 · Zero-DOM Native Rendering")
                .font(ZedFonts.ui(12.5))
                .foregroundColor(p.muted)
        }
        .frame(maxWidth: .infinity)
        .padding(.top, 80)
    }

    private func miniAction(_ systemName: String, help: String, action: @escaping () -> Void) -> some View {
        let p = vm.palette
        return Button(action: action) {
            Image(systemName: systemName)
                .font(.system(size: 11))
                .foregroundColor(p.muted)
        }
        .buttonStyle(.plain)
        .help(help)
    }
}
