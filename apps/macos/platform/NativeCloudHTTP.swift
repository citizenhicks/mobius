import Foundation

/// Rust owns account HTTP, authentication policy, connection reuse and bounded response reads.
@MainActor
final class NativeCloudHTTP {
    static let shared = NativeCloudHTTP()
    typealias Start =
        @Sendable @convention(c) (UInt64, UnsafePointer<CChar>) -> UnsafeMutableRawPointer?
    typealias Finish = @Sendable @convention(c) (UnsafeMutableRawPointer) -> Void
    var start: Start?
    var finish: Finish?

    private struct Request: Encodable {
        let url: URL
        let method: String
        let authorization: String?
        let body: String?
        let timeout: UInt64
    }
    /// `retryAfter` is the answer's `Retry-After` in seconds; 0 when it carries none.
    fileprivate typealias Reply = (status: Int, retryAfter: UInt32, data: Data)
    private struct Pending {
        let handle: UnsafeMutableRawPointer
        let finish: Finish
        let continuation: CheckedContinuation<Reply, Error>
    }
    private var nextID: UInt64 = 0
    private var pending: [UInt64: Pending] = [:]

    func send(_ request: URLRequest) async throws -> (Data, HTTPURLResponse) {
        guard let start, let finish, let url = request.url, url.scheme == "https",
            let method = request.httpMethod,
            let timeout = UInt64(exactly: request.timeoutInterval.rounded(.up)), timeout > 0
        else { throw CloudFailure.unavailable }
        let wire = Request(
            url: url, method: method,
            authorization: request.value(forHTTPHeaderField: "Authorization"),
            body: request.httpBody.map { String(decoding: $0, as: UTF8.self) },
            timeout: timeout)
        let json = String(decoding: try JSONEncoder().encode(wire), as: UTF8.self)
        nextID += 1
        let id = nextID
        let reply = try await withTaskCancellationHandler {
            try Task.checkCancellation()
            return try await withCheckedThrowingContinuation {
                (continuation: CheckedContinuation<Reply, Error>) in
                guard let handle = start(id, json) else {
                    continuation.resume(throwing: CloudFailure.unavailable)
                    return
                }
                pending[id] = Pending(handle: handle, finish: finish, continuation: continuation)
            }
        } onCancel: {
            Task { @MainActor in self.complete(id, .failure(CancellationError())) }
        }
        guard
            let response = HTTPURLResponse(
                url: url, statusCode: reply.status, httpVersion: nil,
                headerFields: reply.retryAfter > 0
                    ? ["Retry-After": String(reply.retryAfter)] : nil)
        else { throw CloudFailure.unavailable }
        return (reply.data, response)
    }

    fileprivate func complete(_ id: UInt64, _ result: Result<Reply, Error>) {
        guard let request = pending.removeValue(forKey: id) else { return }
        request.finish(request.handle)
        request.continuation.resume(with: result)
    }
}

@_cdecl("mobius_native_set_cloud_http")
public func nativeSetCloudHTTP(
    _ start: (@Sendable @convention(c) (UInt64, UnsafePointer<CChar>) -> UnsafeMutableRawPointer?)?,
    _ finish: (@Sendable @convention(c) (UnsafeMutableRawPointer) -> Void)?
) {
    MainActor.assumeIsolated {
        NativeCloudHTTP.shared.start = start
        NativeCloudHTTP.shared.finish = finish
    }
}

@_cdecl("mobius_native_cloud_response")
public func nativeCloudResponse(
    _ id: UInt64, _ status: Int32, _ retryAfter: UInt32, _ bytes: UnsafePointer<UInt8>,
    _ count: Int
) {
    let result: Result<NativeCloudHTTP.Reply, Error> =
        if status == -2 {
            .failure(CloudFailure("möbius Cloud returned too much data."))
        } else if status < 0 { .failure(CloudFailure.unavailable) } else {
            .success((Int(status), retryAfter, Data(bytes: bytes, count: count)))
        }
    Task { @MainActor in NativeCloudHTTP.shared.complete(id, result) }
}
