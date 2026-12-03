import AppKit
import SwiftUI

struct MCPPane: View {
    let model: AppModel
    let toaster: Toaster
    private let destinations = MCPDestination.all()
    @State private var busy: String?
    @State private var imported: Set<String> = []
    @State private var conflict: Conflict?

    private struct Conflict: Identifiable {
        let target: MCPDestination
        let command: String
        let revision: String
        var id: String { target.id }
    }

    var body: some View {
        Form {
            Section {
                Toggle(isOn: Binding(get: { model.snapshot.settings.mcpEnabled }, set: { enabled in
                    do {
                        try model.core.setMcpEnabled(enabled: enabled)
                        model.refresh()
                    } catch { toaster.show(error.userMessage) }
                })) {
                    Text("Enable MCP")
                    Text("Allow agents to control Bunode services.")
                }
            }
            Section("Import into an agent") {
                ForEach(destinations) { target in
                    LabeledContent {
                        if busy == target.id {
                            ProgressView().controlSize(.mini)
                        } else {
                            Button(imported.contains(target.id) ? "Imported" : "Import") { install(target) }
                                .disabled(busy != nil)
                        }
                    } label: {
                        Text(verbatim: target.name)
                        if let file = target.file {
                            Text(verbatim: file.path.abbreviatingWithTilde)
                                .font(.caption).lineLimit(1).truncationMode(.middle)
                                .help(file.path)
                        } else {
                            Text("Choose agents in the Magpie Library after importing.")
                        }
                    }
                }
            }
            Section {
                Button("Copy generic configuration") {
                    NSPasteboard.general.clearContents()
                    NSPasteboard.general.setString(MCPImport.configuration, forType: .string)
                    toaster.show(String(localized: "Configuration copied."))
                }
            }
        }
        .formStyle(.grouped)
        .toggleStyle(.switch)
        .controlSize(.small)
        .alert(item: $conflict) { value in
            Alert(title: Text("Replace the existing bunode configuration?"),
                  message: Text("\(value.target.name)\nCurrent: \(value.command)\nNew: \(MCPImport.helper) mcp"),
                  primaryButton: .default(Text("Replace")) { install(value.target, replacing: value.revision) },
                  secondaryButton: .cancel())
        }
    }

    private func install(_ target: MCPDestination, replacing revision: String? = nil) {
        guard busy == nil else { return }
        busy = target.id
        let helper = MCPImport.helper
        Task {
            defer { busy = nil }
            do {
                let result = try await Task.detached {
                    try MCPImport.install(target, helper: helper, replacing: revision)
                }.value
                switch result {
                case .conflict(let command, let token):
                    imported.remove(target.id)
                    conflict = Conflict(target: target, command: command, revision: token)
                case .alreadyImported:
                    imported.insert(target.id)
                    toaster.show(String(localized: "Already imported into \(target.name)."))
                case .imported:
                    imported.insert(target.id)
                    if target.name == "Claude Desktop" {
                        toaster.show(String(localized: "Restart Claude Desktop to load Bunode."))
                    } else {
                        toaster.show(String(localized: "Imported into \(target.name)."))
                    }
                }
            } catch AgentConfigError.Invalid(let detail) {
                imported.remove(target.id)
                toaster.show(detail)
            } catch {
                imported.remove(target.id)
                toaster.show(error.localizedDescription)
            }
        }
    }
}
