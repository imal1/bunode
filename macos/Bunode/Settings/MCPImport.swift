import Foundation
import CryptoKit

struct MCPDestination: Identifiable, Sendable {
    let name: String
    let file: URL?
    let format: AgentFormat
    var id: String { file?.path ?? name }

    static func all(home: URL = .homeDirectory, env: [String: String] = ProcessInfo.processInfo.environment) -> [Self] {
        func directory(_ variable: String, _ fallback: String) -> URL {
            if let path = env[variable], path.hasPrefix("/") { return URL(filePath: path) }
            return home.appending(path: fallback)
        }
        let config = directory("XDG_CONFIG_HOME", ".config")
        let openCode = config.appending(path: "opencode")
        let jsonc = openCode.appending(path: "opencode.jsonc")
        let support = home.appending(path: "Library/Application Support")
        let standard = home.appending(path: ".gemini/config/mcp_config.json")
        var targets = [
            Self(name: "Magpie", file: nil, format: .mcpServers),
            Self(name: "Codex", file: directory("CODEX_HOME", ".codex").appending(path: "config.toml"), format: .codex),
            Self(name: "Claude Code", file: home.appending(path: ".claude.json"), format: .mcpServers),
            Self(name: "Claude Desktop", file: support.appending(path: "Claude/claude_desktop_config.json"), format: .mcpServers),
            Self(name: "Cursor", file: home.appending(path: ".cursor/mcp.json"), format: .mcpServers),
            Self(name: "VS Code (Copilot)", file: support.appending(path: "Code/User/mcp.json"), format: .vsCode),
            Self(name: "Hermes", file: directory("HERMES_HOME", ".hermes").appending(path: "config.yaml"), format: .hermes),
            Self(name: "Pi", file: directory("PI_CODING_AGENT_DIR", ".pi/agent").appending(path: "mcp.json"), format: .mcpServers),
            Self(name: "DeepSeek Harness", file: directory("DSH_HOME", ".dsh").appending(path: "cordis.patch.yml"), format: .deepSeek),
            Self(name: "Antigravity", file: standard, format: .mcpServers)
        ]
        for (name, path) in [("Antigravity IDE", ".gemini/antigravity/mcp_config.json"),
                             ("Antigravity CLI", ".gemini/antigravity-cli/mcp_config.json")] {
            let file = home.appending(path: path)
            if FileManager.default.fileExists(atPath: file.path),
               !targets.contains(where: { $0.file?.resolvingSymlinksInPath() == file.resolvingSymlinksInPath() }) {
                targets.append(Self(name: name, file: file, format: .mcpServers))
            }
        }
        targets.append(Self(name: "OpenCode", file: FileManager.default.fileExists(atPath: jsonc.path) ? jsonc : openCode.appending(path: "opencode.json"), format: .openCode))
        return targets
    }
}

enum MCPImportResult: Sendable {
    case imported, alreadyImported
    case conflict(command: String, revision: String)
}

enum MCPImport {
    static var helper: String { Bundle.main.bundleURL.appending(path: "Contents/Helpers/bunode").path }
    static var configuration: String {
        let entry: [String: Any] = ["command": helper, "args": ["mcp"]]
        let bytes = try! JSONSerialization.data(withJSONObject: ["mcpServers": ["bunode": entry]], options: [.prettyPrinted, .sortedKeys, .withoutEscapingSlashes])
        return String(decoding: bytes, as: UTF8.self)
    }

    static func install(_ target: MCPDestination, helper: String, replacing revision: String? = nil) throws -> MCPImportResult {
        guard let url = target.file else { return try magpie(helper: helper, replacing: revision) }
        return try editFile(url) { bytes in
            guard let source = String(data: bytes, encoding: .utf8) else { throw ImportError("Expected UTF-8 at \(url.path)") }
            let edit = try prepareAgentEdit(format: target.format, source: source, helper: helper)
            if edit.alreadyImported { return (.alreadyImported, nil) }
            let token = digest(bytes)
            if let previous = edit.previousCommand, revision != token {
                return (.conflict(command: previous, revision: token), nil)
            }
            return (.imported, Data(edit.contents.utf8))
        }
    }

    private static func digest(_ bytes: Data) -> String { Data(SHA256.hash(data: bytes)).base64EncodedString() }

    private static let writeLock = NSLock()

    private static func read(_ file: URL) throws -> Data? {
        do { return try Data(contentsOf: file) }
        catch let error as CocoaError where error.code == .fileReadNoSuchFile { return nil }
    }

    /// Keep the original file and its permissions until the entire new file
    /// has reached disk. Recheck before renaming in case the agent edited it.
    private static func editFile(_ file: URL, edit: (Data) throws -> (MCPImportResult, Data?)) throws -> MCPImportResult {
        writeLock.lock()
        defer { writeLock.unlock() }
        let file = file.resolvingSymlinksInPath()
        let manager = FileManager.default
        let original = try read(file)
        let (state, replacement) = try edit(original ?? Data())
        guard let replacement else { return state }

        let directory = file.deletingLastPathComponent()
        try manager.createDirectory(at: directory, withIntermediateDirectories: true)
        let temp = directory.appending(path: ".bunode-\(UUID()).tmp")
        let attributes = original == nil ? [:] : try manager.attributesOfItem(atPath: file.path)
        let mode = attributes[.posixPermissions] as? NSNumber ?? 0o600
        guard manager.createFile(atPath: temp.path, contents: nil, attributes: [.posixPermissions: mode]) else {
            throw CocoaError(.fileWriteUnknown)
        }
        defer { try? manager.removeItem(at: temp) }
        let handle = try FileHandle(forWritingTo: temp)
        defer { try? handle.close() }
        try handle.write(contentsOf: replacement)
        try handle.synchronize()
        guard try read(file) == original else { throw ImportError(String(localized: "Configuration changed. Try importing again.")) }
        guard rename(temp.path, file.path) == 0 else { throw POSIXError(POSIXErrorCode(rawValue: errno) ?? .EIO) }
        return state
    }

    private static func magpie(helper: String, replacing revision: String?) throws -> MCPImportResult {
        let home = URL.homeDirectory
        let app = "magpie.app/Contents/MacOS/magpie"
        let candidates = [home.appending(path: ".local/bin/magpie"), URL(filePath: "/Applications").appending(path: app),
                          home.appending(path: "Applications").appending(path: app), URL(filePath: "/opt/homebrew/bin/magpie"), URL(filePath: "/usr/local/bin/magpie")]
        guard let binary = candidates.first(where: { FileManager.default.isExecutableFile(atPath: $0.path) }) else {
            throw ImportError(String(localized: "Install Magpie to import into its Library."))
        }
        func run(_ args: [String]) throws -> String {
            let process = Process(), pipe = Pipe()
            process.executableURL = binary
            process.arguments = args
            process.standardOutput = pipe
            process.standardError = pipe
            process.standardInput = FileHandle.nullDevice
            try process.run()
            let data = pipe.fileHandleForReading.readDataToEndOfFile()
            process.waitUntilExit()
            let text = String(decoding: data, as: UTF8.self).trimmingCharacters(in: .whitespacesAndNewlines)
            guard process.terminationStatus == 0 else { throw ImportError(text) }
            return text
        }
        let prefix = ["library", "mcp"]
        let current: String
        do { current = try run(prefix + ["show", "bunode"]) }
        catch let error as ImportError where error.message.contains("no server called bunode") {
            _ = try run(prefix + ["add", "bunode", helper, "mcp", "agents=none", "--local"])
            return .imported
        }
        guard let entry = try JSONSerialization.jsonObject(with: Data(current.utf8)) as? [String: Any] else {
            throw ImportError("Invalid Magpie server definition")
        }
        if entry["command"] as? String == helper, entry["args"] as? [String] == ["mcp"], entry["local"] as? Bool == true {
            // Also retries distribution if a previous sync was interrupted.
            _ = try run(["library", "sync"])
            return .alreadyImported
        }
        let token = digest(try JSONSerialization.data(withJSONObject: entry, options: .sortedKeys))
        let command = entry["command"] as? String ?? entry["url"] as? String ?? "bunode"
        guard token == revision else { return .conflict(command: command, revision: token) }

        // Magpie rejects duplicate adds. Replace one Library record atomically
        // so failed registration cannot leave a removed server or lose its agents.
        let location = try run(["data"]).components(separatedBy: .newlines).first(where: { $0.hasPrefix("files: /") })
        guard let location else { throw ImportError("Could not locate the Magpie Library") }
        let file = URL(filePath: String(location.dropFirst("files: ".count))).appending(path: "library.json")
        let state = try editFile(file) { bytes in
            guard var library = try JSONSerialization.jsonObject(with: bytes) as? [String: Any],
                  var servers = library["mcp"] as? [[String: Any]],
                  let index = servers.firstIndex(where: { $0["name"] as? String == "bunode" }),
                  (servers[index] as NSDictionary).isEqual(to: entry) else {
                throw ImportError(String(localized: "Configuration changed. Try importing again."))
            }
            servers[index] = ["name": "bunode", "transport": "stdio", "command": helper, "args": ["mcp"],
                              "agents": entry["agents"] ?? [], "local": true]
            library["mcp"] = servers
            return (.imported, try JSONSerialization.data(withJSONObject: library, options: [.prettyPrinted, .sortedKeys, .withoutEscapingSlashes]))
        }
        _ = try run(["library", "sync"])
        return state
    }

    private struct ImportError: LocalizedError {
        let message: String
        init(_ message: String) { self.message = message }
        var errorDescription: String? { message }
    }
}
