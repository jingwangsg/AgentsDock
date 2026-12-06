import Foundation
import Security

public enum KeychainError: Error, LocalizedError, Equatable {
    case unexpectedStatus(OSStatus)
    case encodingFailed

    public var errorDescription: String? {
        switch self {
        case .unexpectedStatus(let status):
            return "macOS Keychain operation failed (OSStatus \(status))"
        case .encodingFailed:
            return "Failed to encode token as UTF-8"
        }
    }
}

/// Abstract secret storage for profile access tokens so production uses macOS Keychain
/// and unit tests can run deterministically without OS Keychain prompts.
public protocol TokenStore: Sendable {
    func readToken(profileId: String) -> String?
    func saveToken(_ token: String, profileId: String) throws
    func deleteToken(profileId: String) throws
}

/// Stores profile access tokens in the macOS Keychain scoped by `(service, profileId)`.
public final class KeychainTokenStore: TokenStore, @unchecked Sendable {
    public let service: String

    public init(service: String = "com.agentsdock.v2.profile-tokens") {
        self.service = service
    }

    public func readToken(profileId: String) -> String? {
        let trimmedId = profileId.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmedId.isEmpty else { return nil }
        let query: [CFString: Any] = [
            kSecClass: kSecClassGenericPassword,
            kSecAttrService: service,
            kSecAttrAccount: trimmedId,
            kSecReturnData: true,
            kSecMatchLimit: kSecMatchLimitOne,
        ]
        var result: CFTypeRef?
        let status = SecItemCopyMatching(query as CFDictionary, &result)
        guard status == errSecSuccess,
              let data = result as? Data,
              let token = String(data: data, encoding: .utf8),
              !token.isEmpty
        else {
            return nil
        }
        return token
    }

    public func saveToken(_ token: String, profileId: String) throws {
        let trimmedId = profileId.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmedId.isEmpty else { return }
        if token.isEmpty {
            try deleteToken(profileId: trimmedId)
            return
        }
        guard let data = token.data(using: .utf8) else {
            throw KeychainError.encodingFailed
        }

        let baseQuery: [CFString: Any] = [
            kSecClass: kSecClassGenericPassword,
            kSecAttrService: service,
            kSecAttrAccount: trimmedId,
        ]
        var addItem = baseQuery
        addItem[kSecValueData] = data
        addItem[kSecAttrAccessible] = kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly

        let addStatus = SecItemAdd(addItem as CFDictionary, nil)
        if addStatus == errSecSuccess {
            return
        }
        if addStatus == errSecDuplicateItem {
            let updateAttrs: [CFString: Any] = [
                kSecValueData: data,
                kSecAttrAccessible: kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly,
            ]
            let updateStatus = SecItemUpdate(baseQuery as CFDictionary, updateAttrs as CFDictionary)
            guard updateStatus == errSecSuccess else {
                throw KeychainError.unexpectedStatus(updateStatus)
            }
            return
        }
        throw KeychainError.unexpectedStatus(addStatus)
    }

    public func deleteToken(profileId: String) throws {
        let trimmedId = profileId.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmedId.isEmpty else { return }
        let query: [CFString: Any] = [
            kSecClass: kSecClassGenericPassword,
            kSecAttrService: service,
            kSecAttrAccount: trimmedId,
        ]
        let status = SecItemDelete(query as CFDictionary)
        guard status == errSecSuccess || status == errSecItemNotFound else {
            throw KeychainError.unexpectedStatus(status)
        }
    }
}

/// Thread-safe in-memory token store for unit tests and ephemeral contexts.
public final class InMemoryTokenStore: TokenStore, @unchecked Sendable {
    private let lock = NSLock()
    private var tokens: [String: String] = [:]

    public init(initial: [String: String] = [:]) {
        self.tokens = initial
    }

    public func readToken(profileId: String) -> String? {
        lock.lock()
        defer { lock.unlock() }
        guard let val = tokens[profileId], !val.isEmpty else { return nil }
        return val
    }

    public func saveToken(_ token: String, profileId: String) throws {
        lock.lock()
        defer { lock.unlock() }
        if token.isEmpty {
            tokens.removeValue(forKey: profileId)
        } else {
            tokens[profileId] = token
        }
    }

    public func deleteToken(profileId: String) throws {
        lock.lock()
        defer { lock.unlock() }
        tokens.removeValue(forKey: profileId)
    }
}
