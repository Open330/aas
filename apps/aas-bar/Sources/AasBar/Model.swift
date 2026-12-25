import SwiftUI
import AppKit
import Darwin

// MARK: - Wire format (matches `aas usage --json`)

struct UsageResponse: Codable {
    let accounts: [Account]
}

/// On-disk snapshot shown on launch until the user refreshes.
struct CachedUsage: Codable {
    let accounts: [Account]
    let updatedAt: Date
}

struct Account: Codable, Identifiable {
    let provider: String
    let name: String
    let email: String?
    let active: Bool
    let cached: Bool?
    let fetchedAtMs: Int64?
    /// The meters are an older reading that may no longer hold (e.g. re-checks wait out a 429).
    let uncertain: Bool?
    let plan: String?
    let planLabel: String?
    let headline: String
    let error: String?
    let notes: [String]?
    let meters: [Meter]

    init(
        provider: String,
        name: String,
        email: String?,
        active: Bool,
        plan: String?,
        planLabel: String?,
        headline: String,
        error: String?,
        notes: [String]?,
        meters: [Meter],
        cached: Bool? = nil,
        fetchedAtMs: Int64? = nil,
        uncertain: Bool? = nil
    ) {
        self.provider = provider
        self.name = name
        self.email = email
        self.active = active
        self.cached = cached
        self.fetchedAtMs = fetchedAtMs
        self.uncertain = uncertain
        self.plan = plan
        self.planLabel = planLabel
        self.headline = headline
        self.error = error
        self.notes = notes
        self.meters = meters
    }

    var id: String { "\(provider)/\(name)" }

    /// Chip text: the detailed plan ("max · 20x"), base uppercased, suffix kept.
    var planChip: String? {
        let raw = (planLabel ?? plan).flatMap { $0.isEmpty ? nil : $0 }
        guard let raw else { return nil }
        if let dot = raw.firstIndex(of: "·") {
            let base = raw[..<dot].trimmingCharacters(in: .whitespaces).uppercased()
            let suffix = raw[raw.index(after: dot)...].trimmingCharacters(in: .whitespaces)
            return suffix.isEmpty ? base : "\(base) · \(suffix)"
        }
        return raw.uppercased()
    }
}

struct Meter: Codable, Identifiable {
    let label: String
    let usedPct: Double
    let resetMs: Int64?

    var id: String { label }
    var remaining: Double { max(0, min(100, 100 - usedPct)) }

    /// False once the window's reset has passed: `usedPct` then measured an earlier window (a
    /// cached snapshot), so it says nothing about the quota available now.
    func isCurrent(nowMs: Int64 = currentMs()) -> Bool {
        resetMs.map { $0 > nowMs } ?? true
    }
}

func currentMs() -> Int64 { Int64(Date().timeIntervalSince1970 * 1000) }

extension Account {
    /// Lower = more urgent (sorts to the top). Errored accounts first, then by the tightest
    /// remaining quota; meterless accounts (e.g. cursor) sink to the bottom.
    /// Meters from a window that has already reset are unknown, not exhausted.
    var urgency: Double { urgency(nowMs: currentMs()) }

    func urgency(nowMs: Int64) -> Double {
        if error != nil { return -1 }
        return meters.filter { $0.isCurrent(nowMs: nowMs) }.map(\.remaining).min() ?? 200
    }

    /// `uncertain` is what the CLI saw at fetch time, but this app shows a snapshot until the next
    /// refresh. A reading the CLI could not renew (it dates those with "last measured") keeps
    /// aging here, so it turns uncertain at the CLI's ten-minute mark too.
    var isUncertain: Bool {
        if uncertain == true { return true }
        guard cached == true, !meters.isEmpty, let fetchedAtMs,
              notes?.contains(where: { $0.hasPrefix("last measured ") }) == true
        else { return false }
        return Date().timeIntervalSince1970 * 1000 - Double(fetchedAtMs) > 600_000
    }

    /// "measured 1d 14h ago · may have changed" for a reading that may no longer hold.
    var measuredNote: String? {
        guard isUncertain, let fetchedAtMs else { return nil }
        let age = Date().timeIntervalSince1970 * 1000 - Double(fetchedAtMs)
        return "measured \(shortDuration(ms: age)) ago · may have changed"
    }

    /// Representative data for the offline snapshot renderer (see AAS_BAR_SNAPSHOT).
    /// Deliberately out of urgency order to exercise the sort.
    static var samples: [Account] {
        let now = Date().timeIntervalSince1970 * 1000
        func inH(_ h: Double) -> Int64 { Int64(now + h * 3600 * 1000) }
        func m(_ label: String, _ used: Double, _ h: Double) -> Meter { Meter(label: label, usedPct: used, resetMs: inH(h)) }
        return [
            Account(provider: "claude", name: "work@example", email: nil, active: false, plan: "ultra", planLabel: "Ultra", headline: "", error: nil, notes: nil, meters: [m("7d", 100, 77)], cached: true, fetchedAtMs: inH(-38), uncertain: true),
            Account(provider: "claude", name: "k-alex@example", email: nil, active: true, plan: "ultra", planLabel: "Ultra", headline: "", error: nil, notes: nil, meters: [m("5h", 38, 1.5), m("7d", 85, 51)]),
            Account(provider: "claude", name: "alex@corp", email: "alex@corp.example", active: false, plan: "team", planLabel: "team · 5x", headline: "", error: nil, notes: nil, meters: [m("5h", 100, 1.7), m("7d", 98, 4.4)]),
            Account(provider: "codex", name: "personal.codex", email: nil, active: false, plan: "plus", planLabel: "plus", headline: "", error: nil, notes: nil, meters: [m("5h", 5, 4), m("7d", 24, 142)]),
            Account(provider: "codex", name: "j-do.codex", email: nil, active: true, plan: "pro", planLabel: "pro", headline: "", error: nil, notes: nil, meters: [m("5h", 7, 2), m("7d", 93, 16)]),
        ]
    }

    static var largeSamples: [Account] {
        (0..<20).map { index in
            let base = samples[index % samples.count]
            return Account(
                provider: base.provider,
                name: "\(base.name)-\(index)",
                email: base.email,
                active: index == 0,
                plan: base.plan,
                planLabel: base.planLabel,
                headline: base.headline,
                error: base.error,
                notes: base.notes,
                meters: base.meters,
                cached: base.cached,
                fetchedAtMs: base.fetchedAtMs,
                uncertain: base.uncertain
            )
        }
    }
}

// MARK: - Health → color

/// Semantic health, mapped to both SwiftUI and AppKit colors so the popover (SwiftUI) and the
/// menubar image (AppKit) stay in sync.
enum HealthLevel: Equatable {
    case good, warn, bad, none

    var color: Color {
        switch self {
        case .good: return .green
        case .warn: return .orange
        case .bad: return .red
        case .none: return .secondary
        }
    }

    var nsColor: NSColor {
        switch self {
        case .good: return .systemGreen
        case .warn: return .systemOrange
        case .bad: return .systemRed
        case .none: return .secondaryLabelColor
        }
    }
}

func meterLevel(usedPct: Double) -> HealthLevel {
    let remaining = 100 - usedPct
    if remaining < 10 { return .bad }
    if remaining < 30 { return .warn }
    return .good
}

/// What a meter row shows.
struct MeterPresentation: Equatable {
    let text: String
    let level: HealthLevel
    let fill: Double
}

/// A meter whose window already reset measured an earlier one, so it gets a neutral row without a
/// number. An uncertain reading is never shown as settled: neither healthy green nor exhausted red.
func meterPresentation(
    _ meter: Meter, uncertain: Bool = false, nowMs: Int64 = currentMs()
) -> MeterPresentation {
    guard meter.isCurrent(nowMs: nowMs), meter.usedPct.isFinite else {
        return MeterPresentation(text: "—", level: .none, fill: 0)
    }
    return MeterPresentation(
        text: "\(uncertain ? "~" : "")\(Int(meter.usedPct.rounded()))%",
        level: uncertain ? .warn : meterLevel(usedPct: meter.usedPct),
        fill: min(1, meter.usedPct / 100)
    )
}

struct Summary {
    let fraction: Double // menubar ring fill = worst account's *used* share
    let level: HealthLevel
    let text: String
}

/// Roll every account up into the single menubar mark: fill = worst usage, color + text by
/// the tightest remaining quota (an errored account dominates as "needs attention"). An uncertain
/// reading counts, but is marked "~" and on its own turns the mark neither red nor green. Meters
/// whose window already reset are left out: they are neither exhausted nor proof of free quota.
func summarize(_ accounts: [Account], nowMs: Int64 = currentMs()) -> Summary {
    if accounts.isEmpty {
        return Summary(fraction: 0, level: .none, text: "no accounts")
    }
    var worstRemaining = 100.0
    var worstMeasured: Double? // from confirmed readings only
    var sawMeter = false
    var sawError = false
    var sawResetWindow = false
    for account in accounts {
        if account.error != nil { sawError = true }
        for meter in account.meters {
            guard meter.isCurrent(nowMs: nowMs) else {
                sawResetWindow = true
                continue
            }
            worstRemaining = min(worstRemaining, meter.remaining)
            if !account.isUncertain { worstMeasured = min(worstMeasured ?? 100, meter.remaining) }
            sawMeter = true
        }
    }
    let usedFraction = sawMeter ? (100 - worstRemaining) / 100 : 0

    if sawError {
        return Summary(fraction: sawMeter ? usedFraction : 1.0, level: .bad, text: "needs attention")
    }
    if !sawMeter && sawResetWindow {
        return Summary(fraction: 0, level: .none, text: "reset; not measured")
    }
    // The number shown rests on an uncertain reading: nothing confirmed is that low.
    let approximate = sawMeter && worstMeasured.map { worstRemaining < $0 } ?? true
    let level: HealthLevel = (worstMeasured ?? 100) < 10
        ? .bad : (worstRemaining < 30 || approximate ? .warn : .good)
    let approx = approximate ? "~" : ""
    let text = sawMeter ? "worst \(approx)\(Int(worstRemaining.rounded()))% left" : "healthy"
    return Summary(fraction: usedFraction, level: level, text: text)
}

/// When the next shown window resets, i.e. when `summarize` will answer differently on its own.
func nextReset(_ accounts: [Account], nowMs: Int64 = currentMs()) -> Int64? {
    accounts.flatMap(\.meters).compactMap(\.resetMs).filter { $0 > nowMs }.min()
}

func displayProvider(_ id: String) -> String {
    switch id {
    case "claude": return "Claude"
    case "codex": return "Codex"
    case "grok": return "Grok"
    case "zai": return "Z.AI"
    case "cursor": return "Cursor"
    default: return id
    }
}

/// Bundled brand logo (template PNG) for a provider, if present in Resources.
func providerLogo(_ id: String) -> NSImage? {
    let url = Bundle.main.url(forResource: id, withExtension: "png")
        ?? Bundle.module.url(forResource: id, withExtension: "png")
    guard let url,
          let img = NSImage(contentsOf: url) else { return nil }
    img.isTemplate = true
    return img
}

/// SF Symbol fallback when no bundled logo exists for a provider.
func providerSymbol(_ id: String) -> String {
    switch id {
    case "zai": return "z.circle.fill"
    default: return "circle.fill"
    }
}

/// Tint per provider — coral for Anthropic, otherwise the adaptive label color
/// (the real OpenAI / X marks are monochrome).
func providerColor(_ id: String) -> Color {
    switch id {
    case "claude": return Color(red: 0.85, green: 0.47, blue: 0.36) // Anthropic coral
    case "zai": return Color(red: 0.55, green: 0.45, blue: 0.95)
    default: return .primary.opacity(0.85)
    }
}

/// Relative "updated" label, e.g. "just now", "3 min ago", "5 hr ago" — makes stale cache obvious.
func relativeTime(_ date: Date) -> String {
    let seconds = Date().timeIntervalSince(date)
    if seconds < 45 { return "just now" }
    let fmt = RelativeDateTimeFormatter()
    fmt.unitsStyle = .abbreviated
    return fmt.localizedString(for: date, relativeTo: Date())
}

/// "9m", "1h 32m", "3d 5h" — days past 24 hours, as `aas usage` shows them.
func shortDuration(ms: Double) -> String {
    let mins = Int((max(0, ms) / 60000).rounded())
    let (d, h, m) = (mins / 1440, mins % 1440 / 60, mins % 60)
    if d > 0 { return "\(d)d \(h)h" }
    return h > 0 ? "\(h)h \(m)m" : "\(m)m"
}

/// Compact "time left" from an epoch-ms reset, e.g. "1h 32m", "3d 5h", "now".
func shortEta(_ ms: Int64?) -> String? {
    guard let ms = ms else { return nil }
    let now = Date().timeIntervalSince1970 * 1000
    let diff = Double(ms) - now
    if diff <= 0 { return "now" }
    return shortDuration(ms: diff)
}

// MARK: - Model

/// Runs `aas usage --json` on demand (Refresh) plus a one-time bootstrap when nothing is
/// cached, and publishes the parsed accounts. No polling — the usage API is rate-limited.
@MainActor
final class UsageModel: ObservableObject {
    @Published var accounts: [Account] = [] {
        didSet { redrawAtNextReset() }
    }
    @Published var updated: Date?
    @Published var loading = false
    @Published var loadError: String?
    @Published var refreshNotice: String?

    private var started = false
    private var resetTask: Task<Void, Never>?
    private var fetchTask: Task<Void, Never>?
    /// When we last *attempted* a fetch (success or failure). Guards against re-polling the
    /// rate-limited usage API on every incidental trigger — repeated refreshes inside this window
    /// coalesce to the cached snapshot. Complements the CLI's shared on-disk provider backoff.
    private var lastFetchAt: Date?
    private static let minFetchInterval: TimeInterval = 30

    /// On first appearance: show the cached snapshot immediately (no network). Only bootstrap
    /// a fetch if there's nothing cached yet — otherwise we never hit the API on our own; the
    /// user drives it with Refresh. This keeps us from hammering the rate-limited usage API.
    func start() {
        guard !started else { return }
        started = true
        loadCache()
        // A cache (even an empty one) sets `updated`; only bootstrap when we've truly never
        // fetched, so a zero-account user doesn't hit the API on every launch.
        if updated == nil && loadError == nil {
            refresh()
        }
    }

    func refresh() {
        // Coalesce overlapping fetches so two clicks (or click-during-bootstrap) can't spawn
        // two `aas usage` subprocesses that double-hit the rate-limited API. `loading` is set
        // synchronously here (this runs on the main actor) before any await.
        guard !loading else {
            refreshNotice = "Refresh already in progress"
            return
        }
        // Min-interval guard: within `minFetchInterval` of the last attempt, keep showing the
        // cached snapshot instead of re-polling. Usage moves slowly; this stops rapid Refresh /
        // incidental re-opens from re-hitting (and re-arming) the rate-limited endpoint.
        if let last = lastFetchAt, Date().timeIntervalSince(last) < Self.minFetchInterval {
            let remaining = Int(ceil(Self.minFetchInterval - Date().timeIntervalSince(last)))
            refreshNotice = "Refresh available in \(max(1, remaining))s"
            return
        }
        loading = true
        refreshNotice = nil
        fetchTask = Task { [weak self] in
            guard let self else { return }
            await self.fetch()
            self.fetchTask = nil
        }
    }

    /// Nothing polls, so without this the menu bar keeps a full red ring after the window behind it
    /// has reset. Only redraws; it does not ask for usage.
    private func redrawAtNextReset() {
        resetTask?.cancel()
        resetTask = nil
        let now = currentMs()
        guard let reset = nextReset(accounts, nowMs: now) else { return }
        let wait = reset - now + 500
        resetTask = Task { [weak self] in
            try? await Task.sleep(for: .milliseconds(wait))
            guard !Task.isCancelled, let self else { return }
            self.objectWillChange.send()
            self.redrawAtNextReset()
        }
    }

    func cancelRefresh() {
        fetchTask?.cancel()
    }

    private func fetch() async {
        defer { loading = false }
        lastFetchAt = Date() // stamp the attempt (success or failure) before awaiting
        do {
            let data = try await Self.runAas()
            let decoded = try JSONDecoder().decode(UsageResponse.self, from: data)
            accounts = decoded.accounts
            updated = Date()
            loadError = nil
            refreshNotice = nil
            do {
                try saveCache()
            } catch {
                refreshNotice = "Updated, but secure cache write failed"
            }
        } catch is CancellationError {
            loadError = nil
            refreshNotice = "Refresh cancelled"
        } catch {
            loadError = error.localizedDescription
            refreshNotice = accounts.isEmpty ? nil : "Showing cached data"
        }
    }

    // MARK: Cache (survives relaunch; shown until the user hits Refresh)

    private static func cacheURL() throws -> URL {
        let base = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask).first
            ?? URL(fileURLWithPath: NSTemporaryDirectory())
        let dir = base.appendingPathComponent("aas-bar", isDirectory: true)
        try FileManager.default.createDirectory(
            at: dir,
            withIntermediateDirectories: true,
            attributes: [.posixPermissions: 0o700]
        )
        try FileManager.default.setAttributes(
            [.posixPermissions: 0o700],
            ofItemAtPath: dir.path
        )
        return dir.appendingPathComponent("usage-cache.json")
    }

    private func loadCache() {
        guard let url = try? Self.cacheURL(),
              let data = try? Data(contentsOf: url),
              let cached = try? JSONDecoder().decode(CachedUsage.self, from: data)
        else { return }
        accounts = cached.accounts
        updated = cached.updatedAt
    }

    private func saveCache() throws {
        let payload = CachedUsage(accounts: accounts, updatedAt: updated ?? Date())
        let data = try JSONEncoder().encode(payload)
        let url = try Self.cacheURL()
        try data.write(to: url, options: .atomic)
        try FileManager.default.setAttributes(
            [.posixPermissions: 0o600],
            ofItemAtPath: url.path
        )
    }

    /// Locate the `aas` binary: `AAS_BIN` override, then common install dirs, then `PATH`.
    private nonisolated static func aasCommand() -> (url: URL, args: [String]) {
        let env = ProcessInfo.processInfo.environment
        if let override = env["AAS_BIN"], !override.isEmpty {
            return (URL(fileURLWithPath: override), ["usage", "--json"])
        }
        let home = FileManager.default.homeDirectoryForCurrentUser.path
        let candidates = [
            "\(home)/.local/bin/aas",
            "\(home)/bin/aas",
            "\(home)/.cargo/bin/aas",
            "/opt/homebrew/bin/aas",
            "/usr/local/bin/aas",
            "/usr/bin/aas",
        ]
        for path in candidates where FileManager.default.isExecutableFile(atPath: path) {
            return (URL(fileURLWithPath: path), ["usage", "--json"])
        }
        // Fall back to PATH resolution.
        return (URL(fileURLWithPath: "/usr/bin/env"), ["aas", "usage", "--json"])
    }

    private nonisolated static func runAas() async throws -> Data {
        let worker = Task.detached(priority: .userInitiated) {
            try Self.runAasBlocking(timeout: 90)
        }
        return try await withTaskCancellationHandler {
            try await worker.value
        } onCancel: {
            worker.cancel()
        }
    }

    /// Run the CLI with file-backed stdout/stderr so neither pipe can deadlock, and enforce a
    /// total deadline. The detached task's cancellation is checked by the polling loop.
    private nonisolated static func runAasBlocking(timeout: TimeInterval) throws -> Data {
        let (url, args) = aasCommand()
        return try runProcessBlocking(url: url, args: args, timeout: timeout)
    }

    nonisolated static func runProcessBlocking(
        url: URL,
        args: [String],
        timeout: TimeInterval
    ) throws -> Data {
        let temp = FileManager.default.temporaryDirectory
            .appendingPathComponent("aas-bar-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: temp, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: temp) }

        let stdoutURL = temp.appendingPathComponent("stdout")
        let stderrURL = temp.appendingPathComponent("stderr")
        FileManager.default.createFile(atPath: stdoutURL.path, contents: nil)
        FileManager.default.createFile(atPath: stderrURL.path, contents: nil)
        let stdout = try FileHandle(forWritingTo: stdoutURL)
        let stderr = try FileHandle(forWritingTo: stderrURL)
        defer {
            try? stdout.close()
            try? stderr.close()
        }

        let process = Process()
        process.executableURL = url
        process.arguments = args
        process.standardInput = FileHandle.nullDevice
        process.standardOutput = stdout
        process.standardError = stderr
        do {
            try process.run()
        } catch {
            throw NSError(
                domain: "aas", code: -1,
                userInfo: [NSLocalizedDescriptionKey: "couldn't run aas — is it installed? (\(error.localizedDescription))"]
            )
        }

        let deadline = Date().addingTimeInterval(timeout)
        while process.isRunning && Date() < deadline && !Task.isCancelled {
            Thread.sleep(forTimeInterval: 0.05)
        }
        let cancelled = Task.isCancelled
        let timedOut = process.isRunning && Date() >= deadline
        if process.isRunning {
            process.terminate()
            // aas first finishes a login renewal it has started, which can take 20 seconds.
            // Killing it before that would lose the login.
            let grace = Date().addingTimeInterval(25)
            while process.isRunning && Date() < grace {
                Thread.sleep(forTimeInterval: 0.05)
            }
            if process.isRunning {
                kill(process.processIdentifier, SIGKILL)
            }
        }
        process.waitUntilExit()

        if cancelled {
            throw CancellationError()
        }
        if timedOut {
            throw NSError(
                domain: "aas", code: -2,
                userInfo: [NSLocalizedDescriptionKey: "aas usage timed out after \(Int(timeout)) seconds"]
            )
        }

        let data = try Data(contentsOf: stdoutURL)
        if process.terminationStatus != 0 {
            let allError = (try? Data(contentsOf: stderrURL)) ?? Data()
            let errData = Data(allError.suffix(64 * 1024))
            let detail = String(data: errData, encoding: .utf8)?
                .trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
            let suffix = detail.isEmpty ? "" : " — \(detail)"
            throw NSError(
                domain: "aas", code: Int(process.terminationStatus),
                userInfo: [NSLocalizedDescriptionKey: "aas exited with code \(process.terminationStatus)\(suffix)"]
            )
        }
        return data
    }
}
