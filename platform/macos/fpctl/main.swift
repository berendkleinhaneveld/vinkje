// vinkje-fpctl: registers accounts with macOS as File Provider domains
// and tells the system when to ask for changes. The Vinkje service runs
// it; it lives in Vinkje.app/Contents/MacOS, so the system treats it as
// part of the app that holds the extension.
//
//   vinkje-fpctl add <account> <name>
//   vinkje-fpctl remove <account>
//   vinkje-fpctl signal <account>
//   vinkje-fpctl list

import FileProvider
import Foundation

func fail(_ message: String) -> Never {
    FileHandle.standardError.write(Data("vinkje-fpctl: \(message)\n".utf8))
    exit(1)
}

/// Runs an asynchronous system call and waits for it.
func wait(_ start: (@escaping (Error?) -> Void) -> Void) {
    let done = DispatchSemaphore(value: 0)
    var failure: Error?
    start { error in
        failure = error
        done.signal()
    }
    if done.wait(timeout: .now() + 30) == .timedOut { fail("the system did not answer") }
    if let failure = failure { fail(failure.localizedDescription) }
}

let arguments = Array(CommandLine.arguments.dropFirst())
guard let verb = arguments.first else { fail("usage: vinkje-fpctl add|remove|signal|list [account] [name]") }

func domain(_ id: String, name: String = "") -> NSFileProviderDomain {
    NSFileProviderDomain(identifier: NSFileProviderDomainIdentifier(id), displayName: name)
}

switch verb {
case "add":
    guard arguments.count >= 3 else { fail("usage: vinkje-fpctl add <account> <name>") }
    wait { NSFileProviderManager.add(domain(arguments[1], name: arguments[2]), completionHandler: $0) }
case "remove":
    guard arguments.count >= 2 else { fail("usage: vinkje-fpctl remove <account>") }
    wait { NSFileProviderManager.remove(domain(arguments[1]), completionHandler: $0) }
case "signal":
    guard arguments.count >= 2 else { fail("usage: vinkje-fpctl signal <account>") }
    guard let manager = NSFileProviderManager(for: domain(arguments[1])) else { fail("there is no such account") }
    wait { manager.signalEnumerator(for: .workingSet, completionHandler: $0) }
case "list":
    let done = DispatchSemaphore(value: 0)
    NSFileProviderManager.getDomainsWithCompletionHandler { domains, error in
        if let error = error { fail(error.localizedDescription) }
        for d in domains { print("\(d.identifier.rawValue)\t\(d.displayName)") }
        done.signal()
    }
    if done.wait(timeout: .now() + 30) == .timedOut { fail("the system did not answer") }
default:
    fail("unknown command \(verb)")
}
