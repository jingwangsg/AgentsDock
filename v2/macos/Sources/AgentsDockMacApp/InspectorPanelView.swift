import AgentsDockCoreSwift
import SwiftUI

/// Pixel-matched right Inspector Dock (`350px`, `--surface`, `1px` left `--border`):
/// Workspace Git Review, Scheduled Jobs, Side Chats, Team Network & Secure Peers, Live QUIC/Zstd Perf.
public struct InspectorPanelView: View {
    @Bindable var vm: AppViewModel
    @State private var jobTitle = ""
    @State private var jobCron = "*/15 * * * *"
    @State private var jobPrompt = ""
    @State private var sideQuestion = ""
    @State private var mailRecipient = "@@bulletin"
    @State private var mailSubject = ""
    @State private var mailBody = ""
    @State private var gitRepoPath = FileManager.default.currentDirectoryPath
    @State private var gitStatusOutput = ""

    public var body: some View {
        let p = vm.palette
        VStack(spacing: 0) {
            HStack(spacing: 4) {
                ForEach(InspectorTab.allCases, id: \.self) { tab in
                    let active = vm.inspectorTab == tab
                    Button {
                        vm.inspectorTab = tab
                    } label: {
                        Text(tab.rawValue)
                            .font(ZedFonts.ui(11.5, weight: active ? .semibold : .regular))
                            .foregroundColor(active ? p.text : p.muted)
                            .padding(.horizontal, 7)
                            .padding(.vertical, 4)
                            .background(active ? p.surface3 : Color.clear, in: RoundedRectangle(cornerRadius: 4))
                    }
                    .buttonStyle(.plain)
                }
                Spacer()
                Button {
                    vm.inspectorVisible = false
                } label: {
                    Image(systemName: "xmark")
                        .font(.system(size: 11))
                        .foregroundColor(p.muted)
                }
                .buttonStyle(.plain)
            }
            .padding(.horizontal, 10)
            .frame(height: 44)
            .overlay(alignment: .bottom) { Rectangle().fill(p.border).frame(height: 1) }

            ScrollView {
                VStack(alignment: .leading, spacing: 12) {
                    switch vm.inspectorTab {
                    case .filesGit:
                        gitSection(p)
                    case .jobs:
                        jobsSection(p)
                    case .sideChat:
                        sideChatSection(p)
                    case .team:
                        teamSection(p)
                    case .metrics:
                        metricsSection(p)
                    }
                }
                .padding(12)
            }
        }
        .frame(width: ZedMetrics.inspectorWidth)
        .background(p.surface)
        .overlay(alignment: .leading) { Rectangle().fill(p.border).frame(width: 1) }
    }

    private func gitSection(_ p: ZedPalette) -> some View {
        VStack(alignment: .leading, spacing: 8) {
            Text("WORKSPACE GIT (STALENESS-FENCED)")
                .font(ZedFonts.ui(10.5, weight: .semibold))
                .foregroundColor(p.faint)
            TextField("Repository path", text: $gitRepoPath)
                .textFieldStyle(.plain)
                .font(ZedFonts.mono(11.5))
                .padding(7)
                .background(p.bg, in: RoundedRectangle(cornerRadius: 4))
                .overlay(RoundedRectangle(cornerRadius: 4).stroke(p.border, lineWidth: 1))
            Button("Refresh Git Snapshot") {
                if let res = try? vm.core.dispatchRaw(["type": "git_snapshot", "repo_path": gitRepoPath]),
                   let data = res["data"],
                   let raw = try? JSONSerialization.data(withJSONObject: data, options: .prettyPrinted),
                   let str = String(data: raw, encoding: .utf8) {
                    gitStatusOutput = str
                }
            }
            .buttonStyle(.plain)
            .font(ZedFonts.ui(12, weight: .medium))
            .foregroundColor(p.textOnAccent)
            .padding(.horizontal, 10)
            .padding(.vertical, 5)
            .background(p.accent, in: RoundedRectangle(cornerRadius: 4))
            if !gitStatusOutput.isEmpty {
                Text(gitStatusOutput)
                    .font(ZedFonts.mono(11))
                    .foregroundColor(p.muted)
                    .textSelection(.enabled)
                    .padding(8)
                    .background(p.bg, in: RoundedRectangle(cornerRadius: 4))
            }
        }
    }

    private func jobsSection(_ p: ZedPalette) -> some View {
        VStack(alignment: .leading, spacing: 8) {
            Text("SCHEDULED JOBS (\(vm.snapshot.jobs.count))")
                .font(ZedFonts.ui(10.5, weight: .semibold))
                .foregroundColor(p.faint)
            ForEach(vm.snapshot.jobs) { job in
                HStack {
                    VStack(alignment: .leading, spacing: 2) {
                        Text(job.title).font(ZedFonts.ui(12.5, weight: .medium)).foregroundColor(p.text)
                        Text("\(job.cron_expression ?? "") · next: \(job.next_run_at_iso ?? "-")")
                            .font(ZedFonts.mono(10.5)).foregroundColor(p.faint).lineLimit(1)
                    }
                    Spacer()
                    Button {
                        vm.dispatch(["type": "delete_job", "job_id": job.id])
                    } label: {
                        Image(systemName: "trash").font(.system(size: 11)).foregroundColor(p.danger)
                    }
                    .buttonStyle(.plain)
                }
                .padding(8)
                .background(p.bg, in: RoundedRectangle(cornerRadius: 4))
                .overlay(RoundedRectangle(cornerRadius: 4).stroke(p.border, lineWidth: 1))
            }
            Divider()
            TextField("Job title", text: $jobTitle).textFieldStyle(.plain).font(ZedFonts.ui(12))
                .padding(6).background(p.bg, in: RoundedRectangle(cornerRadius: 4))
            TextField("Cron (e.g. */15 * * * *)", text: $jobCron).textFieldStyle(.plain).font(ZedFonts.mono(11.5))
                .padding(6).background(p.bg, in: RoundedRectangle(cornerRadius: 4))
            TextField("Prompt", text: $jobPrompt).textFieldStyle(.plain).font(ZedFonts.ui(12))
                .padding(6).background(p.bg, in: RoundedRectangle(cornerRadius: 4))
            Button("Create Scheduled Job") {
                guard let sid = vm.snapshot.active_session_id, !jobTitle.isEmpty else { return }
                vm.dispatch([
                    "type": "create_job",
                    "session_id": sid,
                    "title": jobTitle,
                    "prompt": jobPrompt.isEmpty ? jobTitle : jobPrompt,
                    "cron_expression": jobCron,
                    "context_mode": "chat",
                ])
                jobTitle = ""
                jobPrompt = ""
            }
            .buttonStyle(.plain)
            .font(ZedFonts.ui(12, weight: .medium))
            .foregroundColor(p.textOnAccent)
            .padding(.horizontal, 10).padding(.vertical, 5)
            .background(p.accent, in: RoundedRectangle(cornerRadius: 4))
        }
    }

    private func sideChatSection(_ p: ZedPalette) -> some View {
        VStack(alignment: .leading, spacing: 8) {
            Text("SIDE CHATS (\(vm.snapshot.side_chats.count))")
                .font(ZedFonts.ui(10.5, weight: .semibold)).foregroundColor(p.faint)
            ForEach(vm.snapshot.side_chats) { thread in
                VStack(alignment: .leading, spacing: 3) {
                    Text(thread.question).font(ZedFonts.ui(12.5, weight: .medium)).foregroundColor(p.text)
                    Text(thread.answer ?? "Status: \(thread.status)")
                        .font(ZedFonts.ui(11.5)).foregroundColor(p.muted)
                }
                .padding(8)
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(p.bg, in: RoundedRectangle(cornerRadius: 4))
            }
            TextField("Ask isolated side question...", text: $sideQuestion)
                .textFieldStyle(.plain).font(ZedFonts.ui(12))
                .padding(6).background(p.bg, in: RoundedRectangle(cornerRadius: 4))
            Button("Ask Side Chat") {
                guard let sid = vm.snapshot.active_session_id, !sideQuestion.isEmpty else { return }
                vm.dispatch([
                    "type": "create_side_chat",
                    "parent_session_id": sid,
                    "question": sideQuestion,
                ])
                sideQuestion = ""
            }
            .buttonStyle(.plain)
            .font(ZedFonts.ui(12, weight: .medium)).foregroundColor(p.textOnAccent)
            .padding(.horizontal, 10).padding(.vertical, 5)
            .background(p.accent, in: RoundedRectangle(cornerRadius: 4))
        }
    }

    private func teamSection(_ p: ZedPalette) -> some View {
        VStack(alignment: .leading, spacing: 8) {
            Text("TEAM MAIL & SECURE PEERS (ED25519)")
                .font(ZedFonts.ui(10.5, weight: .semibold)).foregroundColor(p.faint)
            Button("Generate Signed Peer Invite") {
                let ep = vm.activeProfile?.quic_addr ?? "127.0.0.1:7852"
                vm.dispatch(["type": "secure_peer_generate_invite", "endpoint": "quic://\(ep)"])
            }
            .buttonStyle(.plain)
            .font(ZedFonts.ui(12, weight: .medium)).foregroundColor(p.textOnAccent)
            .padding(.horizontal, 10).padding(.vertical, 5)
            .background(p.accent, in: RoundedRectangle(cornerRadius: 4))

            ForEach(vm.snapshot.secure_peers) { peer in
                VStack(alignment: .leading, spacing: 2) {
                    Text("\(peer.name) (\(peer.peer_id))").font(ZedFonts.mono(11)).foregroundColor(p.text)
                    Text(peer.endpoint ?? "").font(ZedFonts.mono(10)).foregroundColor(p.faint)
                }
                .padding(7).frame(maxWidth: .infinity, alignment: .leading)
                .background(p.bg, in: RoundedRectangle(cornerRadius: 4))
            }

            Divider()
            TextField("Recipient", text: $mailRecipient).textFieldStyle(.plain).font(ZedFonts.mono(11.5))
                .padding(6).background(p.bg, in: RoundedRectangle(cornerRadius: 4))
            TextField("Subject", text: $mailSubject).textFieldStyle(.plain).font(ZedFonts.ui(12))
                .padding(6).background(p.bg, in: RoundedRectangle(cornerRadius: 4))
            TextField("Body", text: $mailBody).textFieldStyle(.plain).font(ZedFonts.ui(12))
                .padding(6).background(p.bg, in: RoundedRectangle(cornerRadius: 4))
            Button("Send Team Mail") {
                guard !mailSubject.isEmpty else { return }
                vm.dispatch([
                    "type": "send_team_mail",
                    "team_id": "default",
                    "recipient": mailRecipient,
                    "subject": mailSubject,
                    "body": mailBody,
                ])
                mailSubject = ""
                mailBody = ""
            }
            .buttonStyle(.plain)
            .font(ZedFonts.ui(12, weight: .medium)).foregroundColor(p.textOnAccent)
            .padding(.horizontal, 10).padding(.vertical, 5)
            .background(p.accent, in: RoundedRectangle(cornerRadius: 4))

            ForEach(vm.snapshot.team_mail) { mail in
                VStack(alignment: .leading, spacing: 2) {
                    Text(mail.subject).font(ZedFonts.ui(12, weight: .semibold)).foregroundColor(p.text)
                    Text("\(mail.recipient) · \(mail.body)").font(ZedFonts.ui(11.5)).foregroundColor(p.muted)
                }
                .padding(7).frame(maxWidth: .infinity, alignment: .leading)
                .background(p.bg, in: RoundedRectangle(cornerRadius: 4))
            }
        }
    }

    private func metricsSection(_ p: ZedPalette) -> some View {
        let m = vm.snapshot.metrics
        let ratio = m.bytes_wire_in > 0 ? Double(m.bytes_raw_in) / Double(m.bytes_wire_in) : 1.0
        return VStack(alignment: .leading, spacing: 8) {
            Text("LOW-BANDWIDTH & ENGINE TELEMETRY")
                .font(ZedFonts.ui(10.5, weight: .semibold)).foregroundColor(p.faint)
            metricRow("Transport", m.transport, p)
            metricRow("Bandwidth Mode", vm.snapshot.bandwidth_mode.uppercased(), p)
            metricRow("RTT", "\(m.rtt_ms) ms", p)
            metricRow("Raw vs Wire In", "\(m.bytes_raw_in) B / \(m.bytes_wire_in) B (\(String(format: "%.2fx", ratio)))", p)
            metricRow("Offline Outbox", "\(vm.snapshot.outbox_count) pending", p)
            metricRow("State Revision", "#\(vm.snapshot.revision)", p)

            Text("BANDWIDTH PROFILE")
                .font(ZedFonts.ui(10.5, weight: .semibold)).foregroundColor(p.faint).padding(.top, 6)
            HStack(spacing: 6) {
                ForEach(["auto", "full", "constrained", "extreme"], id: \.self) { mode in
                    let active = vm.snapshot.bandwidth_mode == mode
                    Button(mode.capitalized) {
                        vm.setBandwidthMode(mode)
                    }
                    .buttonStyle(.plain)
                    .font(ZedFonts.ui(11, weight: active ? .semibold : .regular))
                    .foregroundColor(active ? p.textOnAccent : p.muted)
                    .padding(.horizontal, 8).padding(.vertical, 4)
                    .background(active ? p.accent : p.surface2, in: RoundedRectangle(cornerRadius: 4))
                }
            }
        }
    }

    private func metricRow(_ label: String, _ value: String, _ p: ZedPalette) -> some View {
        HStack {
            Text(label).font(ZedFonts.ui(12)).foregroundColor(p.muted)
            Spacer()
            Text(value).font(ZedFonts.mono(11.5)).foregroundColor(p.text)
        }
        .padding(.horizontal, 8).padding(.vertical, 5)
        .background(p.bg, in: RoundedRectangle(cornerRadius: 4))
    }
}
