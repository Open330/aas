import XCTest
@testable import AasBar

final class ModelTests: XCTestCase {
    func testUsageJSONContractAcceptsNotesAndMeters() throws {
        let json = #"{"accounts":[{"provider":"grok","name":"work","email":null,"active":true,"cached":true,"fetchedAtMs":123,"plan":"team","planLabel":"TEAM","headline":"Grok team","error":null,"notes":["rate remaining req=3 tok=9"],"meters":[{"label":"credits","usedPct":25.0,"resetMs":null}]}]}"#
        let decoded = try JSONDecoder().decode(UsageResponse.self, from: Data(json.utf8))

        XCTAssertEqual(decoded.accounts.count, 1)
        XCTAssertEqual(decoded.accounts[0].id, "grok/work")
        XCTAssertEqual(decoded.accounts[0].meters[0].remaining, 75)
        XCTAssertEqual(decoded.accounts[0].cached, true)
        XCTAssertEqual(decoded.accounts[0].fetchedAtMs, 123)
        XCTAssertEqual(decoded.accounts[0].notes, ["rate remaining req=3 tok=9"])
    }

    func testSummaryMakesErrorsVisibleEvenWithoutMeters() {
        let account = Account(
            provider: "grok",
            name: "revoked",
            email: nil,
            active: false,
            plan: nil,
            planLabel: nil,
            headline: "Grok",
            error: "401 unauthorized",
            notes: nil,
            meters: []
        )

        let summary = summarize([account])
        XCTAssertEqual(summary.level, .bad)
        XCTAssertEqual(summary.text, "needs attention")
        XCTAssertEqual(summary.fraction, 1)
    }

    func testUncertainReadingIsMarkedAndDoesNotTurnTheSummaryRed() {
        func account(_ used: Double, uncertain: Bool) -> Account {
            Account(
                provider: "claude", name: "a", email: nil, active: false, plan: nil, planLabel: nil,
                headline: "", error: nil, notes: nil,
                meters: [Meter(label: "7d", usedPct: used, resetMs: nil)],
                cached: uncertain,
                fetchedAtMs: Int64(Date().timeIntervalSince1970 * 1000) - 38 * 3_600_000,
                uncertain: uncertain
            )
        }
        let old = account(100, uncertain: true)
        XCTAssertEqual(old.measuredNote, "measured 1d 14h ago · may have changed")
        XCTAssertNil(account(100, uncertain: false).measuredNote)
        XCTAssertEqual(summarize([old, account(29, uncertain: false)]).text, "worst ~0% left")
        XCTAssertEqual(summarize([old, account(29, uncertain: false)]).level, .warn)
        // A confirmed reading still raises the alarm beside an uncertain one.
        XCTAssertEqual(summarize([old, account(95, uncertain: false)]).level, .bad)
        XCTAssertEqual(summarize([account(100, uncertain: false)]).text, "worst 0% left")
    }

    func testSummaryOfOnlyUncertainReadingsIsNeverHealthyGreen() {
        for (used, text) in [(0.0, "worst ~100% left"), (20.0, "worst ~80% left")] {
            let account = Account(
                provider: "claude", name: "a", email: nil, active: false, plan: nil, planLabel: nil,
                headline: "", error: nil, notes: nil,
                meters: [Meter(label: "7d", usedPct: used, resetMs: nil)],
                cached: true, fetchedAtMs: 0, uncertain: true
            )
            XCTAssertEqual(summarize([account]).level, .warn)
            XCTAssertEqual(summarize([account]).text, text)
        }
        // Without any meter there is nothing to doubt.
        let meterless = Account(
            provider: "cursor", name: "a", email: nil, active: false, plan: nil, planLabel: nil,
            headline: "", error: nil, notes: nil, meters: []
        )
        XCTAssertEqual(summarize([meterless]).level, .good)
        XCTAssertEqual(summarize([meterless]).text, "healthy")
    }

    func testAHeldReadingKeepsAgingInTheSavedSnapshot() {
        func account(ageMinutes: Int64, notes: [String]) -> Account {
            Account(
                provider: "claude", name: "a", email: nil, active: false, plan: nil, planLabel: nil,
                headline: "", error: nil, notes: notes,
                meters: [Meter(label: "7d", usedPct: 100, resetMs: nil)],
                cached: true,
                fetchedAtMs: Int64(Date().timeIntervalSince1970 * 1000) - ageMinutes * 60_000,
                uncertain: false
            )
        }
        let held = ["last measured Dec 22, 10:54 AM (8m ago)"]
        XCTAssertFalse(account(ageMinutes: 8, notes: held).isUncertain)
        XCTAssertTrue(account(ageMinutes: 48 * 60, notes: held).isUncertain)
        // An ordinary cached reading was current at the refresh the header dates.
        XCTAssertFalse(account(ageMinutes: 48 * 60, notes: []).isUncertain)
    }

    func testResetTimesPastADayAreShownInDays() {
        func eta(_ minutes: Double) -> String? {
            // A little slack keeps the rounding stable while the test runs.
            shortEta(Int64(Date().timeIntervalSince1970 * 1000 + (minutes + 0.25) * 60_000))
        }
        XCTAssertEqual(eta(9), "9m")
        XCTAssertEqual(eta(7 * 60 + 59), "7h 59m")
        XCTAssertEqual(eta(77 * 60 + 10), "3d 5h")
        XCTAssertEqual(eta(165 * 60 + 10), "6d 21h")
        XCTAssertEqual(eta(-1), "now")
        XCTAssertNil(shortEta(nil))
    }

    func testMeterThresholdsAndSummaryUseTightestQuota() {
        XCTAssertEqual(meterLevel(usedPct: 69), .good)
        XCTAssertEqual(meterLevel(usedPct: 71), .warn)
        XCTAssertEqual(meterLevel(usedPct: 91), .bad)

        let accounts = Account.samples
        let summary = summarize(accounts)
        XCTAssertEqual(summary.level, .bad)
        XCTAssertTrue(summary.text.contains("0% left"))
        XCTAssertEqual(Set(Account.largeSamples.map(\.id)).count, 20)
    }

    func testProcessRunnerCapturesOutputAndCannotDeadlockOnLargeStderr() throws {
        let data = try UsageModel.runProcessBlocking(
            url: URL(fileURLWithPath: "/bin/sh"),
            args: ["-c", "head -c 1048576 /dev/zero >&2; printf ok"],
            timeout: 5
        )
        XCTAssertEqual(String(decoding: data, as: UTF8.self), "ok")
    }

    func testProcessRunnerTerminatesAtDeadline() {
        let started = Date()
        XCTAssertThrowsError(try UsageModel.runProcessBlocking(
            url: URL(fileURLWithPath: "/bin/sh"),
            args: ["-c", "sleep 10"],
            timeout: 0.1
        )) { error in
            XCTAssertTrue(error.localizedDescription.contains("timed out"))
        }
        XCTAssertLessThan(Date().timeIntervalSince(started), 3)
    }

    func testProcessRunnerRespondsToTaskCancellation() async {
        let task = Task.detached {
            try UsageModel.runProcessBlocking(
                url: URL(fileURLWithPath: "/bin/sh"),
                args: ["-c", "sleep 10"],
                timeout: 20
            )
        }
        try? await Task.sleep(for: .milliseconds(100))
        let started = Date()
        task.cancel()
        do {
            _ = try await task.value
            XCTFail("cancelled process unexpectedly succeeded")
        } catch is CancellationError {
            XCTAssertLessThan(Date().timeIntervalSince(started), 3)
        } catch {
            XCTFail("expected CancellationError, got \(error)")
        }
    }

    func testProcessRunnerReturnsBoundedNonzeroDiagnostics() {
        XCTAssertThrowsError(try UsageModel.runProcessBlocking(
            url: URL(fileURLWithPath: "/bin/sh"),
            args: ["-c", "printf denied >&2; exit 7"],
            timeout: 5
        )) { error in
            XCTAssertTrue(error.localizedDescription.contains("code 7"))
            XCTAssertTrue(error.localizedDescription.contains("denied"))
        }
    }

    // MARK: Windows that reset after they were measured (synthetic fixtures)

    private let now: Int64 = 2_000_000_000_000
    private let hour: Int64 = 3_600_000

    private func account(_ meters: [Meter], uncertain: Bool = false, error: String? = nil) -> Account {
        Account(
            provider: "claude", name: "a", email: nil, active: false, plan: nil, planLabel: nil,
            headline: "", error: error, notes: nil, meters: meters,
            cached: true, fetchedAtMs: now - 2 * hour, uncertain: uncertain
        )
    }

    func testAWindowThatAlreadyResetIsNeitherExhaustedNorAvailable() {
        // Exactly at the reset counts as passed.
        for reset in [now - hour, now] {
            for uncertain in [false, true] {
                let weekly = account([Meter(label: "7d", usedPct: 100, resetMs: reset)], uncertain: uncertain)
                let summary = summarize([weekly], nowMs: now)
                XCTAssertEqual(summary.text, "reset; not measured")
                XCTAssertEqual(summary.level, .none)
                XCTAssertEqual(summary.fraction, 0)
                XCTAssertEqual(weekly.urgency(nowMs: now), 200)
            }
        }
        let current = account([Meter(label: "7d", usedPct: 95, resetMs: now + 1)])
        XCTAssertEqual(summarize([current], nowMs: now).level, .bad)
    }

    func testTheNextResetIsTheEarliestOneStillAhead() {
        let accounts = [
            account([
                Meter(label: "5h", usedPct: 100, resetMs: now),
                Meter(label: "7d", usedPct: 40, resetMs: now + 24 * hour),
            ]),
            account([Meter(label: "5h", usedPct: 10, resetMs: now + hour)]),
            account([Meter(label: "credits", usedPct: 10, resetMs: nil)]),
        ]
        XCTAssertEqual(nextReset(accounts, nowMs: now), now + hour)
        XCTAssertNil(nextReset(accounts, nowMs: now + 24 * hour))
    }

    func testAPartlyResetAccountIsJudgedByItsCurrentWindowsOnly() {
        let mixed = account([
            Meter(label: "5h", usedPct: 100, resetMs: now - hour),
            Meter(label: "7d", usedPct: 40, resetMs: now + 24 * hour),
        ])
        let summary = summarize([mixed], nowMs: now)
        XCTAssertEqual(summary.text, "worst 60% left")
        XCTAssertEqual(summary.fraction, 0.4, accuracy: 1e-9)
        XCTAssertEqual(summary.level, .good)
        XCTAssertEqual(mixed.urgency(nowMs: now), 60)
    }

    func testAConfirmedReadingFromAPastWindowDoesNotSettleAnUncertainOne() {
        let passed = account([Meter(label: "7d", usedPct: 100, resetMs: now - hour)])
        let uncertain = account([Meter(label: "7d", usedPct: 80, resetMs: now + hour)], uncertain: true)
        let summary = summarize([passed, uncertain], nowMs: now)
        XCTAssertEqual(summary.text, "worst ~20% left")
        XCTAssertEqual(summary.level, .warn)
    }

    func testAnErrorBesideAPastWindowStillNeedsAttention() {
        let failed = account([Meter(label: "7d", usedPct: 100, resetMs: now - hour)], error: "network error")
        let summary = summarize([failed], nowMs: now)
        XCTAssertEqual(summary.level, .bad)
        XCTAssertEqual(summary.text, "needs attention")
        XCTAssertEqual(failed.urgency(nowMs: now), -1)
    }

    func testMeterRowsAreNeutralAfterAResetAndKeepCurrentValues() {
        func shown(_ used: Double, _ reset: Int64?, uncertain: Bool = false) -> MeterPresentation {
            meterPresentation(Meter(label: "7d", usedPct: used, resetMs: reset), uncertain: uncertain, nowMs: now)
        }
        let neutral = MeterPresentation(text: "—", level: .none, fill: 0)
        XCTAssertEqual(shown(100, now - hour), neutral)
        XCTAssertEqual(shown(100, now), neutral)
        XCTAssertEqual(shown(100, now - hour, uncertain: true), neutral)
        XCTAssertEqual(shown(.nan, nil), neutral)
        // Current windows, and meters without a reset time, keep their meaning, including 0 and 100.
        XCTAssertEqual(shown(75, now + 1), MeterPresentation(text: "75%", level: .warn, fill: 0.75))
        XCTAssertEqual(shown(0, nil), MeterPresentation(text: "0%", level: .good, fill: 0))
        XCTAssertEqual(shown(100, now + hour), MeterPresentation(text: "100%", level: .bad, fill: 1))
        // An uncertain reading is approximate and amber, whatever its value.
        XCTAssertEqual(shown(100, now + hour, uncertain: true), MeterPresentation(text: "~100%", level: .warn, fill: 1))
        XCTAssertEqual(shown(0, nil, uncertain: true), MeterPresentation(text: "~0%", level: .warn, fill: 0))
    }
}
