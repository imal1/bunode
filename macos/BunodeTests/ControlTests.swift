import Foundation
import Testing
@testable import Bunode

/// Exercise the helper shipped in the app and the Supervisor used by the menu bar.
@MainActor
struct ControlTests {
    @Test func mcpAndCLIControlTheSameRun() async throws {
        let data = TemporaryDirectory()
        let code = TemporaryDirectory()
        let model = AppModel(dataDirectory: data.url)
        // Unix socket paths have a small fixed length on macOS.
        let endpoint = URL(fileURLWithPath: "/tmp").appending(path: "bunode-test-\(UUID())")
        defer { try? FileManager.default.removeItem(at: endpoint) }
        #expect(model.core.enableControl(directory: endpoint.path) == nil)
        let folder = code.folder("shop", files: [
            "server.js": """
            require("net").createServer().listen(0, "127.0.0.1", () => console.log("listening"));
            """,
        ])
        _ = await model.addProject(at: folder)
        let project = try #require(model.snapshot.projects.first)
        let service = try await model.addService(to: project.id, name: "web", command: "node server.js", folder: nil).get()

        func helper(_ args: [String], input: String = "") throws -> Data {
            let process = Process()
            process.executableURL = Bundle.main.bundleURL.appending(path: "Contents/Helpers/bunode")
            process.arguments = args
            process.environment = ProcessInfo.processInfo.environment.merging(["BUNODE_CONTROL_DIR": endpoint.path]) { _, value in value }
            let stdin = Pipe(), stdout = Pipe()
            process.standardInput = stdin
            process.standardOutput = stdout
            try process.run()
            try stdin.fileHandleForWriting.write(contentsOf: Data(input.utf8))
            try stdin.fileHandleForWriting.close()
            let bytes = stdout.fileHandleForReading.readDataToEndOfFile()
            process.waitUntilExit()
            #expect(process.terminationStatus == 0)
            return bytes
        }

        func call(_ tool: String, _ args: [String: String]) throws -> [String: Any] {
            let frames: [[String: Any]] = [
                ["jsonrpc": "2.0", "id": 1, "method": "initialize", "params": [
                    "protocolVersion": "2025-11-25", "capabilities": [:], "clientInfo": ["name": "test", "version": "1"],
                ]],
                ["jsonrpc": "2.0", "method": "notifications/initialized"],
                ["jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": ["name": tool, "arguments": args]],
            ]
            let input = try frames.map { String(decoding: try JSONSerialization.data(withJSONObject: $0), as: UTF8.self) }
                .joined(separator: "\n") + "\n"
            let bytes = try helper(["mcp"], input: input)
            let last = try #require(bytes.split(separator: 10).last)
            let reply = try #require(try JSONSerialization.jsonObject(with: Data(last)) as? [String: Any])
            let result = try #require(reply["result"] as? [String: Any])
            #expect(result["isError"] as? Bool == false)
            return try #require(result["structuredContent"] as? [String: Any])
        }

        let target = ["project": project.name, "service": service.name]
        let projects = try call("projects", [:])
        #expect((projects["projects"] as? [[String: Any]])?.count == 1)
        let started = try #require(try call("start", target)["service"] as? [String: Any])
        model.refresh()
        let ports = try #require(started["ports"] as? [UInt16])
        #expect(!ports.isEmpty && model.service(service.id)?.livePorts == ports)
        #expect(model.service(service.id)?.status == .running)
        let again = try helper(["start", "web", "--project", "shop"])
        let result = try #require(try JSONSerialization.jsonObject(with: again) as? [String: [String: Any]])
        #expect(result["service"]?["run"] as? Int == 1)
        let log = try call("logs", target)
        #expect((log["lines"] as? [String])?.contains(where: { $0.contains("listening") }) == true)
        let restarted = try #require(try call("restart", target)["service"] as? [String: Any])
        #expect(restarted["run"] as? Int == 2)
        _ = try call("stop", target)
        model.refresh()
        #expect(model.service(service.id)?.status == .stopped)
    }
}
