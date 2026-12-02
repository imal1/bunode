import Foundation
import Testing
@testable import Bunode

/// Exercise the helper shipped in the app and the Supervisor used by the menu bar.
@MainActor
struct ControlTests {
    nonisolated private static func helper(_ endpoint: URL, _ args: [String], input: String = "", expectedExit: Int32? = 0) throws -> Data {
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
        if let expectedExit { #expect(process.terminationStatus == expectedExit) }
        return bytes
    }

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
            for (let i = 1; i <= 65; i++) console.log("line " + i);
            require("net").createServer().listen(0, "127.0.0.1", () => console.log("listening"));
            """,
        ])
        _ = await model.addProject(at: folder)
        let project = try #require(model.snapshot.projects.first)
        let service = try await model.addService(to: project.id, name: "web", command: "node server.js", folder: nil).get()

        func call(_ tool: String, _ args: [String: Any]) throws -> [String: Any] {
            let frames: [[String: Any]] = [
                ["jsonrpc": "2.0", "id": 1, "method": "initialize", "params": [
                    "protocolVersion": "2025-11-25", "capabilities": [:], "clientInfo": ["name": "test", "version": "1"],
                ]],
                ["jsonrpc": "2.0", "method": "notifications/initialized"],
                ["jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": ["name": tool, "arguments": args]],
            ]
            let input = try frames.map { String(decoding: try JSONSerialization.data(withJSONObject: $0), as: UTF8.self) }
                .joined(separator: "\n") + "\n"
            let bytes = try Self.helper(endpoint, ["mcp"], input: input)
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
        let again = try Self.helper(endpoint, ["start", "web", "--project", "shop"])
        let result = try #require(try JSONSerialization.jsonObject(with: again) as? [String: [String: Any]])
        #expect(result["service"]?["run"] as? Int == 1)
        let log = try call("logs", target)
        let lines = try #require(log["lines"] as? [String])
        #expect(lines.count == 50 && lines.contains(where: { $0.contains("listening") }))
        let more = try call("logs", ["project": project.name, "service": service.name, "lines": 60])
        #expect((more["lines"] as? [String])?.count == 60)
        let restarted = try #require(try call("restart", target)["service"] as? [String: Any])
        #expect(restarted["run"] as? Int == 2)
        _ = try call("stop", target)
        model.refresh()
        #expect(model.service(service.id)?.status == .stopped)
    }

    @Test func portlessRunKeepsItsOriginalStopTimeout() async throws {
        let data = TemporaryDirectory()
        let code = TemporaryDirectory()
        let model = AppModel(dataDirectory: data.url)
        let endpoint = URL(fileURLWithPath: "/tmp").appending(path: "bunode-test-\(UUID())")
        defer { try? FileManager.default.removeItem(at: endpoint) }
        #expect(model.core.enableControl(directory: endpoint.path) == nil)
        _ = await model.addProject(at: code.folder("shop", files: [
            "bot.js": "process.on('SIGTERM', () => {}); setInterval(() => {}, 1000);",
        ]))
        let project = try #require(model.snapshot.projects.first)
        _ = try await model.addService(to: project.id, name: "bot", command: "node bot.js", folder: nil).get()
        try model.core.setForceStopAfter(seconds: 10)
        func control(_ action: String) throws -> [String: Any] {
            let output = try Self.helper(endpoint, [action, "bot", "--project", "shop"])
            let reply = try #require(try JSONSerialization.jsonObject(with: output) as? [String: Any])
            return try #require(reply["service"] as? [String: Any])
        }
        let active = try control("start")
        #expect(active["status"] as? String == "running")
        #expect((active["ports"] as? [Int])?.isEmpty == true)
        try model.core.setForceStopAfter(seconds: 3)
        #expect(try control("stop")["status"] as? String == "stopped")
    }

    @Test func concurrentRestartCannotSubstituteANewerRunInTheStartReply() async throws {
        let data = TemporaryDirectory()
        let code = TemporaryDirectory()
        let model = AppModel(dataDirectory: data.url)
        let endpoint = URL(fileURLWithPath: "/tmp").appending(path: "bunode-test-\(UUID())")
        defer { try? FileManager.default.removeItem(at: endpoint) }
        #expect(model.core.enableControl(directory: endpoint.path) == nil)
        _ = await model.addProject(at: code.folder("shop"))
        let project = try #require(model.snapshot.projects.first)
        let service = try await model.addService(to: project.id, name: "bot", command: "/bin/sleep 30", folder: nil).get()
        defer { model.core.stop(serviceId: service.id) }
        let start = Task.detached {
            try Self.helper(endpoint, ["start", "bot", "--project", "shop"], expectedExit: nil)
        }
        let deadline = Date.now.addingTimeInterval(10)
        while model.service(service.id)?.status != .running, Date.now < deadline {
            try await Task.sleep(for: .milliseconds(20))
            model.refresh()
        }
        try model.core.restart(serviceId: service.id)
        let reply = try #require(try JSONSerialization.jsonObject(with: await start.value) as? [String: Any])
        if let error = reply["error"] as? [String: Any] {
            #expect(error["code"] as? String == "run_replaced")
            #expect(reply["run"] as? Int == 1)
            #expect(reply["current_run"] as? Int == 2)
        } else {
            // The observer may see Run 1 end just before Run 2 begins.
            let observed = try #require(reply["service"] as? [String: Any])
            #expect(observed["run"] as? Int == 1)
            #expect(observed["status"] as? String == "stopped")
        }
    }
}
