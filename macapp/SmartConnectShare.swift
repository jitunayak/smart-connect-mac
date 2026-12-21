// SmartConnectShare.appex: macOS Share Extension (com.apple.share-services).
//
// Shows "Smart Connect" under Finder's Share menu (and other apps' Share menus for files/folders).
// It runs sandboxed as required by pluginkit, collects the shared file URLs, and hands them off to
// SmartConnect.app via `smartconnect://send?...` so the unsandboxed app can forward them to
// `smartconnectd` over the control socket.

import AppKit
import Foundation
import UniformTypeIdentifiers

@objc(ShareViewController)
final class ShareViewController: NSViewController {
    private var didStart = false

    override func loadView() {
        view = NSView(frame: .zero)
    }

    override func viewDidAppear() {
        super.viewDidAppear()
        guard !didStart else { return }
        didStart = true
        forwardSharedFiles()
    }

    private func forwardSharedFiles() {
        guard let context = extensionContext else { return }
        let items = context.inputItems.compactMap { $0 as? NSExtensionItem }
        let providers = items.flatMap { $0.attachments ?? [] }
        let typeID = UTType.fileURL.identifier

        var collected = [String]()
        let lock = NSLock()
        let group = DispatchGroup()

        for provider in providers where provider.hasItemConformingToTypeIdentifier(typeID) {
            group.enter()
            provider.loadItem(forTypeIdentifier: typeID, options: nil) { item, _ in
                defer { group.leave() }
                let resolved: URL?
                if let url = item as? URL {
                    resolved = url
                } else if let nsurl = item as? NSURL {
                    resolved = nsurl as URL
                } else if let data = item as? Data {
                    resolved = URL(dataRepresentation: data, relativeTo: nil)
                } else {
                    resolved = nil
                }
                guard let url = resolved, url.isFileURL else { return }
                let path = url.path
                guard !path.isEmpty else { return }
                lock.lock()
                collected.append(path)
                lock.unlock()
            }
        }

        group.notify(queue: .main, execute: {
            let paths = collected
            guard !paths.isEmpty, let target = Self.buildShareURL(paths: paths) else {
                let err = NSError(
                    domain: "app.smartconnect.mac.share",
                    code: 1,
                    userInfo: [NSLocalizedDescriptionKey: "No files were provided to share."]
                )
                context.cancelRequest(withError: err)
                return
            }
            let config = NSWorkspace.OpenConfiguration()
            NSWorkspace.shared.open(target, configuration: config) { _, _ in
                DispatchQueue.main.async {
                    context.completeRequest(returningItems: [], completionHandler: nil)
                }
            }
        })
    }

    private static func buildShareURL(paths: [String]) -> URL? {
        var components = URLComponents()
        components.scheme = "smartconnect"
        components.host = "send"
        components.queryItems = paths.map { URLQueryItem(name: "path", value: $0) }
        if let url = components.url, url.absoluteString.utf8.count <= 8192 {
            return url
        }
        // Very large selection: stage a JSON list in our container tmp directory and pass its path.
        let listURL = FileManager.default.temporaryDirectory
            .appendingPathComponent("smartconnect-share-\(UUID().uuidString).json")
        guard let data = try? JSONSerialization.data(withJSONObject: paths),
              (try? data.write(to: listURL, options: .atomic)) != nil else {
            return nil
        }
        components.queryItems = [URLQueryItem(name: "list", value: listURL.path)]
        return components.url
    }
}
