import Foundation
import Testing
@testable import Fusebox

/// Watch-only Antigravity accounts (src/watch.rs): a usage collector reads their quota
/// automatically with Google's own agy CLI. The app says what the dashboard says
/// (ui/app.js `watchState`, `acctSub`, `detWatchHTML`, `subsMeta`).
@Suite("Watch-only accounts")
struct WatchOnlyTests {
    let now = FuseboxDate.parse("2026-12-01T12:00:00Z")!

    private func watched(_ w: AccountWatch, provider: String = "antigravity") -> Account {
        var a = Account(id: "antigravity-user@example.com.json", provider: provider, label: "user@example.com")
        a.watch = w
        return a
    }

    private func ago(_ minutes: Double) -> Date { now.addingTimeInterval(-minutes * 60) }

    // MARK: Decoding

    @Test func decodesTheWatchObject() throws {
        let json = #"""
        {"id":"antigravity-user@example.com.json","provider":"antigravity","label":"user@example.com","kind":"oauth",
         "disabled":false,"quota":{"windows":[{"name":"5h","used":12,"resets_at":"2026-12-01T14:00:00Z"}],"plan_name":"Google AI Ultra"},
         "watch":{"collector_id":"5f0c7a52-3c1e-4f43-9d55-0d6a3f1c2b10","account_key":"antigravity_work","collector_label":"The Dragon","revoked":false,
                  "state":"signed_out","read_at":"2026-12-01T11:57:00Z","received_at":"2026-12-01T11:57:02.123456789Z",
                  "numbers_read_at":"2026-12-01T09:00:00+00:00"}}
        """#
        let a = try JSONDecoder.fusebox.decode(Account.self, from: Data(json.utf8))
        let w = try #require(a.watch)
        #expect(w.collectorID == "5f0c7a52-3c1e-4f43-9d55-0d6a3f1c2b10")
        #expect(w.accountKey == "antigravity_work")
        #expect(w.collectorLabel == "The Dragon")
        #expect(w.revoked == false)
        #expect(w.state == "signed_out")
        #expect(w.readAt == ago(3))
        #expect(w.receivedAt != nil)
        #expect(w.numbersReadAt == ago(180))
        #expect(a.authName == "OAuth")
        #expect(a.metered, "its quota keeps its meters")
        #expect(a.planName == "Ultra")
    }

    @Test func decodesAWatchNotReadYet() throws {
        let json = #"""
        {"id":"a","provider":"antigravity","label":"u","kind":"oauth","disabled":false,
         "watch":{"collector_id":"c","collector_label":null,"revoked":false,"state":null,"read_at":null,
                  "received_at":null,"numbers_read_at":null}}
        """#
        let a = try JSONDecoder.fusebox.decode(Account.self, from: Data(json.utf8))
        let w = try #require(a.watch)
        #expect(w.collectorLabel == nil && w.state == nil && w.readAt == nil)
        #expect(a.watchWhere == "its collector")
        #expect(a.state(now: now).word == "Waiting")
    }

    @Test func otherAccountsHaveNoWatch() throws {
        for a in try decode([Account].self, "accounts") {
            #expect(a.watch == nil)
            #expect(a.authName != "Watch only")
        }
        let json = #"{"id":"a","provider":"antigravity","label":"u","kind":"oauth","disabled":false,"watch":null}"#
        #expect(try JSONDecoder.fusebox.decode(Account.self, from: Data(json.utf8)).watch == nil)
    }

    @Test func aChangedReadingIsAChangedAccount() {
        let before = watched(AccountWatch(state: "ok", readAt: ago(10)))
        var after = before
        after.watch?.readAt = now
        #expect(before != after, "SwiftUI redraws when only the watch changes")
    }

    // MARK: State words, in the dashboard's order

    @Test func stateWordsInOrder() {
        var a = watched(AccountWatch(collectorLabel: "The Dragon", revoked: true, state: "ok", readAt: ago(3)))
        #expect(a.state(now: now) == AccountState(kind: .error, word: "Collector revoked"))

        a.watch?.revoked = false
        a.watch?.state = "signed_out"
        #expect(a.state(now: now) == AccountState(kind: .error, word: "agy signed out"))
        a.watch?.state = nil
        #expect(a.state(now: now) == AccountState(kind: .watch, word: "Waiting", tone: .idle))
        a.watch?.state = "unavailable"
        #expect(a.state(now: now) == AccountState(kind: .watch, word: "No reading", tone: .warn))
        a.watch?.state = "ok"
        a.watch?.readAt = ago(25)
        #expect(a.state(now: now) == AccountState(kind: .watch, word: "Stale", tone: .warn))
        a.watch?.readAt = ago(3)
        #expect(a.state(now: now) == AccountState(kind: .watch, word: "Ready", tone: .ok))
        #expect(a.statusWord(inFlight: 2, now: now) == "Serving 2", "active collector runs show Serving N")
        #expect(a.statusWord(inFlight: 0, now: now) == "Ready")
    }

    @Test func neverDisabledCoolingOrErrorWhileHealthy() {
        var a = watched(AccountWatch(state: "ok", readAt: ago(3)))
        a.disabled = true
        a.cooldowns = ["*": "2026-12-01T13:00:00Z"]
        a.cooldownKinds = ["*": "quota"]
        a.lastError = "invalid_grant"
        let st = a.state(now: now)
        #expect(st.kind == .watch)
        #expect(st.word == "Ready")
    }

    // MARK: The line under the name (account page header)

    @Test func subLine() {
        var a = watched(AccountWatch(collectorLabel: "The Dragon", state: "ok", readAt: ago(3)))
        #expect(a.watchSubtitle(now: now) == "Antigravity · OAuth · read by The Dragon 3m ago")
        a.watch = AccountWatch(collectorLabel: "The Dragon", state: nil)
        #expect(a.watchSubtitle(now: now) == "Antigravity · OAuth · waiting for The Dragon")
        a.watch = AccountWatch(collectorLabel: nil, state: nil)
        #expect(a.watchSubtitle(now: now) == "Antigravity · OAuth · waiting for its collector")
        #expect(Account(id: "c", provider: "claude", label: "u").watchSubtitle(now: now) == nil)
    }

    @Test func rowsKeepTheShortLine() {
        // Overview and Accounts rows: provider · plan, else the auth name; the long line is
        // only in the account page's header.
        var a = watched(AccountWatch(collectorLabel: "The Dragon", state: "ok", readAt: ago(3)))
        #expect(a.subtitle == "Antigravity · OAuth")
        a.quota = Quota(planName: "Google AI Ultra")
        #expect(a.subtitle == "Antigravity · Ultra")
    }

    // MARK: Refresh

    @Test func refreshIsNotOfferedForWatchAccounts() {
        let a = watched(AccountWatch(collectorLabel: "The Dragon", state: "ok", readAt: ago(10)))
        #expect(!a.refreshable)
        // Only subscriptions whose quota Fusebox reads itself have Refresh.
        #expect(Account(id: "c", provider: "claude", label: "u").refreshable)
        #expect(Account(id: "m", provider: "meta", label: "u").refreshable)
        #expect(!Account(id: "g", provider: "antigravity", label: "u").refreshable)
        #expect(!Account(id: "k", provider: "claude", label: "key", kind: "api-key").refreshable)
    }

    // MARK: Quota source panel

    @Test func quotaSourceNotes() {
        var a = watched(AccountWatch(collectorLabel: "The Dragon", state: "ok", readAt: ago(3)))
        #expect(a.watchNotes(now: now).isEmpty)

        a.watch?.state = "signed_out"
        #expect(a.watchNotes(now: now) == [WatchNote("agy on The Dragon has no Google sign-in. Run agy there once and sign in.", .err)])
        a.watch?.state = "unavailable"
        #expect(a.watchNotes(now: now) == [WatchNote("agy on The Dragon gave no quota on its last try. The collector tries again every few minutes.", .warn)])
        a.watch?.state = nil
        #expect(a.watchNotes(now: now) == [WatchNote("Waiting for the first reading. Run the collector on The Dragon with --antigravity-quota.", .plain)])

        a.watch?.revoked = true
        #expect(a.watchNotes(now: now) == [WatchNote("The collector The Dragon was revoked, so its readings are no longer taken.", .err)],
                "a revoked collector's note stands alone")
    }

    // MARK: The overview's count

    @Test func readyCountIncludesHealthyWatchAccounts() {
        let week = QuotaWindow(name: "week", used: 20, resetsAt: now.addingTimeInterval(86400))
        let ready = Account(id: "c", provider: "claude", label: "a", quota: Quota(windows: [week]))
        let cooling = Account(id: "x", provider: "codex", label: "b", cooldowns: ["*": "2026-12-01T13:00:00Z"], cooldownKinds: ["*": "quota"])
        var watching = watched(AccountWatch(state: "ok", readAt: ago(3)))
        watching.quota = Quota(windows: [week])
        var signedOut = watched(AccountWatch(state: "signed_out", readAt: ago(3)))
        signedOut.id = "w2"
        signedOut.quota = Quota(windows: [week])
        let r = [ready, cooling, watching, signedOut].readiness(now: now)
        #expect(r.ready.map(\.id) == ["c", watching.id])
        #expect(r.total == 4)
        #expect([watching].readiness(now: now).ready.count == 1)
        #expect([signedOut].readiness(now: now).ready.isEmpty)
    }

    // MARK: Direct collector requests (T3 Code)

    @Test func t3CodeDirectRequestFormattingMatchesDashboard() throws {
        let json = #"""
        {"id":42,"ts":"2026-12-01T12:00:00Z","client":"t3_code","client_app":"T3 Code","provider":"antigravity",
         "model":"gemini-4-neon-xhigh","account":"digitaljohnpals@gmail.com","routing_reason":"observed_via_collector",
         "transport":"collector","status":200}
        """#
        let r = try JSONDecoder.fusebox.decode(RequestLog.self, from: Data(json.utf8))
        #expect(r.clientName == "T3 Code")
        #expect(r.endpoint == "T3 Code (collector)")
        #expect(r.transportTag == "live")
        #expect(r.reasonText == "Direct")
        #expect(r.whySentence == "Ran directly in T3 Code and was reported by a collector. Fusebox did not route this request.")
    }
}
