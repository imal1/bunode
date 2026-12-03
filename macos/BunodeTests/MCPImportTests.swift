import Foundation
import Testing
@testable import Bunode

struct MCPImportTests {
    @Test func changedConfigurationRequiresFreshReplacementConfirmation() throws {
        let temp = TemporaryDirectory()
        let file = temp.url.appending(path: "mcp.json")
        let target = MCPDestination(name: "Cursor", file: file, format: .mcpServers)
        let original = #"{"mcpServers":{"bunode":{"command":"/old","args":["mcp"]},"other":{}}}"#
        try Data(original.utf8).write(to: file)
        guard case .conflict(let command, let revision) = try MCPImport.install(target, helper: "/new") else {
            Issue.record("Expected a conflict"); return
        }
        #expect(command == "/old")
        let changed = original.replacingOccurrences(of: "other", with: "another")
        try Data(changed.utf8).write(to: file)
        guard case .conflict(_, let updated) = try MCPImport.install(target, helper: "/new", replacing: revision) else {
            Issue.record("Expected a new confirmation"); return
        }
        #expect(try String(contentsOf: file, encoding: .utf8) == changed)
        guard case .imported = try MCPImport.install(target, helper: "/new", replacing: updated) else {
            Issue.record("Expected replacement"); return
        }
        #expect(try String(contentsOf: file, encoding: .utf8).contains("another"))
        guard case .alreadyImported = try MCPImport.install(target, helper: "/new") else {
            Issue.record("Expected idempotent import"); return
        }
    }

    @Test func malformedConfigRemainsIntact() throws {
        let temp = TemporaryDirectory()
        let file = temp.url.appending(path: "config.toml")
        let target = MCPDestination(name: "Codex", file: file, format: .codex)
        let original = Data("[mcp_servers".utf8)
        try original.write(to: file)
        #expect(throws: (any Error).self) { try MCPImport.install(target, helper: "/new") }
        #expect(try Data(contentsOf: file) == original)
    }
}
