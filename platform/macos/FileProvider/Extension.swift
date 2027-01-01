// Vinkje's File Provider extension. macOS owns the files of an account and
// asks this extension to list folders, fetch content, and carry out what
// the user did. Every request is passed to the Vinkje service.

import AppKit
import FileProvider

final class Extension: NSObject, NSFileProviderReplicatedExtension, NSFileProviderCustomAction {
    private let domain: NSFileProviderDomain
    private let account: String

    required init(domain: NSFileProviderDomain) {
        self.domain = domain
        // The domain's identifier is the account's id in the service.
        self.account = domain.identifier.rawValue
        super.init()
    }

    func invalidate() {}

    /// Content the system hands over lives where only the extension may
    /// read. It is copied into the app group container, where the service
    /// can read it, and removed when the request is done.
    private func share(_ url: URL?) -> URL? {
        guard let url = url else { return nil }
        let folder = groupContainer().appendingPathComponent("fp-upload", isDirectory: true)
        try? FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
        let copy = folder.appendingPathComponent(UUID().uuidString)
        do {
            try FileManager.default.copyItem(at: url, to: copy)
            return copy
        } catch {
            return nil
        }
    }

    private func seconds(_ date: Date??) -> Int64 {
        guard let date = date ?? nil else { return 0 }
        return Int64(date.timeIntervalSince1970)
    }

    // MARK: Looking up and fetching

    func item(for identifier: NSFileProviderItemIdentifier, request: NSFileProviderRequest, completionHandler: @escaping (NSFileProviderItem?, Error?) -> Void) -> Progress {
        if identifier == .rootContainer {
            completionHandler(Item.root, nil)
            return Progress()
        }
        if identifier == .trashContainer || identifier == .workingSet {
            completionHandler(nil, NSError(domain: NSFileProviderErrorDomain, code: NSFileProviderError.Code.noSuchItem.rawValue))
            return Progress()
        }
        Service.call("fp.item", ["account": account, "id": identifier.rawValue]) { result in
            switch result {
            case .failure(let error): completionHandler(nil, systemError(error))
            case .success(let answer): completionHandler(Item(answer), nil)
            }
        }
        return Progress()
    }

    func fetchContents(for itemIdentifier: NSFileProviderItemIdentifier, version requestedVersion: NSFileProviderItemVersion?, request: NSFileProviderRequest, completionHandler: @escaping (URL?, NSFileProviderItem?, Error?) -> Void) -> Progress {
        Service.call("fp.fetch", ["account": account, "id": itemIdentifier.rawValue]) { result in
            switch result {
            case .failure(let error):
                completionHandler(nil, nil, systemError(error))
            case .success(let answer):
                guard let path = answer["path"] as? String, let json = answer["item"] as? [String: Any], let item = Item(json) else {
                    completionHandler(nil, nil, NSError(domain: NSFileProviderErrorDomain, code: NSFileProviderError.Code.cannotSynchronize.rawValue))
                    return
                }
                // The system moves the file away from this place.
                completionHandler(URL(fileURLWithPath: path), item, nil)
            }
        }
        return Progress()
    }

    // MARK: What the user did

    func createItem(basedOn itemTemplate: NSFileProviderItem, fields: NSFileProviderItemFields, contents url: URL?, options: NSFileProviderCreateItemOptions = [], request: NSFileProviderRequest, completionHandler: @escaping (NSFileProviderItem?, NSFileProviderItemFields, Bool, Error?) -> Void) -> Progress {
        let isFolder = itemTemplate.contentType == .folder
        if !isFolder && itemTemplate.contentType == .symbolicLink {
            // Links to other places are not synced.
            completionHandler(nil, [], false, NSError(domain: NSCocoaErrorDomain, code: NSFeatureUnsupportedError))
            return Progress()
        }
        var params: [String: Any] = [
            "account": account,
            "parent": Item.id(itemTemplate.parentItemIdentifier),
            "name": itemTemplate.filename,
            "is_folder": isFolder,
            "mtime": seconds(itemTemplate.contentModificationDate),
        ]
        let shared = isFolder ? nil : share(url)
        if let shared = shared { params["content"] = shared.path }
        Service.call("fp.create", params) { result in
            if let shared = shared { try? FileManager.default.removeItem(at: shared) }
            switch result {
            case .failure(let error): completionHandler(nil, [], false, systemError(error))
            case .success(let answer): completionHandler(Item(answer), [], false, nil)
            }
        }
        return Progress()
    }

    func modifyItem(_ item: NSFileProviderItem, baseVersion version: NSFileProviderItemVersion, changedFields: NSFileProviderItemFields, contents newContents: URL?, options: NSFileProviderModifyItemOptions = [], request: NSFileProviderRequest, completionHandler: @escaping (NSFileProviderItem?, NSFileProviderItemFields, Bool, Error?) -> Void) -> Progress {
        let id = item.itemIdentifier.rawValue
        var params: [String: Any] = ["account": account, "id": id, "mtime": seconds(item.contentModificationDate)]
        if changedFields.contains(.filename) { params["name"] = item.filename }
        if changedFields.contains(.parentItemIdentifier) { params["parent"] = Item.id(item.parentItemIdentifier) }
        var shared: URL?
        if changedFields.contains(.contents) {
            shared = share(newContents)
            if let shared = shared {
                params["content"] = shared.path
                params["base_version"] = Item.baseVersion(version)
            }
        }
        let account = self.account
        Service.call("fp.modify", params) { result in
            defer { if let shared = shared { try? FileManager.default.removeItem(at: shared) } }
            switch result {
            case .success(let answer):
                completionHandler(Item(answer), [], false, nil)
            case .failure(let error) where error.code == "version_conflict":
                // The file also changed on the server. Keep the user's
                // version beside it under another name, and let the
                // system take the server's version for this item.
                if let shared = shared {
                    let base = (item.filename as NSString).deletingPathExtension
                    let ext = (item.filename as NSString).pathExtension
                    let host = Host.current().localizedName ?? "this Mac"
                    let name = "\(base) (conflict from \(host))" + (ext.isEmpty ? "" : ".\(ext)")
                    _ = Service.callNow("fp.create", ["account": account, "parent": Item.id(item.parentItemIdentifier), "name": name, "is_folder": false, "content": shared.path, "mtime": self.seconds(item.contentModificationDate)])
                }
                switch Service.callNow("fp.item", ["account": account, "id": id]) {
                case .success(let current): completionHandler(Item(current), [], true, nil)
                case .failure(let other): completionHandler(nil, [], false, systemError(other))
                }
            case .failure(let error):
                completionHandler(nil, [], false, systemError(error))
            }
        }
        return Progress()
    }

    func deleteItem(identifier: NSFileProviderItemIdentifier, baseVersion version: NSFileProviderItemVersion, options: NSFileProviderDeleteItemOptions = [], request: NSFileProviderRequest, completionHandler: @escaping (Error?) -> Void) -> Progress {
        let params: [String: Any] = ["account": account, "id": identifier.rawValue, "base_version": Item.baseVersion(version)]
        Service.call("fp.delete", params) { result in
            switch result {
            case .success:
                completionHandler(nil)
            case .failure(let error) where error.code == "version_conflict":
                // The file changed on the server after the user last saw
                // it. The system puts it back.
                completionHandler(NSError(domain: NSFileProviderErrorDomain, code: NSFileProviderError.Code.deletionRejected.rawValue))
            case .failure(let error):
                completionHandler(systemError(error))
            }
        }
        return Progress()
    }

    // MARK: Listing

    func enumerator(for containerItemIdentifier: NSFileProviderItemIdentifier, request: NSFileProviderRequest) throws -> NSFileProviderEnumerator {
        if containerItemIdentifier == .trashContainer {
            throw NSError(domain: NSCocoaErrorDomain, code: NSFeatureUnsupportedError)
        }
        if containerItemIdentifier == .workingSet {
            return Enumerator(account: account, container: nil)
        }
        return Enumerator(account: account, container: Item.id(containerItemIdentifier))
    }

    // MARK: The right-click menu

    func performAction(identifier actionIdentifier: NSFileProviderExtensionActionIdentifier, onItemsWithIdentifiers itemIdentifiers: [NSFileProviderItemIdentifier], completionHandler: @escaping (Error?) -> Void) -> Progress {
        guard actionIdentifier.rawValue == "io.github.berendkleinhaneveld.vinkje.link", let first = itemIdentifiers.first else {
            completionHandler(NSError(domain: NSCocoaErrorDomain, code: NSFeatureUnsupportedError))
            return Progress()
        }
        Service.call("fp.share_link", ["account": account, "id": first.rawValue]) { result in
            switch result {
            case .failure(let error):
                completionHandler(systemError(error))
            case .success(let answer):
                if let url = answer["url"] as? String {
                    NSPasteboard.general.clearContents()
                    NSPasteboard.general.setString(url, forType: .string)
                }
                completionHandler(nil)
            }
        }
        return Progress()
    }
}
