import AppKit
import AuthenticationServices
@preconcurrency import DeclaredAgeRange
import Foundation

/// What the Account page shows; Rust receives it whole after every change.
struct CloudStatus: Encodable, Equatable {
    enum Stage: String, Encodable {
        case signingIn = "signing_in"
        case checking
        case provisioning
        case connecting
    }

    /// Cloud's age decision, or this Mac's attempt to share Apple's age range while none exists.
    enum Age: String, Encodable {
        case eligible
        case underage
        case checking
        case declined
        case failed
    }

    var signedIn = false
    var name: String?
    var email: String?
    var subscribed = false
    var plan: String?
    var subscription: String?
    var allowanceRenewsOn: String?
    var accessEndsOn: String?
    var accessEndsAt: Int?
    var allowanceLeft: Bool?
    var age: Age?
    var gateway: String?
    var gatewayEndpoint: String?
    /// The provider of the saved sign-in.
    var provider: String?
    var stage: Stage?
    /// Cloud could not revoke the sign-in; signing out on this Mac alone is offered.
    var signOutFailed = false
    var errorKind: CloudFailure.Kind?
    var error: String?
}

/// Browser sign-in, the mobile bearer in Keychain, and the Cloud gateway pairing grant.
/// Pairing itself stays in Rust's ordinary gateway flow.
@MainActor
final class NativeCloud: NSObject {
    private let emit: (JSONValue) -> Void
    private let client: CloudClient
    private let keychain: CloudKeychain
    private let config: CloudConfig
    /// The provider a re-authentication uses: the saved sign-in's, else the first offered.
    private var provider: String
    private(set) var status = CloudStatus()
    /// Declined or failed for this sign-in; Apple's sheet is not shown again until a retry.
    private var ageAnswer: CloudStatus.Age?
    /// Apple's answer for an account, kept until Cloud decides so a retry does not ask again.
    private var pendingAgeRange: (userID: UUID, lowerBound: Int?, upperBound: Int?)?
    private var webSession: ASWebAuthenticationSession?
    private var oauthSession: ASWebAuthenticationSession?
    private var generation = 0
    private(set) var task: Task<Void, Never>?
    private var catalogTask: Task<Void, Never>?

    init(
        config: CloudConfig, client: CloudClient? = nil, keychain: CloudKeychain? = nil,
        emit: @escaping (JSONValue) -> Void
    ) {
        self.client = client ?? CloudClient(config: config)
        self.keychain = keychain ?? CloudKeychain(service: config.keychainService)
        self.config = config
        provider = config.providers[0]
        self.emit = emit
    }

    /// `provider` indexes `config.providers`; nil reuses the last one.
    func signIn(provider index: Int? = nil, connect: Bool = false) {
        guard status.stage == nil else { return }
        if let index {
            guard config.providers.indices.contains(index) else { return }
            provider = config.providers[index]
        }
        guard (NSApplication.shared.keyWindow ?? NSApplication.shared.windows.first) != nil else {
            fail(CloudFailure("Open the möbius app window to sign in."))
            return
        }
        do {
            let authorization = try CloudSignIn.make(callbackScheme: config.callbackScheme)
            let provider = provider
            generation += 1
            let current = generation
            task?.cancel()
            let session = Self.webSession(
                url: client.signInURL(authorization, provider: provider),
                scheme: authorization.callbackScheme
            ) {
                [weak self] url, error in
                Task { @MainActor in
                    self?.completeSignIn(
                        url: url, error: error, authorization: authorization, generation: current,
                        connect: connect, provider: provider)
                }
            }
            session.presentationContextProvider = self
            webSession = session
            update {
                $0.stage = .signingIn; $0.error = nil; $0.errorKind = nil
            }
            if !session.start() {
                generation += 1
                webSession = nil
                fail(CloudFailure("Sign-in could not be opened. Try again."))
            }
        } catch { fail(error) }
    }

    /// Apple's sign-in window answers on an XPC queue, so its handler must not be main-actor
    /// code: a closure written in this main-actor class is, and Swift aborts on the check.
    nonisolated private static func webSession(
        url: URL, scheme: String, handler: @escaping @Sendable (URL?, (any Error)?) -> Void
    ) -> ASWebAuthenticationSession {
        ASWebAuthenticationSession(url: url, callback: .customScheme(scheme)) {
            url, error in handler(url, error)
        }
    }

    /// Reads the saved sign-in and, when signed in, the account and gateway status.
    func refresh(connect: Bool = false) {
        guard status.stage == nil else { return }
        run { [self] in try await load(connect: connect) }
    }

    /// Shows Apple's age sheet again after a decline or failure.
    func retryAge() {
        ageAnswer = nil
        refresh()
    }

    /// Account first; Apple's age sheet only while Cloud has no decision; the gateway only
    /// with both an adult decision and a subscription.
    private func load(connect: Bool) async throws {
        guard var credential = try keychain.load() else {
            status = CloudStatus()
            emitStatus()
            return
        }
        guard credential.expiresAt > .now else { throw CloudFailure.expired }
        if let saved = credential.provider, config.providers.contains(saved) { provider = saved }
        update {
            $0.signedIn = true
            $0.name = credential.name
            $0.provider = credential.provider
            $0.gatewayEndpoint = credential.gatewayEndpoint
            $0.stage = .checking
            $0.signOutFailed = false
            $0.error = nil
            $0.errorKind = nil
        }
        var account = try await verifiedAccount(credential)
        if let gate = config.ageGate, account.ageEligible == nil, ageAnswer == nil {
            update { $0.age = .checking }
            ageAnswer = try await shareAgeRange(credential, gate: gate)
            try Task.checkCancellation()
            if ageAnswer == nil {
                account = try await verifiedAccount(credential)
                if account.ageEligible == nil { ageAnswer = .failed }
            }
        }
        if account.ageEligible != nil { pendingAgeRange = nil }
        update {
            $0.email = account.email
            $0.subscribed = account.subscribed
            $0.plan = account.plan
            $0.subscription = account.subscription
            $0.allowanceRenewsOn = account.allowanceRenewsOn
            $0.accessEndsOn = account.accessEndsOn
            $0.accessEndsAt = account.accessEndsAt
            $0.allowanceLeft = account.allowanceLeft
            $0.age = account.ageEligible.map { $0 ? .eligible : .underage } ?? ageAnswer
        }
        guard account.subscribed, account.ageEligible == true || config.ageGate == nil else {
            return
        }
        try await checkGateway(&credential, connect: connect)
    }

    func refreshExtensionCatalog() {
        guard status.signedIn, status.subscribed else { return }
        catalogTask?.cancel()
        catalogTask = Task { [weak self, client, keychain] in
            guard let credential = try? keychain.load(),
                let data = try? await client.extensionCatalog(token: credential.token),
                let parsed = try? JSONDecoder().decode(JSONValue.self, from: data),
                case .object(let obj) = parsed,
                let list = obj["extensions"]
            else { return }
            await MainActor.run {
                self?.emit(
                    .object([
                        "type": .string("cloud_extension_catalog"),
                        "extensions": list,
                    ]))
            }
        }
    }

    private func verifiedAccount(_ credential: CloudCredential) async throws -> CloudAccount {
        let account = try await client.account(token: credential.token)
        try Task.checkCancellation()
        guard account.userID == credential.userID else {
            throw CloudFailure(
                .session, "Your Cloud account did not match this sign-in. Sign in again.")
        }
        return account
    }

    /// Apple's age sheet, then Cloud records its decision from the range. Returns what this
    /// Mac keeps when nothing was recorded; an expired sign-in still throws. A range Cloud has
    /// not decided on is sent again without asking Apple twice.
    private func shareAgeRange(_ credential: CloudCredential, gate: Int) async throws
        -> CloudStatus.Age?
    {
        if pendingAgeRange?.userID != credential.userID {
            let response: AgeRangeService.Response
            do {
                guard
                    let window = NSApplication.shared.keyWindow
                        ?? NSApplication.shared.windows.first
                else { return .failed }
                response = try await AgeRangeService.shared.requestAgeRange(
                    ageGates: gate, in: window)
            } catch {
                // This case exists only in the SDK 27 module, and only on macOS 27 and later.
                #if canImport(DeclaredAgeRange, _version: 28)
                    if #available(macOS 27.0, *),
                        error as? AgeRangeService.Error == .declinedOnboarding
                    {
                        return .declined
                    }
                #endif
                return .failed
            }
            guard case .sharing(let range) = response else { return .declined }
            pendingAgeRange = (credential.userID, range.lowerBound, range.upperBound)
        }
        do {
            try await client.submitAgeRange(
                token: credential.token, lowerBound: pendingAgeRange?.lowerBound,
                upperBound: pendingAgeRange?.upperBound)
            return nil
        } catch let failure as CloudFailure where failure.kind == .session {
            throw failure
        } catch let cancelled as CancellationError {
            throw cancelled
        } catch {
            let failure = error as? CloudFailure ?? CloudFailure.unavailable
            update {
                $0.errorKind = failure.kind
                $0.error = failure.message
            }
            return .failed
        }
    }

    private func checkGateway(_ credential: inout CloudCredential, connect: Bool) async throws {
        let deadline = ContinuousClock().now.advanced(by: .seconds(300))
        while true {
            do {
                let gateway = try await client.gatewayStatus(
                    token: credential.token,
                    timeout: Self.gatewayRequestTimeout(until: deadline, maximum: 30))
                try Task.checkCancellation()
                _ = try Self.gatewayRequestTimeout(until: deadline, maximum: 30)
                update { $0.gateway = gateway }
                guard connect else { return }
                switch gateway {
                case "ready":
                    update { $0.stage = .connecting }
                    let grant = try await client.pairingGrant(
                        token: credential.token,
                        timeout: Self.gatewayRequestTimeout(until: deadline, maximum: 120))
                    _ = try Self.gatewayRequestTimeout(until: deadline, maximum: 120)
                    guard grant.endpoint == config.gatewayEndpoint(for: credential.userID)
                    else { throw CloudFailure.invalidGateway }
                    try Task.checkCancellation()
                    credential.gatewayEndpoint = grant.endpoint
                    try keychain.save(credential)
                    update { $0.gatewayEndpoint = grant.endpoint }
                    emit(
                        .object([
                            "type": .string("cloud_pairing"), "endpoint": .string(grant.endpoint),
                            "code": .string(grant.code),
                        ]))
                    return
                case "waiting":
                    update { $0.stage = .provisioning }
                    try await Task.sleep(
                        for: .seconds(Self.gatewayRequestTimeout(until: deadline, maximum: 2)))
                case "expired":
                    throw CloudFailure.subscriptionRequired
                default:
                    throw CloudFailure("möbius Cloud could not provision your gateway.")
                }
            } catch let retry as CloudRetryAfter {
                // A status read waits for nobody; connecting waits inside its deadline.
                guard connect else { throw CloudFailure.unavailable }
                try await Task.sleep(
                    for: .seconds(
                        Self.gatewayRequestTimeout(
                            until: deadline, maximum: TimeInterval(retry.seconds))))
            }
        }
    }

    /// HTTP calls and polling sleeps share the provisioning deadline.
    static func gatewayRequestTimeout(
        until deadline: ContinuousClock.Instant, maximum: TimeInterval
    ) throws -> TimeInterval {
        let remaining = ContinuousClock().now.duration(to: deadline)
        guard remaining > .zero else {
            throw CloudFailure("Gateway setup is taking longer than expected. Try again shortly.")
        }
        let parts = remaining.components
        return min(maximum, Double(parts.seconds) + Double(parts.attoseconds) / 1e18)
    }

    /// Revokes the bearer before forgetting it; a failed request can be retried, or
    /// `localOnly` forgets the sign-in on this Mac without Cloud.
    func signOut(localOnly: Bool = false) {
        generation += 1
        webSession?.cancel()
        webSession = nil
        catalogTask?.cancel()
        catalogTask = nil
        task?.cancel()
        ageAnswer = nil
        pendingAgeRange = nil
        run { [self] in
            let credential = try keychain.load()
            let endpoint =
                credential.map { config.gatewayEndpoint(for: $0.userID) } ?? status.gatewayEndpoint
            if !localOnly, let credential, credential.expiresAt > .now {
                update {
                    $0.stage = .checking
                    $0.signOutFailed = false
                }
                do {
                    try await client.signOut(token: credential.token)
                } catch let failure as CloudFailure where failure.kind == .session {
                    // Cloud no longer accepts this bearer, so nothing is left to revoke.
                } catch let cancelled as CancellationError {
                    throw cancelled
                } catch {
                    status.signOutFailed = true
                    throw error
                }
            }
            try Task.checkCancellation()
            try keychain.remove()
            status = CloudStatus()
            emitStatus()
            if let endpoint {
                emit(.object(["type": .string("cloud_forget"), "endpoint": .string(endpoint)]))
            }
        }
    }

    private func run(_ operation: @escaping @MainActor () async throws -> Void) {
        generation += 1
        let current = generation
        task?.cancel()
        task = Task { [weak self] in
            do {
                try await operation()
                guard let self, self.generation == current else { return }
                self.update { $0.stage = nil }
            } catch is CancellationError {
            } catch {
                guard let self, self.generation == current else { return }
                if error as? CloudFailure == .reauthenticationRequired {
                    self.update { $0.stage = nil }
                    self.signIn(connect: true)
                    return
                }
                self.fail(error)
            }
        }
    }

    private func fail(_ error: Error) {
        let failure =
            error as? CloudFailure ?? CloudFailure("Couldn’t connect to möbius Cloud. Try again.")
        let forgottenEndpoint: String? =
            if failure.kind == .session {
                (try? keychain.load()).map { config.gatewayEndpoint(for: $0.userID) }
                    ?? status.gatewayEndpoint
            } else {
                nil
            }
        if failure.kind == .session { try? keychain.remove() }
        update {
            if failure.kind == .session { $0 = CloudStatus() }
            if $0.age == .checking { $0.age = .failed }
            $0.stage = nil
            $0.errorKind = failure.kind
            $0.error = failure.message
        }
        if let forgottenEndpoint {
            emit(.object(["type": .string("cloud_forget"), "endpoint": .string(forgottenEndpoint)]))
        }
    }

    private func update(_ change: (inout CloudStatus) -> Void) {
        var next = status
        change(&next)
        guard next != status else { return }
        status = next
        emitStatus()
    }

    func emitStatus() {
        guard let data = try? JSONEncoder().encode(status),
            let value = try? JSONDecoder().decode(JSONValue.self, from: data)
        else { return }
        emit(.object(["type": .string("cloud_status"), "status": value]))
    }

    func completeSignIn(
        url: URL?, error: Error?, authorization: CloudSignIn, generation current: Int,
        connect: Bool = false, provider: String? = nil
    ) {
        guard current == generation else { return }
        webSession = nil
        if (error as? ASWebAuthenticationSessionError)?.code == .canceledLogin {
            signInCancelled(connect: connect)
            return
        }
        do {
            guard error == nil, let url else { throw CloudFailure.invalidSignIn }
            let code = try authorization.code(from: url)
            ageAnswer = nil
            run { [self] in
                let previous = try keychain.load()
                var credential = try await client.authenticate(
                    code: code, codeVerifier: authorization.codeVerifier)
                if let previous, status.signedIn, previous.userID != credential.userID {
                    // The browser answered a re-authentication with another account: this
                    // Mac's sign-in and gateway stay, and the bearer just issued is discarded.
                    Task { [client, token = credential.token] in
                        try? await client.signOut(token: token)
                    }
                    throw CloudFailure.accountMismatch
                }
                credential.provider = provider
                if let previous, previous.userID == credential.userID {
                    credential.name = previous.name
                    if previous.gatewayEndpoint == config.gatewayEndpoint(for: credential.userID) {
                        credential.gatewayEndpoint = previous.gatewayEndpoint
                    }
                }
                try Task.checkCancellation()
                try keychain.save(credential)
                if let previous {
                    if previous.userID != credential.userID {
                        status = CloudStatus()
                        status.stage = .checking
                        emitStatus()
                        emit(
                            .object([
                                "type": .string("cloud_forget"),
                                "endpoint": .string(config.gatewayEndpoint(for: previous.userID)),
                            ]))
                    }
                    if previous.token != credential.token {
                        // On its own, so signing in does not wait for it and neither a later
                        // sign-out nor another sign-in cancels it. A failure changes nothing
                        // for the new credential.
                        Task { [client, oldToken = previous.token] in
                            try? await client.signOut(token: oldToken)
                        }
                    }
                }
                try Task.checkCancellation()
                try await load(connect: connect)
            }
        } catch is CancellationError {
            signInCancelled(connect: connect)
        } catch { fail(error) }
    }

    private func signInCancelled(connect: Bool) {
        fail(
            CloudFailure(
                connect
                    ? "Sign-in was canceled. Select Connect to try again."
                    : "Sign-in was canceled. Select Sign in to try again."))
    }

    func openConnectorAuth(connectorID: String, url: URL) {
        oauthSession?.cancel()
        let session = Self.webSession(url: url, scheme: "mobius") { [weak self] callbackURL, error in
            Task { @MainActor in
                self?.oauthSession = nil
                if let error {
                    if (error as? ASWebAuthenticationSessionError)?.code == .canceledLogin {
                        return
                    }
                    self?.emit(
                        .object([
                            "type": .string("oauth_callback"),
                            "connector_id": .string(connectorID),
                            "state": .string(""),
                            "error": .string(error.localizedDescription),
                        ]))
                    return
                }
                guard let callbackURL,
                    let items = URLComponents(url: callbackURL, resolvingAgainstBaseURL: false)?.queryItems
                else { return }
                let value = { (name: String) in items.first { $0.name == name }?.value }
                var payload: [String: JSONValue] = [
                    "type": .string("oauth_callback"),
                    "connector_id": .string(connectorID),
                    "state": .string(value("state") ?? ""),
                ]
                if let code = value("code") { payload["code"] = .string(code) }
                if let err = value("error") { payload["error"] = .string(err) }
                self?.emit(.object(payload))
            }
        }
        session.presentationContextProvider = self
        oauthSession = session
        _ = session.start()
    }
}

extension NativeCloud: ASWebAuthenticationPresentationContextProviding {
    func presentationAnchor(for session: ASWebAuthenticationSession) -> ASPresentationAnchor {
        NSApplication.shared.keyWindow ?? NSApplication.shared.windows.first ?? NSWindow()
    }
}

@_cdecl("mobius_native_cloud")
public func nativeCloud(_ action: UInt8) {
    MainActor.assumeIsolated {
        guard let cloud = NativeBridge.shared.cloud else {
            var status: [String: JSONValue] = ["signed_in": .bool(false)]
            if action != 0 {
                status["error_kind"] = .string("other")
                status["error"] = .string("möbius Cloud isn’t configured for this build.")
            }
            NativeBridge.shared.emit(.object([
                "type": .string("cloud_status"), "status": .object(status),
            ]))
            return
        }
        switch action {
        case 1: cloud.signIn()
        case 2: cloud.refresh(connect: true)
        case 3: cloud.signOut()
        case 4: cloud.retryAge()
        case 5: cloud.signOut(localOnly: true)
        case 6: cloud.refreshExtensionCatalog()
        // 16 + n signs in with the configured provider n.
        case 16...: cloud.signIn(provider: Int(action) - 16)
        default: cloud.refresh()
        }
    }
}

@_cdecl("mobius_native_oauth_session")
public func nativeOauthSession(_ connectorID: UnsafePointer<CChar>, _ urlText: UnsafePointer<CChar>) {
    let id = String(cString: connectorID)
    let rawURL = String(cString: urlText)
    MainActor.assumeIsolated {
        guard let url = URL(string: rawURL) else { return }
        if let cloud = NativeBridge.shared.cloud {
            cloud.openConnectorAuth(connectorID: id, url: url)
        } else {
            NSWorkspace.shared.open(url)
        }
    }
}
