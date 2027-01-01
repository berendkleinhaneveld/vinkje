// Lists a folder and reports changes, both straight from the service.

import FileProvider

final class Enumerator: NSObject, NSFileProviderEnumerator {
    private let account: String
    private let container: String?

    /// `container` is nil for the working set, which has no listing of its
    /// own: the system learns about those items through changes.
    init(account: String, container: String?) {
        self.account = account
        self.container = container
    }

    func invalidate() {}

    private static func anchor(_ value: Int64) -> NSFileProviderSyncAnchor {
        NSFileProviderSyncAnchor(Data(String(value).utf8))
    }

    private static func value(_ anchor: NSFileProviderSyncAnchor) -> Int64 {
        Int64(String(decoding: anchor.rawValue, as: UTF8.self)) ?? 0
    }

    func enumerateItems(for observer: NSFileProviderEnumerationObserver, startingAt page: NSFileProviderPage) {
        guard let container = container else {
            observer.finishEnumerating(upTo: nil)
            return
        }
        var params: [String: Any] = ["account": account, "container": container]
        let isFirst = page.rawValue == (NSFileProviderPage.initialPageSortedByName as Data) || page.rawValue == (NSFileProviderPage.initialPageSortedByDate as Data)
        if !isFirst, let offset = UInt64(String(decoding: page.rawValue, as: UTF8.self)) {
            params["page"] = offset
        }
        Service.call("fp.enumerate", params) { result in
            switch result {
            case .failure(let error):
                observer.finishEnumeratingWithError(systemError(error))
            case .success(let answer):
                let items = (answer["items"] as? [[String: Any]] ?? []).compactMap(Item.init)
                observer.didEnumerate(items)
                if let next = (answer["next"] as? NSNumber)?.uint64Value {
                    observer.finishEnumerating(upTo: NSFileProviderPage(Data(String(next).utf8)))
                } else {
                    observer.finishEnumerating(upTo: nil)
                }
            }
        }
    }

    func enumerateChanges(for observer: NSFileProviderChangeObserver, from anchor: NSFileProviderSyncAnchor) {
        Service.call("fp.changes", ["account": account, "anchor": Enumerator.value(anchor)]) { result in
            switch result {
            case .failure(let error):
                observer.finishEnumeratingWithError(systemError(error))
            case .success(let answer):
                if answer["expired"] as? Bool == true {
                    // The system starts over with a fresh listing.
                    observer.finishEnumeratingWithError(NSError(domain: NSFileProviderErrorDomain, code: NSFileProviderError.Code.syncAnchorExpired.rawValue))
                    return
                }
                let updated = (answer["updated"] as? [[String: Any]] ?? []).compactMap(Item.init)
                let deleted = (answer["deleted"] as? [String] ?? []).map { NSFileProviderItemIdentifier($0) }
                if !updated.isEmpty { observer.didUpdate(updated) }
                if !deleted.isEmpty { observer.didDeleteItems(withIdentifiers: deleted) }
                let next = (answer["anchor"] as? NSNumber)?.int64Value ?? Enumerator.value(anchor)
                observer.finishEnumeratingChanges(upTo: Enumerator.anchor(next), moreComing: answer["more"] as? Bool ?? false)
            }
        }
    }

    func currentSyncAnchor(completionHandler: @escaping (NSFileProviderSyncAnchor?) -> Void) {
        Service.call("fp.anchor", ["account": account]) { result in
            switch result {
            case .failure:
                completionHandler(nil)
            case .success(let answer):
                completionHandler(Enumerator.anchor((answer["anchor"] as? NSNumber)?.int64Value ?? 0))
            }
        }
    }
}
