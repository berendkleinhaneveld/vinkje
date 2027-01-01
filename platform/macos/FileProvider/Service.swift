// The extension's line to the Vinkje service: one JSON object per line
// over the Unix socket in the app group container, as described in
// docs/protocol.md. The extension holds no sync logic of its own.

import Foundation

let appGroup = "group.io.github.berendkleinhaneveld.vinkje"

struct ServiceError: Error {
    let code: String
    let message: String
}

func groupContainer() -> URL {
    if let url = FileManager.default.containerURL(forSecurityApplicationGroupIdentifier: appGroup) {
        return url
    }
    // Outside the sandbox (the command line helper in a development build).
    return FileManager.default.homeDirectoryForCurrentUser.appendingPathComponent("Library/Group Containers/\(appGroup)")
}

enum Service {
    private static let queue = DispatchQueue(label: "vinkje.service", qos: .userInitiated, attributes: .concurrent)

    /// Calls the service off the caller's thread and hands the answer to
    /// `done`. Each call uses a connection of its own, which keeps the
    /// extension free of shared state.
    static func call(_ method: String, _ params: [String: Any], done: @escaping (Result<[String: Any], ServiceError>) -> Void) {
        queue.async { done(callNow(method, params)) }
    }

    static func callNow(_ method: String, _ params: [String: Any]) -> Result<[String: Any], ServiceError> {
        let unreachable = ServiceError(code: "unreachable", message: "The Vinkje service is not running.")
        let path = groupContainer().appendingPathComponent("v.sock").path
        let fd = socket(AF_UNIX, SOCK_STREAM, 0)
        guard fd >= 0 else { return .failure(unreachable) }
        defer { close(fd) }

        var address = sockaddr_un()
        address.sun_family = sa_family_t(AF_UNIX)
        let capacity = MemoryLayout.size(ofValue: address.sun_path)
        guard path.utf8.count < capacity else { return .failure(unreachable) }
        withUnsafeMutableBytes(of: &address.sun_path) { raw in
            raw.copyBytes(from: path.utf8)
        }
        let connected = withUnsafePointer(to: &address) { pointer in
            pointer.withMemoryRebound(to: sockaddr.self, capacity: 1) { connect(fd, $0, socklen_t(MemoryLayout<sockaddr_un>.size)) }
        }
        guard connected == 0 else { return .failure(unreachable) }

        let request: [String: Any] = ["id": 1, "method": method, "params": params]
        guard var line = try? JSONSerialization.data(withJSONObject: request) else {
            return .failure(ServiceError(code: "other", message: "The request could not be written."))
        }
        line.append(0x0A)
        let sent = line.withUnsafeBytes { raw -> Bool in
            var offset = 0
            while offset < raw.count {
                let n = write(fd, raw.baseAddress! + offset, raw.count - offset)
                if n <= 0 { return false }
                offset += n
            }
            return true
        }
        guard sent else { return .failure(unreachable) }

        // The answer is one line. Uploads and downloads can take long, so
        // there is no deadline here: the system cancels through Progress.
        var answer = Data()
        var chunk = [UInt8](repeating: 0, count: 65536)
        while true {
            let n = read(fd, &chunk, chunk.count)
            if n <= 0 { return .failure(unreachable) }
            if let end = chunk[0..<n].firstIndex(of: 0x0A) {
                answer.append(contentsOf: chunk[0..<end])
                break
            }
            answer.append(contentsOf: chunk[0..<n])
        }
        guard let object = try? JSONSerialization.jsonObject(with: answer) as? [String: Any] else {
            return .failure(ServiceError(code: "other", message: "The service's answer could not be read."))
        }
        if let error = object["error"] as? [String: Any] {
            return .failure(ServiceError(code: error["code"] as? String ?? "other", message: error["message"] as? String ?? ""))
        }
        return .success(object["result"] as? [String: Any] ?? [:])
    }
}
