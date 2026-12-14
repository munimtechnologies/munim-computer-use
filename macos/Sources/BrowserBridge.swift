import AppKit
import Foundation
import Darwin

/// Whether a Chromium browser runs for this user. With none there is no
/// extension to connect, so a missing native host means "open Chrome", not a
/// broken bridge (#118).
func chromiumRunning() -> Bool {
    let browsers: Set<String> = [
        "com.google.Chrome", "com.google.Chrome.beta", "com.google.Chrome.dev", "com.google.Chrome.canary",
        "org.chromium.Chromium", "com.microsoft.edgemac", "com.brave.Browser",
    ]
    return NSWorkspace.shared.runningApplications.contains { browsers.contains($0.bundleIdentifier ?? "") }
}

// Bridge between the MCP server and the Chrome extension.
//
// Chrome owns the lifetime of a native messaging host: it spawns the host
// process when the extension connects and speaks 4-byte-length-prefixed JSON
// over that process's stdio. The MCP server is a different process with its own
// lifetime, so the two are joined by a Unix socket:
//
//     Chrome  ──stdio(length-prefixed)──▶  `munim-computer-use native-host`
//                                              │ unix socket
//                                              ▼
//                                        MCP server (this process)
//
// The first server owns the extension connection; later servers share it over
// RPC, with independent client and task identities.

let bridgeSocketPath: String = {
    let identity = Identity.current
    // An explicit socket path (embedders) is used as given.
    if let explicit = identity.explicitBridgeSocket { return explicit }
    // Prefer the support directory; never fall back to world-writable /tmp
    // (another local user could claim that path).
    let dir = identity.supportDirectory
    do {
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
    } catch {
        // Unusable Application Support — bind under the user-private temp dir.
        return identity.fallbackBridgeSocketPath
    }
    let candidate = dir.appendingPathComponent("bridge.sock").path
    // sockaddr_un.sun_path is ~104 bytes; fall back to a short private path when
    // Application Support is nested too deep for bind()/connect() to succeed.
    if candidate.utf8.count > 100 {
        return identity.fallbackBridgeSocketPath
    }
    return candidate
}()

/// Secondary MCP processes (Cursor, extra dev servers) forward browser commands
/// here when another instance already owns `bridge.sock` for Chrome native
/// messaging.
let bridgeRpcSocketPath: String = bridgeSocketPath + ".rpc"

/// Stable id for this MCP process. The Chrome extension keys tab ownership by
/// client so one process's exit cleanup cannot close another agent's tabs.
let mcpBrowserClientId: String = UUID().uuidString

/// Reply from the extension. A custom type rather than `Result` because the
/// failure carries a human-readable message, not an `Error`.
enum BridgeOutcome {
    case success([String: Any])
    case failure(String)
}

/// The links a browser call crosses: a peer MCP server ─rpc─▶ the bridge owner
/// ─socket─▶ Chrome's native host ─stdio─▶ the extension. Each case names the
/// one that failed, so the error can say what to do about it (#28).
enum BridgeLink {
    /// This server owns the bridge, but no native host is connected to it.
    case noHost
    /// The native host disconnected (or could not be written to) mid-call.
    case hostDropped
    /// This server is a peer and its connection to the owner closed.
    case ownerGone
    /// This server is a peer and the owner could not reach Chrome: the owner's
    /// own account, with its pid and version when it is new enough to send them.
    case owner(kind: String, pid: Int?, version: String?, detail: String)

    /// Wire name, sent to peers along with an owner's link errors.
    var kind: String {
        switch self {
        case .noHost: return "no_host"
        case .hostDropped: return "host_dropped"
        case .ownerGone: return "owner_gone"
        case .owner(let kind, _, _, _): return kind
        }
    }
}

/// A reply that keeps link failures apart from the extension's own errors.
enum BridgeReply {
    case success([String: Any])
    case failure(String)
    case link(BridgeLink)
}

// MARK: - Length-prefixed framing (Chrome side)

enum NativeMessaging {
    /// Chrome native messaging rejects messages larger than 1 MiB.
    static let maxPayloadBytes = 1_048_576

    /// Read exactly `count` bytes, treating an empty read as EOF and a short
    /// non-empty read as a fragment to keep accumulating.
    private static func readExact(_ handle: FileHandle, count: Int) -> Data? {
        var data = Data()
        data.reserveCapacity(count)
        while data.count < count {
            let needed = count - data.count
            guard let chunk = try? handle.read(upToCount: needed) else { return nil }
            if chunk.isEmpty {
                return nil
            }
            data.append(chunk)
        }
        return data
    }

    /// Read one message: 4-byte little-endian length, then that many UTF-8 bytes.
    static func read(_ handle: FileHandle) -> Data? {
        guard let header = readExact(handle, count: 4) else { return nil }
        var lengthLE: UInt32 = 0
        _ = withUnsafeMutableBytes(of: &lengthLE) { dest in
            header.copyBytes(to: dest, count: 4)
        }
        let length = UInt32(littleEndian: lengthLE)
        guard length > 0, length < 64 * 1024 * 1024 else { return nil }
        return readExact(handle, count: Int(length))
    }

    static func write(_ handle: FileHandle, _ payload: Data) {
        guard payload.count <= maxPayloadBytes else {
            fputs(
                "munim-computer-use: native messaging payload exceeds \(maxPayloadBytes) bytes\n",
                stderr
            )
            return
        }
        var lengthLE = UInt32(payload.count).littleEndian
        var framed = Data()
        withUnsafeBytes(of: &lengthLE) { framed.append(contentsOf: $0) }
        framed.append(payload)
        try? handle.write(contentsOf: framed)
    }
}

/// Write every byte, retrying EINTR and failing on other errors / short EOF.
/// Fully blocking — safe for `NativeHost`, which shares this socket with a
/// concurrent reader that must not see `O_NONBLOCK` / `EAGAIN`.
func writeAll(_ fd: Int32, _ data: Data) -> Bool {
    data.withUnsafeBytes { rawBuffer -> Bool in
        guard var ptr = rawBuffer.bindMemory(to: UInt8.self).baseAddress else {
            return data.isEmpty
        }
        var remaining = data.count
        while remaining > 0 {
            let n = Darwin.write(fd, ptr, remaining)
            if n < 0 {
                if errno == EINTR { continue }
                return false
            }
            if n == 0 { return false }
            ptr += n
            remaining -= n
        }
        return true
    }
}

/// Deadline-bounded write for MCP `call` that must not hang forever.
///
/// Uses `send(..., MSG_DONTWAIT)` so the socket's blocking mode is unchanged for
/// the concurrent NativeHost reader. Retries on `EINTR` / `EAGAIN` via `poll`.
func writeAll(_ fd: Int32, _ data: Data, deadline: DispatchTime) -> Bool {
    data.withUnsafeBytes { rawBuffer -> Bool in
        guard var ptr = rawBuffer.bindMemory(to: UInt8.self).baseAddress else {
            return data.isEmpty
        }
        var remaining = data.count
        while remaining > 0 {
            if DispatchTime.now() >= deadline {
                return false
            }
            let n = Darwin.send(fd, ptr, remaining, Int32(MSG_DONTWAIT))
            if n < 0 {
                if errno == EINTR { continue }
                if errno == EAGAIN || errno == EWOULDBLOCK {
                    var pollFd = pollfd(fd: fd, events: Int16(POLLOUT), revents: 0)
                    let now = DispatchTime.now().uptimeNanoseconds
                    let end = deadline.uptimeNanoseconds
                    if end <= now { return false }
                    let waitMs = Int32(min((end - now) / 1_000_000, UInt64(Int32.max)))
                    let ready = poll(&pollFd, 1, waitMs)
                    if ready < 0 {
                        if errno == EINTR { continue }
                        return false
                    }
                    if ready == 0 { return false }
                    continue
                }
                return false
            }
            if n == 0 { return false }
            ptr += n
            remaining -= n
        }
        return true
    }
}

func enableNoSigPipe(_ fd: Int32) {
    var on: Int32 = 1
    _ = setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &on, socklen_t(MemoryLayout<Int32>.size))
}

/// Fill in a `sockaddr_un` for the bridge path.
func bridgeAddress() -> sockaddr_un {
    var addr = sockaddr_un()
    addr.sun_family = sa_family_t(AF_UNIX)
    _ = withUnsafeMutablePointer(to: &addr.sun_path) { pathPtr in
        bridgeSocketPath.withCString { src in
            strncpy(UnsafeMutableRawPointer(pathPtr).assumingMemoryBound(to: CChar.self), src, 103)
        }
    }
    return addr
}

/// Whether a server is already listening on the bridge socket.
///
/// The socket file outlives the process that made it, so its presence proves
/// nothing — only a successful connect distinguishes a live owner from a stale
/// file left behind by a crash.
enum BridgeSocketProbe {
    case live
    case stale
    case unknown
}

func probeBridgeSocket() -> BridgeSocketProbe {
    guard FileManager.default.fileExists(atPath: bridgeSocketPath) else { return .stale }
    let fd = socket(AF_UNIX, SOCK_STREAM, 0)
    guard fd >= 0 else { return .unknown }
    defer { close(fd) }
    var addr = bridgeAddress()
    let size = socklen_t(MemoryLayout<sockaddr_un>.size)
    let result = withUnsafePointer(to: &addr) {
        $0.withMemoryRebound(to: sockaddr.self, capacity: 1) { connect(fd, $0, size) }
    }
    if result == 0 { return .live }
    switch errno {
    case ENOENT, ECONNREFUSED:
        return .stale
    default:
        return .unknown
    }
}

func bridgeSocketIsLive() -> Bool {
    probeBridgeSocket() == .live
}

// MARK: - Host mode

/// `munim-computer-use native-host` — relays between Chrome's stdio and the socket.
/// Chrome launches this; it is not the MCP server.
enum NativeHost {
    static func run() -> Never {
        let input = FileHandle.standardInput
        let output = FileHandle.standardOutput

        let fd = socket(AF_UNIX, SOCK_STREAM, 0)
        guard fd >= 0 else { exit(1) }
        enableNoSigPipe(fd)
        var addr = bridgeAddress()
        let size = socklen_t(MemoryLayout<sockaddr_un>.size)
        let connected = withUnsafePointer(to: &addr) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) { connect(fd, $0, size) }
        }
        guard connected == 0 else { exit(1) }

        // Socket → Chrome. Server speaks newline-delimited JSON.
        spawnBlockingThread("native-host.socket-reader") {
            var buffer = Data()
            var chunk = [UInt8](repeating: 0, count: 65536)
            while true {
                let n = Darwin.read(fd, &chunk, chunk.count)
                if n <= 0 { exit(0) }
                buffer.append(contentsOf: chunk[0..<n])
                while let newline = buffer.firstIndex(of: 0x0A) {
                    let line = buffer[buffer.startIndex..<newline]
                    buffer = buffer[buffer.index(after: newline)...]
                    if !line.isEmpty { NativeMessaging.write(output, Data(line)) }
                }
            }
        }

        // Chrome → socket.
        while let message = NativeMessaging.read(input) {
            var line = message
            line.append(0x0A)
            if !writeAll(fd, line) { exit(0) }
        }
        exit(0)
    }
}

// MARK: - Server side

/// Pending connections the bridge sockets queue before accept(). Every MCP
/// process on the machine connects to the owner at launch, so 8 overflowed
/// when several agents started together and the rest were refused, and 64
/// still overflowed when a burst outran accept() on a busy machine (CI saw
/// peer 64 refused). The system maximum (kern.ipc.somaxconn, 128 by default)
/// is the most macOS will queue anyway.
let bridgeListenBacklog: Int32 = SOMAXCONN

/// Run a loop that blocks in read()/accept() for its whole life on its own
/// thread. On GCD's shared pool each idle peer pinned a worker thread, and
/// once the pool's limit (about 64) was reached the owner stopped serving
/// new peers — and could not even run its accept loop — until a peer left.
func spawnBlockingThread(_ name: String, _ body: @escaping () -> Void) {
    let thread = Thread(block: body)
    thread.name = name
    thread.stackSize = 512 * 1024
    thread.start()
}

/// Request/response channel to the extension, owned by the MCP server.
final class BrowserBridge {
    static let shared = BrowserBridge()

    private var listenFD: Int32 = -1
    private var rpcListenFD: Int32 = -1
    private var ownershipLockFD: Int32 = -1
    private var clientFD: Int32 = -1
    private var rpcClientFD: Int32 = -1
    private var connectionGeneration = 0
    private let lock = NSLock()
    private var nextID = 0
    private var rpcNextID = 0
    private var pending: [Int: (BridgeReply) -> Void] = [:]
    private var rpcPending: [Int: (BridgeReply) -> Void] = [:]
    /// Owner: when this process took the bridge, and its native host history,
    /// so a link error can say how long Chrome has been away (#28).
    private var ownedSince: Date?
    private var hostConnections = 0
    private var hostChangedAt: Date?
    /// Serializes newline-delimited JSON writes so concurrent `call`s cannot interleave.
    private let writeLock = NSLock()
    private let rpcWriteLock = NSLock()

    var isConnected: Bool {
        lock.lock(); defer { lock.unlock() }
        return clientFD >= 0 || rpcClientFD >= 0
    }

    private var ownershipLockPath: String { bridgeSocketPath + ".lock" }

    private func rpcAddress() -> sockaddr_un {
        var addr = sockaddr_un()
        addr.sun_family = sa_family_t(AF_UNIX)
        _ = withUnsafeMutablePointer(to: &addr.sun_path) { pathPtr in
            bridgeRpcSocketPath.withCString { src in
                strncpy(UnsafeMutableRawPointer(pathPtr).assumingMemoryBound(to: CChar.self), src, 103)
            }
        }
        return addr
    }

    /// True when this process neither owns the bridge nor has a live RPC link to
    /// an owner — i.e. an earlier owner exited and nobody has taken over yet.
    private var isOrphaned: Bool {
        lock.lock(); defer { lock.unlock() }
        return listenFD < 0 && rpcClientFD < 0
    }

    /// Re-run the owner election when the previous owner has gone away. Without
    /// this a secondary process stayed an orphan forever: its RPC link dropped
    /// when the owner exited, nobody bound `bridge.sock` again, and Chrome's
    /// native host could not connect — every browser tool reported the
    /// extension as disconnected until the whole server was restarted.
    func reconnectIfOrphaned() {
        guard isOrphaned else { return }
        start()
    }

    /// Bind the Chrome bridge when this process is first, otherwise attach to
    /// the owner as an RPC client so Cursor and MT Code can share one extension.
    func start() {
        let lockFd = open(ownershipLockPath, O_CREAT | O_RDWR, 0o600)
        guard lockFd >= 0 else { return }
        if flock(lockFd, LOCK_EX | LOCK_NB) != 0 {
            close(lockFd)
            startRpcClient()
            return
        }

        switch probeBridgeSocket() {
        case .live:
            flock(lockFd, LOCK_UN)
            close(lockFd)
            startRpcClient()
            return
        case .unknown:
            flock(lockFd, LOCK_UN)
            close(lockFd)
            startRpcClient()
            return
        case .stale:
            unlink(bridgeSocketPath)
            unlink(bridgeRpcSocketPath)
        }
        let fd = socket(AF_UNIX, SOCK_STREAM, 0)
        guard fd >= 0 else {
            flock(lockFd, LOCK_UN)
            close(lockFd)
            return
        }
        var addr = bridgeAddress()
        let size = socklen_t(MemoryLayout<sockaddr_un>.size)
        let bound = withUnsafePointer(to: &addr) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) { bind(fd, $0, size) }
        }
        guard bound == 0, listen(fd, bridgeListenBacklog) == 0 else {
            close(fd)
            flock(lockFd, LOCK_UN)
            close(lockFd)
            return
        }
        listenFD = fd
        ownershipLockFD = lockFd
        lock.lock()
        ownedSince = Date()
        lock.unlock()
        startRpcListener()

        spawnBlockingThread("bridge.accept") { [weak self] in
            while true {
                let client = accept(fd, nil, nil)
                if client < 0 {
                    if errno == EINTR || errno == ECONNABORTED { continue }
                    return
                }
                enableNoSigPipe(client)
                // One thread per native-host connection, so a reconnecting
                // extension is accepted even while the old link drains.
                spawnBlockingThread("bridge.extension") { [weak self] in
                    self?.serve(client)
                }
            }
        }
    }

    private func startRpcListener() {
        unlink(bridgeRpcSocketPath)
        let fd = socket(AF_UNIX, SOCK_STREAM, 0)
        guard fd >= 0 else { return }
        var addr = rpcAddress()
        let size = socklen_t(MemoryLayout<sockaddr_un>.size)
        let bound = withUnsafePointer(to: &addr) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) { bind(fd, $0, size) }
        }
        guard bound == 0, listen(fd, bridgeListenBacklog) == 0 else {
            close(fd)
            return
        }
        rpcListenFD = fd
        spawnBlockingThread("bridge.rpc-accept") { [weak self] in
            while true {
                let peer = accept(fd, nil, nil)
                if peer < 0 {
                    if errno == EINTR || errno == ECONNABORTED { continue }
                    return
                }
                enableNoSigPipe(peer)
                // A peer stays connected for its entire MCP lifetime. Serving
                // it on the accept loop strands every subsequent MCP process.
                spawnBlockingThread("bridge.rpc-peer") { [weak self] in
                    self?.serveRpc(peer)
                }
            }
        }
    }

    private func startRpcClient() {
        let fd = socket(AF_UNIX, SOCK_STREAM, 0)
        guard fd >= 0 else { return }
        enableNoSigPipe(fd)
        var addr = rpcAddress()
        let size = socklen_t(MemoryLayout<sockaddr_un>.size)
        let connected = withUnsafePointer(to: &addr) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) { connect(fd, $0, size) }
        }
        guard connected == 0 else {
            close(fd)
            return
        }
        lock.lock()
        rpcClientFD = fd
        lock.unlock()
        spawnBlockingThread("bridge.rpc-client") { [weak self] in
            self?.readRpcResponses(fd)
        }
    }

    private func readRpcResponses(_ fd: Int32) {
        var buffer = Data()
        var chunk = [UInt8](repeating: 0, count: 65536)
        while true {
            let n = Darwin.read(fd, &chunk, chunk.count)
            if n <= 0 { break }
            buffer.append(contentsOf: chunk[0..<n])
            while let newline = buffer.firstIndex(of: 0x0A) {
                let line = Data(buffer[buffer.startIndex..<newline])
                buffer = buffer[buffer.index(after: newline)...]
                handleRpcResponse(line)
            }
        }
        lock.lock()
        if rpcClientFD == fd { rpcClientFD = -1 }
        let stranded = rpcPending
        rpcPending.removeAll()
        lock.unlock()
        for (_, resume) in stranded {
            resume(.link(.ownerGone))
        }
        close(fd)
        // The owner went away. Give any other survivor a moment to bind, then
        // take over ourselves if nobody did (the lock + probe in start() make
        // the election safe to repeat).
        DispatchQueue.global(qos: .utility).asyncAfter(deadline: .now() + 1.0) { [weak self] in
            self?.reconnectIfOrphaned()
        }
    }

    private func handleRpcResponse(_ line: Data) {
        guard let object = try? JSONSerialization.jsonObject(with: line) as? [String: Any],
              let id = object["id"] as? Int else { return }
        lock.lock()
        let resume = rpcPending.removeValue(forKey: id)
        lock.unlock()
        guard let resume else { return }
        if object["ok"] as? Bool == true {
            resume(.success(object["result"] as? [String: Any] ?? [:]))
            return
        }
        let message = (object["error"] as? String) ?? "the browser bridge reported an error"
        if let link = object["link"] as? [String: Any] {
            resume(.link(.owner(kind: (link["kind"] as? String) ?? "unknown", pid: link["pid"] as? Int,
                                version: link["version"] as? String, detail: message)))
        } else if message == "the browser extension disconnected"
                    || message == "the MT Desktop MCP Chrome extension is not connected" {
            // What owners before 0.7.2 said for a lost or missing host.
            resume(.link(.owner(kind: "unknown", pid: nil, version: nil, detail: message)))
        } else {
            resume(.failure(message))
        }
    }

    private func serveRpc(_ fd: Int32) {
        var buffer = Data()
        var chunk = [UInt8](repeating: 0, count: 65536)
        /// Client ids observed on this peer — released when the peer disconnects
        /// so only that MCP process's tabs close.
        var peerClientIds = Set<String>()
        while true {
            let n = Darwin.read(fd, &chunk, chunk.count)
            if n <= 0 { break }
            buffer.append(contentsOf: chunk[0..<n])
            while let newline = buffer.firstIndex(of: 0x0A) {
                let line = Data(buffer[buffer.startIndex..<newline])
                buffer = buffer[buffer.index(after: newline)...]
                if line.isEmpty { continue }
                let response = handleRpcRequest(line, peerClientIds: &peerClientIds)
                var payload = response
                payload.append(0x0A)
                _ = writeAll(fd, payload)
            }
        }
        for clientId in peerClientIds {
            _ = performDirectCall("close_client_tabs", ["clientId": clientId], timeout: 2)
        }
        close(fd)
    }

    private func handleRpcRequest(_ line: Data, peerClientIds: inout Set<String>) -> Data {
        guard let object = try? JSONSerialization.jsonObject(with: line) as? [String: Any],
              let id = object["id"] as? Int,
              let command = object["command"] as? String else {
            return (try? JSONSerialization.data(withJSONObject: [
                "id": -1, "ok": false, "error": "invalid RPC request",
            ])) ?? Data()
        }
        var params = object["params"] as? [String: Any] ?? [:]
        if let clientId = params["clientId"] as? String, !clientId.isEmpty {
            peerClientIds.insert(clientId)
        } else {
            // Older peers omitted clientId — reuse one minted id for this
            // connection so disconnect cleanup still scopes correctly.
            let minted = peerClientIds.first(where: { $0.hasPrefix("rpc-") })
                ?? "rpc-\(UUID().uuidString)"
            params["clientId"] = minted
            peerClientIds.insert(minted)
        }
        // A peer says how long its call may take: a credential prompt waits
        // minutes for the user, not the 20 s of a click (#103).
        let outcome = performDirectCall(command, params, timeout: peerTimeout(object))
        switch outcome {
        case .success(let result):
            return (try? JSONSerialization.data(withJSONObject: [
                "id": id, "ok": true, "result": result,
            ])) ?? Data()
        case .failure(let message):
            return (try? JSONSerialization.data(withJSONObject: [
                "id": id, "ok": false, "error": message,
            ])) ?? Data()
        case .link(let link):
            // Say which link failed and who we are, so the peer can tell the
            // user which server to look at (#28).
            return (try? JSONSerialization.data(withJSONObject: [
                "id": id, "ok": false, "error": ownerDetail(link),
                "link": ["kind": link.kind, "pid": Int(getpid()), "version": serverVersion],
            ])) ?? Data()
        }
    }

    private func serve(_ fd: Int32) {
        lock.lock()
        clientFD = fd
        connectionGeneration += 1
        hostConnections += 1
        hostChangedAt = Date()
        lock.unlock()
        var buffer = Data()
        var chunk = [UInt8](repeating: 0, count: 65536)
        while true {
            let n = Darwin.read(fd, &chunk, chunk.count)
            if n <= 0 { break }
            buffer.append(contentsOf: chunk[0..<n])
            while let newline = buffer.firstIndex(of: 0x0A) {
                let line = Data(buffer[buffer.startIndex..<newline])
                buffer = buffer[buffer.index(after: newline)...]
                handle(line)
            }
        }
        lock.lock()
        // A newer accept may have replaced clientFD; only the active connection
        // may clear shared pending waiters.
        if clientFD == fd {
            clientFD = -1
            hostChangedAt = Date()
            let stranded = pending
            pending.removeAll()
            lock.unlock()
            for (_, resume) in stranded { resume(.link(.hostDropped)) }
        } else {
            lock.unlock()
        }
        close(fd)
    }

    private func handle(_ line: Data) {
        guard let object = try? JSONSerialization.jsonObject(with: line) as? [String: Any],
              let id = object["id"] as? Int else { return }
        lock.lock()
        let resume = pending.removeValue(forKey: id)
        lock.unlock()
        guard let resume else { return }
        if object["ok"] as? Bool == true {
            resume(.success(object["result"] as? [String: Any] ?? [:]))
        } else {
            resume(.failure((object["error"] as? String) ?? "the extension reported an error"))
        }
    }

    /// Send a command and wait for its reply.
    func call(_ command: String, _ params: [String: Any] = [:], timeout: TimeInterval = 20)
        -> BridgeOutcome
    {
        switch reply(command, params, timeout: timeout) {
        case .success(let result): return .success(result)
        case .failure(let message): return .failure(message)
        case .link(let link): return .failure(explain(command, [:], link))
        }
    }

    /// `call`, with a failed link kept apart so the caller can explain it.
    func reply(_ command: String, _ params: [String: Any] = [:], timeout: TimeInterval = 20)
        -> BridgeReply
    {
        var params = params
        if params["clientId"] == nil {
            params["clientId"] = mcpBrowserClientId
        }
        reconnectIfOrphaned()
        lock.lock()
        let rpcFd = rpcClientFD
        lock.unlock()
        if rpcFd >= 0 {
            return callViaRpc(rpcFd, command, params, timeout: timeout)
        }
        return performDirectCall(command, params, timeout: timeout)
    }

    /// What the owner knows about its native host connections.
    private func hostHistory() -> String {
        lock.lock(); defer { lock.unlock() }
        let since = ownedSince.map { ago($0) } ?? "?"
        guard hostConnections > 0, let changed = hostChangedAt else {
            return "none has connected since it took the bridge \(since) ago"
        }
        return "the last one disconnected \(ago(changed)) ago, after \(hostConnections) connection"
            + (hostConnections == 1 ? "" : "s") + " since it took the bridge \(since) ago"
    }

    /// An owner's account of a link error, sent to the peer whose call it was.
    private func ownerDetail(_ link: BridgeLink) -> String {
        switch link {
        case .noHost: return "Chrome's native host is not connected to it — \(hostHistory())"
        case .hostDropped: return "Chrome's native host disconnected from it while the call was waiting"
        case .ownerGone, .owner: return "\(link)"
        }
    }

    /// The tool error for a failed link: which link broke, who holds it, and
    /// what to do next. Worded as the Rust server words it.
    func explain(_ command: String, _ args: [String: Any], _ link: BridgeLink) -> String {
        let me = getpid()
        let reinstall = "if the MT Desktop MCP Chrome extension is installed and enabled, Chrome reconnects within "
            + "a minute on its own, and reloading it at chrome://extensions reconnects at once; if it is not "
            + "installed, run chrome-extension/install.sh"
        let meanwhile = "The desktop tools still work meanwhile: get_app_state on the browser window, then click"
        let retryOnce = "retry once in a few seconds (browser_list_tabs with the same session_id shows the link is "
            + "back). The interrupted action may or may not have happened: check with browser_snapshot before "
            + "repeating anything that is not safe to repeat"
        let closed = "no Chrome (or other Chromium browser) is running on this Mac, so no extension is there to "
            + "connect. Nothing is broken"
        let openChrome = "open Chrome, for example launch_app \"Google Chrome\". If it shows the \"Who's using "
            + "Chrome?\" profile chooser, choose the profile that has the extension (get_app_state on that window, "
            + "then click the profile): the extension connects within seconds of its profile opening, then retry. "
            + "Do not end processes or reload the extension for this"
        let chooser = "If Chrome shows only its \"Who's using Chrome?\" profile chooser, no profile is open yet, so "
            + "the extension is not running: choose the profile that has the extension (get_app_state on that "
            + "window, then click it) and retry before anything else"
        lock.lock()
        let owns = listenFD >= 0
        lock.unlock()
        let what: String
        let next: String
        switch link {
        // #118: Chrome closed is not a broken bridge.
        case .noHost where owns && !chromiumRunning():
            what = "this MCP server (pid \(me)) owns the browser bridge, but \(closed)"
            next = "\(openChrome). \(meanwhile)"
        case .owner(let kind, let pid, _, _) where (kind == "no_host" || kind == "unknown") && !chromiumRunning():
            let owner = pid.map { "pid \($0)" } ?? "another MCP server"
            what = "this MCP server (pid \(me)) reaches Chrome through the browser bridge owner (\(owner)), which has "
                + "no connection from Chrome because \(closed)"
            next = "\(openChrome). \(meanwhile)"
        case .noHost where owns:
            what = "this MCP server (pid \(me)) owns the browser bridge, but Chrome's native host is not connected "
                + "to it — \(hostHistory())"
            next = "\(chooser). Otherwise, \(reinstall). \(meanwhile)"
        case .noHost:
            what = "this MCP server (pid \(me)) has not joined the browser bridge yet: another MCP server is taking "
                + "it, or one from an older build holds it without sharing it"
            next = "retry in a few seconds. If it persists, reload the extension at chrome://extensions, or install "
                + "it with chrome-extension/install.sh. \(meanwhile)"
        case .hostDropped:
            what = "Chrome's native host disconnected from this MCP server (pid \(me)), which owns the browser "
                + "bridge, while the call was waiting (the extension was reloaded or updated, or Chrome stopped "
                + "the host)"
            next = "\(retryOnce). If it keeps failing, reload the extension at chrome://extensions"
        case .ownerGone:
            what = "this MCP server (pid \(me)) reaches Chrome through another MCP server that owned the browser "
                + "bridge, and that server exited"
            next = "this server takes over the bridge within a couple of seconds and the extension reconnects to "
                + "it within seconds more, so \(retryOnce)"
        case .owner(let kind, let pid, let version, let detail):
            let owner = pid.map { "pid \($0)" } ?? "another MCP server"
            let build = version.map { $0 == serverVersion ? "" : ", munim-computer-use \($0) while this server is \(serverVersion)" } ?? ""
            what = "this MCP server (pid \(me)) reaches Chrome through the browser bridge owner (\(owner)\(build)), "
                + "which reports: \(detail)"
            let stale = "the bridge owner has no connection from Chrome. \(chooser). If \(owner) is a stale MCP server, one from "
                + "another build, or one running in a sandbox Chrome cannot reach, ending it lets a working server "
                + "take over the bridge; otherwise reload the extension at chrome://extensions. \(meanwhile)"
            switch kind {
            case "no_host": next = stale
            // An owner too old to say which link failed.
            case "unknown": next = "retry once. If it fails the same way, \(stale)"
            default: next = "\(retryOnce). If it keeps failing, reload the extension at chrome://extensions"
            }
        }
        var message = "browser_\(command) could not reach Chrome: \(what)."
        if let session = args["session_id"] as? String {
            message += "\nsession_id \"\(session)\" is not the cause: a session only keeps its own tabs, and every "
                + "session of every MCP server on this computer shares the one extension connection."
        }
        return message + "\nnext: \(next)."
    }

    private func callViaRpc(
        _ fd: Int32, _ command: String, _ params: [String: Any], timeout: TimeInterval
    ) -> BridgeReply {
        let semaphore = DispatchSemaphore(value: 0)
        var outcome: BridgeReply = .failure("timed out")
        lock.lock()
        rpcNextID += 1
        let id = rpcNextID
        // The owner waits this long for the extension on our behalf; we wait a
        // little longer, so its error, which says what went wrong, reaches us.
        let payload: [String: Any] = [
            "id": id, "command": command, "params": params, "timeoutMs": Int(timeout * 1000),
        ]
        guard var data = try? JSONSerialization.data(withJSONObject: payload) else {
            lock.unlock()
            return .failure("could not encode the command")
        }
        data.append(0x0A)
        rpcPending[id] = { result in
            outcome = result
            semaphore.signal()
        }
        lock.unlock()

        let writeDeadline = DispatchTime.now() + timeout + 5
        rpcWriteLock.lock()
        lock.lock()
        let stillConnected = rpcClientFD == fd
        lock.unlock()
        guard stillConnected else {
            rpcWriteLock.unlock()
            lock.lock(); rpcPending.removeValue(forKey: id); lock.unlock()
            return .link(.ownerGone)
        }
        let wrote = writeAll(fd, data, deadline: writeDeadline)
        rpcWriteLock.unlock()
        if !wrote {
            lock.lock(); rpcPending.removeValue(forKey: id); lock.unlock()
            return .link(.ownerGone)
        }
        if semaphore.wait(timeout: writeDeadline) == .timedOut {
            lock.lock(); rpcPending.removeValue(forKey: id); lock.unlock()
            return .failure(browserTimeoutMessage(command, timeout))
        }
        return outcome
    }

    private func performDirectCall(
        _ command: String, _ params: [String: Any], timeout: TimeInterval = 20
    ) -> BridgeReply {
        var params = params
        if params["clientId"] == nil {
            params["clientId"] = mcpBrowserClientId
        }
        let semaphore = DispatchSemaphore(value: 0)
        var outcome: BridgeReply = .failure("timed out")

        lock.lock()
        guard clientFD >= 0 else {
            lock.unlock()
            return .link(.noHost)
        }
        nextID += 1
        let id = nextID
        let fd = clientFD
        let generation = connectionGeneration
        let payload: [String: Any] = ["id": id, "command": command, "params": params]
        guard var data = try? JSONSerialization.data(withJSONObject: payload) else {
            lock.unlock()
            return .failure("could not encode the command")
        }
        data.append(0x0A)
        pending[id] = { result in
            outcome = result
            semaphore.signal()
        }
        lock.unlock()

        let writeDeadline = DispatchTime.now() + timeout
        writeLock.lock()
        lock.lock()
        guard clientFD == fd && connectionGeneration == generation else {
            pending.removeValue(forKey: id)
            lock.unlock()
            writeLock.unlock()
            return .link(.hostDropped)
        }
        lock.unlock()
        let wrote = writeAll(fd, data, deadline: writeDeadline)
        writeLock.unlock()

        if !wrote {
            lock.lock()
            if clientFD == fd && connectionGeneration == generation {
                pending.removeValue(forKey: id)
                let stranded = pending
                pending.removeAll()
                clientFD = -1
                lock.unlock()
                _ = Darwin.shutdown(fd, SHUT_RDWR)
                for (_, resume) in stranded {
                    resume(.link(.hostDropped))
                }
            } else {
                pending.removeValue(forKey: id)
                lock.unlock()
            }
            return .link(.hostDropped)
        }

        if semaphore.wait(timeout: writeDeadline) == .timedOut {
            lock.lock(); pending.removeValue(forKey: id); lock.unlock()
            return .failure(browserTimeoutMessage(command, timeout))
        }
        return outcome
    }
}

/// The longest any browser call waits: a credential prompt at its cap, plus
/// the headroom `browserCallTimeout` adds, with room to spare.
let maxPeerTimeout: TimeInterval = 600 + 120

/// How long an owner waits for the extension on a peer's behalf: what the peer
/// asked for, within bounds. Older peers send nothing and get the plain
/// command time.
func peerTimeout(_ request: [String: Any]) -> TimeInterval {
    guard let ms = (request["timeoutMs"] as? NSNumber)?.doubleValue, ms.isFinite else { return 20 }
    return min(max(ms / 1000, 20), maxPeerTimeout)
}

/// A call the extension took but did not answer in time. The link to Chrome was
/// up when it was sent, so this is not a disconnect; say so, say what it means
/// for a prompt, and say what to do (#103).
func browserTimeoutMessage(_ command: String, _ waited: TimeInterval) -> String {
    var message = "browser_\(command) got no reply from Chrome's extension within \(Int(waited)) s. The link to "
        + "Chrome was up when the call was sent, so the extension, or the page it was working on, did not answer in time"
    if command == "request_credentials" {
        message += ". This is not the user's answer: a user who does not answer within timeout_seconds gets a reply "
            + "that says so. The prompt may have been shown and may still be open in Chrome, and if the user fills "
            + "it the fields are still filled, so check the page with browser_snapshot before asking again"
    }
    message += ".\nnext: calls with the same session_id run in order in the extension and wait behind this one, so "
        + "use another session_id for other work meanwhile. Retry once; browser_list_tabs shows whether the extension "
        + "answers at all. If browser calls keep timing out, reload the extension at chrome://extensions or "
        + "restart Chrome."
    return message
}

/// `12s`, `4m`, `3h`: precise enough to tell a fresh disconnect from a stale one.
private func ago(_ date: Date) -> String {
    let seconds = max(0, Int(Date().timeIntervalSince(date)))
    if seconds < 90 { return "\(seconds)s" }
    if seconds < 5400 { return "\(seconds / 60)m" }
    return "\(seconds / 3600)h"
}
