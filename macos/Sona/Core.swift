import Darwin
import Foundation

/// Any JSON value, kept as the core sent it. A command's error arrives this
/// way: a plain string for most commands, an enum or object for the ones
/// with their own error type.
enum JSONValue: Codable, Equatable, Sendable {
    case null
    case bool(Bool)
    case number(Double)
    case wideInteger(Decimal)
    case string(String)
    case array([JSONValue])
    case object([String: JSONValue])

    init(from decoder: Decoder) throws {
        let single = try decoder.singleValueContainer()
        if single.decodeNil() {
            self = .null
        } else if let bool = try? single.decode(Bool.self) {
            self = .bool(bool)
        } else if let number = try? single.decode(Double.self) {
            if abs(number) >= 9_007_199_254_740_992, let exact = try? single.decode(Int64.self),
               Double(exactly: exact) == nil {
                self = .wideInteger(Decimal(exact))
            } else if number >= 9_007_199_254_740_992, let exact = try? single.decode(UInt64.self),
                      Double(exactly: exact) == nil {
                self = .wideInteger(Decimal(exact))
            } else {
                self = .number(number)
            }
        } else if let string = try? single.decode(String.self) {
            self = .string(string)
        } else if let array = try? single.decode([JSONValue].self) {
            self = .array(array)
        } else {
            self = .object(try single.decode([String: JSONValue].self))
        }
    }

    func encode(to encoder: Encoder) throws {
        var single = encoder.singleValueContainer()
        switch self {
        case .null: try single.encodeNil()
        case let .bool(bool): try single.encode(bool)
        case let .number(number): try single.encode(number)
        case let .wideInteger(integer): try single.encode(integer)
        case let .string(string): try single.encode(string)
        case let .array(array): try single.encode(array)
        case let .object(object): try single.encode(object)
        }
    }

    /// The string a reader can act on: the string itself, an enum's name,
    /// or the JSON text of anything else.
    var message: String {
        switch self {
        case let .string(string): string
        case .null: "the core gave no reason"
        default: (try? JSONEncoder().encode(self)).flatMap { String(data: $0, encoding: .utf8) } ?? "unreadable error"
        }
    }

    /// The value as one of the core's own error types.
    func decoded<T: Decodable>(as type: T.Type = T.self) -> T? {
        guard let data = try? JSONEncoder().encode(self) else { return nil }
        return try? Core.decoder.decode(type, from: data)
    }
}

/// Literals, so mixed params read as one dictionary:
/// `["id": 3, "title": "x", "tags": ["a"]] as [String: JSONValue]`.
extension JSONValue: ExpressibleByNilLiteral, ExpressibleByBooleanLiteral, ExpressibleByIntegerLiteral,
    ExpressibleByFloatLiteral, ExpressibleByStringLiteral, ExpressibleByArrayLiteral, ExpressibleByDictionaryLiteral {
    init(nilLiteral: ()) { self = .null }
    init(booleanLiteral value: Bool) { self = .bool(value) }
    init(integerLiteral value: Int) {
        self = Double(exactly: value).map(Self.number) ?? .wideInteger(Decimal(value))
    }
    init(floatLiteral value: Double) { self = .number(value) }
    init(stringLiteral value: String) { self = .string(value) }
    init(arrayLiteral elements: JSONValue...) { self = .array(elements) }
    init(dictionaryLiteral elements: (String, JSONValue)...) {
        self = .object(Dictionary(elements, uniquingKeysWith: { _, last in last }))
    }

    /// Any Encodable, as the value it serializes to. For a struct param.
    init<T: Encodable>(_ value: T) throws {
        self = try JSONDecoder().decode(JSONValue.self, from: JSONEncoder().encode(value))
    }
}

/// What went wrong between the shell and the core.
enum CoreError: Error, LocalizedError {
    /// The core binary is neither bundled nor named by `SONA_CORE`.
    case missingBinary
    /// The socket never accepted within the launch window.
    case unreachable(String)
    /// The core answered the request with an error: the command's own error
    /// value, or the bridge's reason for refusing the request.
    case remote(JSONValue)
    /// The socket closed before the reply arrived.
    case closed

    var errorDescription: String? {
        switch self {
        case .missingBinary: "The Sona core is not installed with this app."
        case let .unreachable(reason): "The Sona core did not start: \(reason)"
        case let .remote(value): value.message
        case .closed: "The Sona core stopped."
        }
    }

    /// The remote error as one of the core's own types, when it is one.
    func remote<T: Decodable>(as type: T.Type = T.self) -> T? {
        if case let .remote(value) = self { value.decoded(as: type) } else { nil }
    }
}

protocol SettingsProjection: Decodable {
    static var settingsKeys: Set<String> { get }
}

extension SettingsProjection {
    static func wireKeys<Key: CodingKey & CaseIterable>(_ keys: Key.Type) -> Set<String> {
        Set(keys.allCases.map { key in
            key.stringValue.reduce(into: "") { wire, character in
                if character.isUppercase { wire += "_" + character.lowercased() }
                else { wire.append(character) }
            }
        })
    }
}

/// The Rust core: one child process, one Unix socket, one JSON object per line.
///
/// A request is `{"id", "method", "params"}` and its reply repeats the `id`
/// with `result` or `error`. An event arrives without an `id`, as
/// `{"event", "payload"}`. Replies resolve the continuation waiting on that
/// id; events go to the observers of that name, on the main actor, in the
/// order the core sent them.
final class Core: @unchecked Sendable {
    /// The first look at a frame. `error` is present, possibly as `null`,
    /// exactly when the request failed: a command whose error type is `()`
    /// fails with `null`.
    struct Head: Decodable {
        let id: UInt64?
        let event: String?
        let error: JSONValue?

        private enum Key: String, CodingKey { case id, event, error }

        init(id: UInt64?, event: String?, error: JSONValue?) {
            self.id = id
            self.event = event
            self.error = error
        }

        init(from decoder: Decoder) throws {
            let container = try decoder.container(keyedBy: Key.self)
            id = try container.decodeIfPresent(UInt64.self, forKey: .id)
            event = try container.decodeIfPresent(String.self, forKey: .event)
            // Not a ternary: `JSONValue` is expressible by a nil literal, so a
            // bare `nil` branch would read as `.null` and mark every reply failed.
            if container.contains(.error) {
                error = try container.decodeIfPresent(JSONValue.self, forKey: .error) ?? .null
            } else {
                error = nil
            }
        }
    }

    /// How far into a frame `head` looks for its kind.
    private static let headWindow = 128
    private static let replyStart = "{\"id\":"
    private static let eventStart = "{\"event\":\""

    /// The head of a frame. A reply's result and an event's payload, which
    /// may run to megabytes, are left for the one reader that decodes them:
    /// the core writes `id` or `event` as the first key (native_bridge/mod.rs),
    /// so the kind is read from the first bytes. A failure, and a frame in
    /// any other shape, is parsed whole.
    static func head(of line: Data) -> Head? {
        prefixHead(line) ?? (try? JSONDecoder().decode(Head.self, from: line))
    }

    private static func prefixHead(_ line: Data) -> Head? {
        let start = String(decoding: line.prefix(headWindow), as: UTF8.self)
        if start.hasPrefix(replyStart) {
            let rest = start.dropFirst(replyStart.count)
            let digits = rest.prefix { ("0"..."9").contains($0) }
            guard let id = UInt64(digits), rest.dropFirst(digits.count).hasPrefix(",\"result\":") else {
                return nil
            }
            return Head(id: id, event: nil, error: nil)
        }
        if start.hasPrefix(eventStart) {
            let rest = start.dropFirst(eventStart.count)
            let name = rest.prefix { $0 != "\"" && $0 != "\\" }
            guard !name.isEmpty, rest.dropFirst(name.count).hasPrefix("\",\"payload\":") else {
                return nil
            }
            return Head(id: nil, event: String(name), error: nil)
        }
        return nil
    }

    private struct Envelope<T: Decodable>: Decodable {
        let result: T
    }

    private struct EventFrame<P: Decodable>: Decodable {
        let payload: P
    }

    private struct Request<P: Encodable>: Encodable {
        let id: UInt64
        let method: String
        let params: P?
    }

    private struct NoParams: Encodable {}

    private struct SettingsFrame: Decodable {
        var revision: UInt64
        var values: [String: JSONValue]
    }

    private struct Pending {
        let continuation: CheckedContinuation<Data, Error>
        let startsSettingsFeed: Bool
    }

    private struct SettingsObserver: Sendable {
        let keys: Set<String>
        let handler: @MainActor @Sendable (Set<String>) -> Void
    }

    private static let launchWindow: TimeInterval = 30
    private static let retryPause: UInt32 = 200_000
    private static let exitWindow: TimeInterval = 3
    private static let exitPoll: UInt32 = 20_000
    /// The Rust structs use snake_case; the Swift mirrors use camelCase.
    static let decoder: JSONDecoder = {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        return decoder
    }()

    /// The child of the latest `start`. A `Process` runs once, so a restart
    /// builds a new one. Read and replaced on the main actor only.
    private var process = Process()
    private let socketPath: String
    private let lock = NSLock()
    /// Held for the whole of one frame's write, and never with `lock`: a write
    /// blocks while the core is not draining its socket, and the reader must
    /// still take `lock` to deliver the replies that let the core drain it.
    private let writeLock = NSLock()
    private var socket: Int32 = -1
    private var pending: [UInt64: Pending] = [:]
    private var nextID: UInt64 = 0
    private var observers: [String: [@MainActor @Sendable (Data) -> Void]] = [:]
    private var settingsFrame: SettingsFrame?
    private var receivedSettings = false
    private var settingsObservers: [SettingsObserver] = []
    private var closed: (@MainActor @Sendable () -> Void)?

    init() {
        socketPath = NSTemporaryDirectory() + "sona-core-\(getpid()).sock"
    }

    /// Registers interest in one event. The handler gets the whole frame,
    /// which `payload` decodes. Observers of a name run in registration
    /// order; an observer is for the life of the app.
    func observe(_ name: String, _ handler: @escaping @MainActor @Sendable (Data) -> Void) {
        lock.withLock { observers[name, default: []].append(handler) }
    }

    func observeSettings<T: SettingsProjection>(
        _ type: T.Type, _ handler: @escaping @MainActor @Sendable (Set<String>) -> Void
    ) {
        observeSettings(T.settingsKeys, handler)
    }

    func observeSettings(
        _ keys: Set<String>, _ handler: @escaping @MainActor @Sendable (Set<String>) -> Void
    ) {
        lock.withLock { settingsObservers.append(SettingsObserver(keys: keys, handler: handler)) }
    }

    /// Every window projects the same cached document. A paused or unopened
    /// pane can read it on demand without sending another request.
    func settings<T: SettingsProjection>(_ type: T.Type = T.self) throws -> T {
        let values = try lock.withLock {
            guard let frame = settingsFrame else { throw CoreError.closed }
            return Dictionary(uniqueKeysWithValues: T.settingsKeys.compactMap { key in
                frame.values[key].map { (key, $0) }
            })
        }
        return try Self.decoder.decode(type, from: JSONEncoder().encode(values))
    }

    /// Registers what runs when the socket closes under the shell: once per
    /// close, on the main actor, after every pending request has failed. A
    /// close the shell asked for through `shutdown` is not announced.
    func onClose(_ handler: @escaping @MainActor @Sendable () -> Void) {
        lock.withLock { closed = handler }
    }

    /// Spawns the core and connects to it. The socket is bound only once every
    /// manager is ready, so the connect loop is the readiness check. Called
    /// again after the socket closed: the previous child is given its exit
    /// window first, so the new one is the only core that binds the path.
    func start() async throws {
        let binary = try Self.binary().withUnsafeFileSystemRepresentation { path in
            guard let path, let resolved = realpath(path, nil) else {
                throw CoreError.missingBinary
            }
            defer { free(resolved) }
            return String(cString: resolved)
        }
        let previous = process
        let process = Process()
        // Process.run rewrites canonical /private paths; env exec preserves them.
        process.executableURL = URL(fileURLWithPath: "/usr/bin/env")
        process.currentDirectoryURL = URL(fileURLWithPath: binary).deletingLastPathComponent()
        process.arguments = [binary, "--native-socket", socketPath, "--no-tray", "--start-hidden"]
        self.process = process
        let socket = try await Task.detached(priority: .userInitiated) { [socketPath] in
            Self.end(previous)
            unlink(Self.waitingPath(socketPath))
            try process.run()
            return try Self.connect(to: socketPath, while: process)
        }.value
        lock.withLock { self.socket = socket }
        let reader = Thread { [self] in read(socket) }
        reader.name = "sona-core-reader"
        reader.start()
        do {
            _ = try await exchange("get_settings_snapshot", NoParams?.none, startsSettingsFeed: true)
        } catch {
            closeSettingsFeed()
            throw error
        }
    }

    /// Asks the core to exit and gives it a moment to do so; a core that
    /// does not answer is killed. The close this causes is the shell's own,
    /// so it is not announced. The socket file is the shell's to remove:
    /// the core never unlinks it.
    func shutdown() {
        let socket = lock.withLock { () -> Int32 in
            closed = nil
            return self.socket
        }
        if socket >= 0 {
            _ = send("{\"id\":0,\"method\":\"shutdown\"}\n", to: socket)
        }
        Self.end(process)
        unlink(socketPath)
        unlink(Self.waitingPath(socketPath))
    }

    /// The core creates this file while startup waits on the person, who may
    /// take any time to answer the move offer, and removes it when done.
    private static func waitingPath(_ socketPath: String) -> String {
        socketPath + ".waiting"
    }

    /// Waits out the exit window for a core that was asked to stop, or has
    /// already closed its socket, then kills what is still running.
    /// `Process.waitUntilExit` would spin a nested run loop inside the app's
    /// own termination, so this polls instead.
    private static func end(_ process: Process) {
        let deadline = Date().addingTimeInterval(exitWindow)
        while process.isRunning, Date() < deadline {
            usleep(exitPoll)
        }
        if process.isRunning {
            process.terminate()
        }
    }

    func request(_ method: String) async throws {
        _ = try await exchange(method, NoParams?.none)
    }

    func request<P: Encodable & Sendable>(_ method: String, _ params: P) async throws {
        _ = try await exchange(method, params)
    }

    func request<T: Decodable>(_ method: String) async throws -> T {
        try decode(try await exchange(method, NoParams?.none))
    }

    func request<T: Decodable, P: Encodable & Sendable>(_ method: String, _ params: P) async throws -> T {
        try decode(try await exchange(method, params))
    }

    /// Decodes an event's payload. The line is the frame `onEvent` received.
    static func payload<P: Decodable>(_ line: Data) throws -> P {
        try decoder.decode(EventFrame<P>.self, from: line).payload
    }

    /// The core ships as `Contents/Helpers/SonaCore.app`, a bundle with its own
    /// identifier so LaunchServices never treats it as a second copy of the shell.
    private static func binary() throws -> URL {
        let helper = Bundle.main.bundleURL
            .appending(path: "Contents/Helpers/SonaCore.app/Contents/MacOS/sona-core")
        if FileManager.default.isExecutableFile(atPath: helper.path) {
            return helper
        }
        if let override = ProcessInfo.processInfo.environment["SONA_CORE"], !override.isEmpty {
            return URL(fileURLWithPath: override)
        }
        throw CoreError.missingBinary
    }

    /// Connects, retrying until the core binds the socket, exits, or the
    /// launch window closes. The window starts over while the core says
    /// startup is waiting on the person. Runs off the main thread.
    private static func connect(to path: String, while process: Process) throws -> Int32 {
        var deadline = Date().addingTimeInterval(launchWindow)
        var address = sockaddr_un()
        address.sun_family = sa_family_t(AF_UNIX)
        let capacity = MemoryLayout.size(ofValue: address.sun_path)
        guard path.utf8.count < capacity else {
            throw CoreError.unreachable("socket path is too long: \(path)")
        }
        withUnsafeMutablePointer(to: &address.sun_path) { sunPath in
            sunPath.withMemoryRebound(to: CChar.self, capacity: capacity) { buffer in
                _ = strlcpy(buffer, path, capacity)
            }
        }
        let length = socklen_t(MemoryLayout<sockaddr_un>.size)
        while true {
            let fd = Darwin.socket(AF_UNIX, SOCK_STREAM, 0)
            guard fd >= 0 else {
                throw CoreError.unreachable(String(cString: strerror(errno)))
            }
            // A write after the core died must fail with EPIPE, not end the
            // shell with SIGPIPE.
            var noSigpipe: Int32 = 1
            setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &noSigpipe, socklen_t(MemoryLayout<Int32>.size))
            let connected = withUnsafePointer(to: &address) { pointer in
                pointer.withMemoryRebound(to: sockaddr.self, capacity: 1) { generic in
                    Darwin.connect(fd, generic, length)
                }
            }
            if connected == 0 {
                return fd
            }
            let failure = String(cString: strerror(errno))
            close(fd)
            if !process.isRunning {
                throw CoreError.unreachable("the core exited with status \(process.terminationStatus)")
            }
            if FileManager.default.fileExists(atPath: waitingPath(path)) {
                deadline = Date().addingTimeInterval(launchWindow)
            } else if Date() > deadline {
                throw CoreError.unreachable(failure)
            }
            usleep(retryPause)
        }
    }

    private func exchange<P: Encodable>(
        _ method: String, _ params: P?, startsSettingsFeed: Bool = false
    ) async throws -> Data {
        let (id, socket) = lock.withLock { () -> (UInt64, Int32) in
            nextID += 1
            return (nextID, self.socket)
        }
        guard socket >= 0 else { throw CoreError.closed }
        var frame = try JSONEncoder().encode(Request(id: id, method: method, params: params))
        frame.append(UInt8(ascii: "\n"))
        return try await withCheckedThrowingContinuation { continuation in
            lock.withLock { pending[id] = Pending(continuation: continuation, startsSettingsFeed: startsSettingsFeed) }
            if !send(frame, to: socket) {
                let waiting = lock.withLock { pending.removeValue(forKey: id) }
                waiting?.continuation.resume(throwing: CoreError.closed)
            }
        }
    }

    private func decode<T: Decodable>(_ line: Data) throws -> T {
        try Self.decoder.decode(Envelope<T>.self, from: line).result
    }

    private func send(_ text: String, to socket: Int32) -> Bool {
        send(Data(text.utf8), to: socket)
    }

    /// One writer at a time, so a reply never lands inside another frame.
    private func send(_ frame: Data, to socket: Int32) -> Bool {
        writeLock.withLock {
            frame.withUnsafeBytes { bytes -> Bool in
                var offset = 0
                while offset < bytes.count {
                    let written = Darwin.write(socket, bytes.baseAddress! + offset, bytes.count - offset)
                    if written < 0, errno == EINTR {
                        continue
                    }
                    if written <= 0 {
                        return false
                    }
                    offset += written
                }
                return true
            }
        }
    }

    /// The reader thread: whole lines out of the socket, each one a frame.
    /// Only bytes that arrived since the last read are searched for the end
    /// of a line, so a frame of many megabytes is scanned once, not once per
    /// read.
    private func read(_ socket: Int32) {
        var buffer = [UInt8](repeating: 0, count: 64 * 1024)
        var carried = Data()
        while true {
            let count = Darwin.read(socket, &buffer, buffer.count)
            if count < 0, errno == EINTR {
                continue
            }
            if count <= 0 {
                break
            }
            let searched = carried.count
            carried.append(contentsOf: buffer[0..<count])
            var lineStart = carried.startIndex
            var from = carried.startIndex + searched
            while let newline = carried[from...].firstIndex(of: UInt8(ascii: "\n")) {
                dispatch(carried.subdata(in: lineStart..<newline))
                lineStart = newline + 1
                from = lineStart
            }
            if lineStart > carried.startIndex {
                carried.removeSubrange(carried.startIndex..<lineStart)
            }
        }
        let (waiting, closed) = lock.withLock { () -> ([CheckedContinuation<Data, Error>], (@MainActor @Sendable () -> Void)?) in
            self.socket = -1
            settingsFrame = nil
            let all = pending.values.map(\.continuation)
            pending.removeAll()
            return (all, self.closed)
        }
        for continuation in waiting {
            continuation.resume(throwing: CoreError.closed)
        }
        // Under the write lock, so a frame being written finishes on this socket before
        // its number can be reused by the next connection.
        writeLock.withLock { _ = close(socket) }
        if let closed {
            DispatchQueue.main.async {
                MainActor.assumeIsolated { closed() }
            }
        }
    }

    private func dispatch(_ line: Data) {
        guard let head = Self.head(of: line) else {
            return
        }
        if head.event == "settings-delta" {
            applySettingsDelta(line)
            return
        }
        if let event = head.event {
            let handlers = lock.withLock { observers[event] ?? [] }
            if !handlers.isEmpty {
                // The main queue is FIFO, which keeps stream text in order;
                // a Task per frame would not promise that.
                DispatchQueue.main.async {
                    MainActor.assumeIsolated {
                        for handler in handlers {
                            handler(line)
                        }
                    }
                }
            }
            return
        }
        guard let id = head.id, let request = lock.withLock({ pending.removeValue(forKey: id) }) else {
            return
        }
        if let error = head.error {
            request.continuation.resume(throwing: CoreError.remote(error))
        } else {
            do {
                if request.startsSettingsFeed { try applySettingsSnapshot(line) }
                request.continuation.resume(returning: line)
            } catch {
                request.continuation.resume(throwing: error)
            }
        }
    }

    // The reader installs settings before it handles the next frame. In
    // particular, a command reply or error cannot race ahead of its delta.
    private func applySettingsSnapshot(_ line: Data) throws {
        let frame = try JSONDecoder().decode(Envelope<SettingsFrame>.self, from: line).result
        let observers = lock.withLock {
            settingsFrame = frame
            defer { receivedSettings = true }
            return receivedSettings ? settingsObservers : []
        }
        notifySettings(observers, keys: Set(frame.values.keys))
    }

    private func applySettingsDelta(_ line: Data) {
        guard let delta = try? JSONDecoder().decode(EventFrame<SettingsFrame>.self, from: line).payload else {
            closeSettingsFeed()
            return
        }
        let keys = Set(delta.values.keys)
        let observers = lock.withLock { () -> [SettingsObserver]? in
            guard var current = settingsFrame, delta.revision == current.revision + 1 else {
                return nil
            }
            // Move the dictionary out so Swift can mutate its backing store
            // in place rather than copying the whole snapshot for one key.
            settingsFrame = nil
            current.values.merge(delta.values) { _, new in new }
            current.revision = delta.revision
            settingsFrame = current
            return settingsObservers.filter { !$0.keys.isDisjoint(with: keys) }
        }
        guard let observers else {
            closeSettingsFeed()
            return
        }
        notifySettings(observers, keys: keys)
    }

    private func notifySettings(_ observers: [SettingsObserver], keys: Set<String>) {
        guard !observers.isEmpty else { return }
        DispatchQueue.main.async {
            MainActor.assumeIsolated {
                for observer in observers { observer.handler(keys) }
            }
        }
    }

    private func closeSettingsFeed() {
        lock.withLock {
            settingsFrame = nil
            if socket >= 0 { _ = Darwin.shutdown(socket, SHUT_RDWR) }
        }
    }
}
