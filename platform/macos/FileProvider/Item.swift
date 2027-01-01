// One file or folder as the system sees it, built from what the service
// reports.

import FileProvider
import UniformTypeIdentifiers

final class Item: NSObject, NSFileProviderItem {
    private let id: String
    private let parent: String
    private let name: String
    private let isFolder: Bool
    private let size: Int64
    private let mtime: Int64
    private let contentVersion: String
    private let metadataVersion: String
    private let isLink: Bool

    init?(_ json: [String: Any]) {
        guard let id = json["id"] as? String, let parent = json["parent"] as? String, let name = json["name"] as? String else {
            return nil
        }
        self.id = id
        self.parent = parent
        self.name = name
        self.isFolder = json["is_folder"] as? Bool ?? false
        self.size = (json["size"] as? NSNumber)?.int64Value ?? 0
        self.mtime = (json["mtime"] as? NSNumber)?.int64Value ?? 0
        self.contentVersion = json["content_version"] as? String ?? ""
        self.metadataVersion = json["metadata_version"] as? String ?? ""
        self.isLink = json["is_link"] as? Bool ?? false
    }

    /// The top of the account, which the service does not list as an item.
    static let root = Item(["id": "root", "parent": "root", "name": "", "is_folder": true])!

    static func identifier(_ id: String) -> NSFileProviderItemIdentifier {
        id == "root" ? .rootContainer : NSFileProviderItemIdentifier(id)
    }

    static func id(_ identifier: NSFileProviderItemIdentifier) -> String {
        identifier == .rootContainer ? "root" : identifier.rawValue
    }

    var itemIdentifier: NSFileProviderItemIdentifier { Item.identifier(id) }
    var parentItemIdentifier: NSFileProviderItemIdentifier { Item.identifier(parent) }
    var filename: String { name }

    var contentType: UTType {
        if isFolder { return .folder }
        let ext = (name as NSString).pathExtension
        return UTType(filenameExtension: ext) ?? .data
    }

    var capabilities: NSFileProviderItemCapabilities {
        if id == "root" {
            return [.allowsReading, .allowsContentEnumerating, .allowsAddingSubItems]
        }
        if isFolder {
            return [.allowsReading, .allowsContentEnumerating, .allowsAddingSubItems, .allowsRenaming, .allowsReparenting, .allowsDeleting]
        }
        // A document that lives in the browser is a link file. It can be
        // moved and deleted, but not written.
        if isLink {
            return [.allowsReading, .allowsRenaming, .allowsReparenting, .allowsDeleting]
        }
        return [.allowsReading, .allowsWriting, .allowsRenaming, .allowsReparenting, .allowsDeleting]
    }

    var itemVersion: NSFileProviderItemVersion {
        NSFileProviderItemVersion(contentVersion: Data(contentVersion.utf8), metadataVersion: Data(metadataVersion.utf8))
    }

    var documentSize: NSNumber? { isFolder ? nil : NSNumber(value: size) }

    var contentModificationDate: Date? { mtime > 0 ? Date(timeIntervalSince1970: TimeInterval(mtime)) : nil }

    /// The content version as the service gave it, for requests that say
    /// which version a change was based on.
    static func baseVersion(_ version: NSFileProviderItemVersion) -> String {
        String(decoding: version.contentVersion, as: UTF8.self)
    }
}

/// Turns the service's error words into what the system understands.
func systemError(_ error: ServiceError) -> NSError {
    let code: NSFileProviderError.Code
    switch error.code {
    case "no_such_item", "not_found": code = .noSuchItem
    case "not_signed_in", "auth": code = .notAuthenticated
    case "unreachable", "unavailable": code = .serverUnreachable
    case "quota_exceeded": code = .insufficientQuota
    case "name_taken": code = .filenameCollision
    case "version_conflict": code = .cannotSynchronize
    default: code = .cannotSynchronize
    }
    return NSError(domain: NSFileProviderErrorDomain, code: code.rawValue, userInfo: [NSLocalizedDescriptionKey: error.message])
}
