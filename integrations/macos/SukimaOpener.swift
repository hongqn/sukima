import AppKit
import Foundation

/// Lightweight macOS URL & Markdown router for `sukima`.
///
/// - Replaces Hammerspoon/Finicky for intercepting `Cmd+Click` from Rex (or other
///   configured terminals) on GitHub PR/Issue/Markdown URLs, Linear Issue URLs,
///   and local `.md` / `.markdown` files.
/// - Forwards non-work URLs to `browser_bundle` and non-terminal `.md` files to
///   `markdown_app_bundle` (configured in `~/.config/sukima/config.toml`).
/// - Runs as an `LSUIElement` app with no Dock/menu-bar icon and exits after 15s idle.

struct OpenerConfig {
    var browserBundle: String = "com.google.Chrome"
    var markdownAppBundle: String = ""
    var terminalBundles: [String] = ["com.superlogical.rex"]

    static func load() -> OpenerConfig {
        var cfg = OpenerConfig()
        let xdg = ProcessInfo.processInfo.environment["XDG_CONFIG_HOME"] ?? ""
        let path = !xdg.isEmpty
            ? "\(xdg)/sukima/config.toml"
            : "\(NSHomeDirectory())/.config/sukima/config.toml"
        guard let raw = try? String(contentsOfFile: path, encoding: .utf8) else {
            return cfg
        }
        for line in raw.split(separator: "\n") {
            let trimmed = line.split(separator: "#", maxSplits: 1, omittingEmptySubsequences: false).first
                .map { $0.trimmingCharacters(in: .whitespaces) } ?? ""
            if trimmed.isEmpty || trimmed.hasPrefix("[") {
                continue
            }
            guard let eq = trimmed.firstIndex(of: "=") else { continue }
            let key = trimmed[..<eq].trimmingCharacters(in: .whitespaces)
            let val = trimmed[trimmed.index(after: eq)...].trimmingCharacters(in: .whitespaces)
            switch key {
            case "browser_bundle":
                if let s = parseQuoted(val), !s.isEmpty { cfg.browserBundle = s }
            case "markdown_app_bundle":
                if let s = parseQuoted(val) { cfg.markdownAppBundle = s }
            case "terminal_bundles":
                let items = parseStringArray(val)
                if !items.isEmpty { cfg.terminalBundles = items }
            default:
                break
            }
        }
        return cfg
    }

    private static func parseQuoted(_ s: String) -> String? {
        guard s.count >= 2, (s.hasPrefix("\"") && s.hasSuffix("\"")) || (s.hasPrefix("'") && s.hasSuffix("'")) else {
            return nil
        }
        return String(s.dropFirst().dropLast())
    }

    private static func parseStringArray(_ s: String) -> [String] {
        guard s.hasPrefix("[") && s.hasSuffix("]") else { return [] }
        let inner = s.dropFirst().dropLast()
        return inner.split(separator: ",").compactMap { part in
            parseQuoted(part.trimmingCharacters(in: .whitespaces))
        }.filter { !$0.isEmpty }
    }
}

final class AppDelegate: NSObject, NSApplicationDelegate {
    private var idleTimer: Timer?
    private let selfBundleId = Bundle.main.bundleIdentifier ?? "io.github.hongqn.sukima-opener"

    func applicationDidFinishLaunching(_ notification: Notification) {
        bumpIdleTimer()
    }

    func application(_ application: NSApplication, open urls: [URL]) {
        bumpIdleTimer()
        let cfg = OpenerConfig.load()
        let fromTerminal = isTriggeredFromTerminal(cfg.terminalBundles)
        for url in urls {
            handle(url: url, cfg: cfg, fromTerminal: fromTerminal)
        }
    }

    func application(_ sender: NSApplication, openFiles filenames: [String]) {
        let urls = filenames.map { URL(fileURLWithPath: $0) }
        application(sender, open: urls)
        sender.reply(toOpenOrPrint: .success)
    }

    private func bumpIdleTimer() {
        idleTimer?.invalidate()
        idleTimer = Timer.scheduledTimer(withTimeInterval: 15.0, repeats: false) { _ in
            NSApp.terminate(nil)
        }
    }

    private func isTriggeredFromTerminal(_ terminalBundles: [String]) -> Bool {
        if let front = NSWorkspace.shared.frontmostApplication?.bundleIdentifier,
           terminalBundles.contains(front) {
            return true
        }
        // Also inspect Apple Event sender PID if present (keySenderPIDAttr = 'spid').
        if let evt = NSAppleEventManager.shared().currentAppleEvent {
            let pid = evt.attributeDescriptor(forKeyword: AEKeyword(0x73706964))?.int32Value ?? 0
            if pid > 0,
               let sender = NSRunningApplication(processIdentifier: pid)?.bundleIdentifier,
               terminalBundles.contains(sender) {
                return true
            }
        }
        return false
    }

    private func handle(url: URL, cfg: OpenerConfig, fromTerminal: Bool) {
        if url.isFileURL {
            handleFile(url: url, cfg: cfg, fromTerminal: fromTerminal)
            return
        }

        let full = url.absoluteString
        if full.hasSuffix("#sukima-browser") {
            let clean = String(full.dropLast("#sukima-browser".count))
            spawnSukima(["browser", clean])
            return
        }
        if full.hasSuffix("#rex-chrome") {
            let clean = String(full.dropLast("#rex-chrome".count))
            spawnSukima(["browser", clean])
            return
        }

        if isTrackedWorkURL(full) {
            if fromTerminal {
                spawnSukima(["open", full, "--mux", "rex"])
            } else {
                spawnSukima(["browser", full])
            }
            return
        }

        openInFallbackBrowser(url: url, bundleId: cfg.browserBundle)
    }

    private func handleFile(url: URL, cfg: OpenerConfig, fromTerminal: Bool) {
        let ext = url.pathExtension.lowercased()
        let isMd = ext == "md" || ext == "markdown"
        if isMd {
            if fromTerminal {
                spawnSukima(["open", url.path, "--mux", "rex"])
            } else {
                openInFallbackMarkdownApp(url: url, preferredBundleId: cfg.markdownAppBundle)
            }
            return
        }
        // macOS binds `.html`/`.htm` to whichever app is set as Default web browser;
        // forward non-Markdown local files to the configured fallback browser.
        openInFallbackBrowser(url: url, bundleId: cfg.browserBundle)
    }

    private func isTrackedWorkURL(_ url: String) -> Bool {
        let patterns = [
            "^https?://github\\.com/[^/]+/[^/]+/pull/[0-9]+",
            "^https?://github\\.com/[^/]+/[^/]+/issues/[0-9]+",
            "^https?://github\\.com/[^/]+/[^/]+/blob/[^/]+/.+\\.(md|markdown)($|[?#])",
            "^https?://linear\\.app/[^/]+/issue/[A-Za-z][A-Za-z0-9]*-[0-9]+",
        ]
        for pat in patterns {
            if url.range(of: pat, options: [.regularExpression, .caseInsensitive]) != nil {
                return true
            }
        }
        return false
    }

    private func resolveSukimaBin() -> String {
        let home = NSHomeDirectory()
        let candidates = [
            "\(home)/.local/bin/sukima",
            "\(home)/.cargo/bin/sukima",
            "/opt/homebrew/bin/sukima",
            "/usr/local/bin/sukima",
        ]
        let fm = FileManager.default
        for c in candidates where fm.isExecutableFile(atPath: c) {
            return c
        }
        return "/opt/homebrew/bin/sukima"
    }

    private func spawnSukima(_ args: [String]) {
        let proc = Process()
        proc.executableURL = URL(fileURLWithPath: resolveSukimaBin())
        proc.arguments = args
        proc.standardInput = FileHandle.nullDevice
        proc.standardOutput = FileHandle.nullDevice
        proc.standardError = FileHandle.nullDevice
        try? proc.run()
    }

    private func openInFallbackBrowser(url: URL, bundleId: String) {
        let targetId = (bundleId.isEmpty || bundleId == selfBundleId) ? "com.google.Chrome" : bundleId
        if let appURL = NSWorkspace.shared.urlForApplication(withBundleIdentifier: targetId) {
            NSWorkspace.shared.open([url], withApplicationAt: appURL, configuration: NSWorkspace.OpenConfiguration())
            return
        }
        if let safariURL = NSWorkspace.shared.urlForApplication(withBundleIdentifier: "com.apple.Safari") {
            NSWorkspace.shared.open([url], withApplicationAt: safariURL, configuration: NSWorkspace.OpenConfiguration())
        }
    }

    private func openInFallbackMarkdownApp(url: URL, preferredBundleId: String) {
        if !preferredBundleId.isEmpty && preferredBundleId != selfBundleId,
           let appURL = NSWorkspace.shared.urlForApplication(withBundleIdentifier: preferredBundleId) {
            NSWorkspace.shared.open([url], withApplicationAt: appURL, configuration: NSWorkspace.OpenConfiguration())
            return
        }
        for cand in NSWorkspace.shared.urlsForApplications(toOpen: url) {
            let bid = Bundle(url: cand)?.bundleIdentifier ?? ""
            if !bid.isEmpty && bid != selfBundleId {
                NSWorkspace.shared.open([url], withApplicationAt: cand, configuration: NSWorkspace.OpenConfiguration())
                return
            }
        }
        if let te = NSWorkspace.shared.urlForApplication(withBundleIdentifier: "com.apple.TextEdit") {
            NSWorkspace.shared.open([url], withApplicationAt: te, configuration: NSWorkspace.OpenConfiguration())
        }
    }
}

let app = NSApplication.shared
let delegate = AppDelegate()
app.delegate = delegate
app.setActivationPolicy(.accessory)
app.run()
