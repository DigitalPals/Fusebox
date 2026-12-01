import Foundation
import Testing
@testable import Fusebox

/// Watch-only Antigravity accounts (src/watch.rs): a usage collector reads their quota with
/// Google's own agy CLI when someone presses Refresh. The app says what the dashboard says
/// (ui/app.js `watchState`, `acctSub`, `watchRefreshOff`, `detWatchHTML`, `subsMeta`).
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
         "watch":{"collector_id":"5f0c7a52-3c1e-4f43-9d55-0d6a3f1c2b10","collector_label":"The Dragon","revoked":false,
                  "state":"signed_out","read_at":"2026-12-01T11:57:00Z","received_at":"2026-12-01T11:57:02.123456789Z",
                  "numbers_read_at":"2026-12-01T09:00:00+00:00","can_read":true,"requested_at":null}}
        """#
        let a = try JSONDecoder.fusebox.decode(Account.self, from: Data(json.utf8))
        let w = try #require(a.watch)
        #expect(w.collectorID == "5f0c7a52-3c1e-4f43-9d55-0d6a3f1c2b10")
        #expect(w.collectorLabel == "The Dragon")
        #expect(w.revoked == false)
        #expect(w.state == "signed_out")
        #expect(w.readAt == ago(3))
        #expect(w.receivedAt != nil)
        #expect(w.numbersReadAt == ago(180))
        #expect(w.canRead == true)
        #expect(w.requestedAt == nil)
        #expect(a.authName == "Watch only")
        #expect(a.metered, "its quota keeps its meters")
        #expect(a.planName == "Ultra")
    }

    @Test func decodesAWatchNotReadYet() throws {
        let json = #"""
        {"id":"a","provider":"antigravity","label":"u","kind":"oauth","disabled":false,
         "watch":{"collector_id":"c","collector_label":null,"revoked":false,"state":null,"read_at":null,
                  "received_at":null,"numbers_read_at":null,"can_read":false,"requested_at":null}}
        """#
        let a = try JSONDecoder.fusebox.decode(Account.self, from: Data(json.utf8))
        let w = try #require(a.watch)
        #expect(w.collectorLabel == nil && w.state == nil && w.readAt == nil && w.canRead == false)
        #expect(a.watchWhere == "its collector")
        #expect(a.state(now: now).word == "Not read yet")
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
        after.watch?.requestedAt = now
        #expect(before != after, "SwiftUI redraws when only the watch changes")
    }

    // MARK: State words, in the dashboard's order

    @Test func stateWordsInOrder() {
        // Revoked beats everything, even a read that was asked.
        var a = watched(AccountWatch(collectorLabel: "The Dragon", revoked: true, state: "ok", readAt: ago(3), requestedAt: ago(1)))
        #expect(a.state(now: now) == AccountState(kind: .error, word: "Collector revoked"))

        // A read asked less than five minutes ago beats how the last one went.
        a.watch?.revoked = false
        a.watch?.state = "signed_out"
        #expect(a.state(now: now) == AccountState(kind: .watch, word: "Reading…", tone: .idle))
        #expect(a.statusWord(now: now) == "Reading…")
        // …and lapses after five minutes.
        a.watch?.requestedAt = ago(5.1)
        #expect(a.state(now: now) == AccountState(kind: .error, word: "agy signed out"))
        #expect(!a.watchAsked(now: now))

        a.watch?.requestedAt = nil
        a.watch?.state = nil
        #expect(a.state(now: now) == AccountState(kind: .watch, word: "Not read yet", tone: .idle))
        a.watch?.state = "unavailable"
        #expect(a.state(now: now) == AccountState(kind: .watch, word: "No reading", tone: .warn))
        a.watch?.state = "ok"
        #expect(a.state(now: now) == AccountState(kind: .watch, word: "Watching", tone: .ok))
        #expect(a.statusWord(inFlight: 2, now: now) == "Watching", "never Serving")
    }

    @Test func neverDisabledCoolingOrReady() {
        var a = watched(AccountWatch(state: "ok", readAt: ago(3)))
        a.disabled = true
        a.cooldowns = ["*": "2026-12-01T13:00:00Z"]
        a.cooldownKinds = ["*": "quota"]
        a.lastError = "invalid_grant"
        let st = a.state(now: now)
        #expect(st.kind == .watch)
        #expect(st.word == "Watching")
    }

    // MARK: The line under the name (account page header)

    @Test func subLine() {
        var a = watched(AccountWatch(collectorLabel: "The Dragon", state: "ok", readAt: ago(3)))
        #expect(a.watchSubtitle(now: now) == "Antigravity · Watch only · read by The Dragon 3m ago")
        a.watch?.requestedAt = ago(0.5)
        #expect(a.watchSubtitle(now: now) == "Antigravity · Watch only · asking The Dragon to read")
        a.watch = AccountWatch(collectorLabel: nil, state: nil)
        #expect(a.watchSubtitle(now: now) == "Antigravity · Watch only · not read yet")
        a.watch?.requestedAt = ago(1)
        #expect(a.watchSubtitle(now: now) == "Antigravity · Watch only · asking its collector to read")
        #expect(Account(id: "c", provider: "claude", label: "u").watchSubtitle(now: now) == nil)
    }

    @Test func rowsKeepTheShortLine() {
        // Overview and Accounts rows: provider · plan, else the auth name; the long line is
        // only in the account page's header.
        var a = watched(AccountWatch(collectorLabel: "The Dragon", state: "ok", readAt: ago(3)))
        #expect(a.subtitle == "Antigravity · Watch only")
        a.quota = Quota(planName: "Google AI Ultra")
        #expect(a.subtitle == "Antigravity · Ultra")
    }

    // MARK: Refresh

    @Test func refreshIsOfferedAndSwitchedOff() {
        var a = watched(AccountWatch(collectorLabel: "The Dragon", state: "ok", readAt: ago(10), canRead: true))
        #expect(a.refreshable)
        #expect(!a.refreshOff(now: now))
        #expect(a.refreshHint(now: now) == "Ask The Dragon to read the quota with agy")

        a.watch?.requestedAt = ago(1)
        #expect(a.refreshOff(now: now), "off while a read is asked")
        #expect(a.refreshHint(now: now) == "Asked The Dragon to read the quota")
        a.watch?.requestedAt = ago(6)
        #expect(!a.refreshOff(now: now), "on again once the request lapsed")

        a.watch?.canRead = false
        #expect(a.refreshOff(now: now))
        #expect(a.refreshHint(now: now) == "The Dragon can't read the quota now")

        a.watch?.canRead = true
        a.watch?.revoked = true
        #expect(a.refreshOff(now: now))

        // Only subscriptions whose quota Fusebox reads have Refresh otherwise.
        #expect(Account(id: "c", provider: "claude", label: "u").refreshable)
        #expect(Account(id: "m", provider: "meta", label: "u").refreshable)
        #expect(!Account(id: "g", provider: "antigravity", label: "u").refreshable)
        #expect(!Account(id: "k", provider: "claude", label: "key", kind: "api-key").refreshable)
        #expect(!Account(id: "c", provider: "claude", label: "u").refreshOff(now: now))
    }

    @Test func readReply() {
        var a = watched(AccountWatch(collectorLabel: "The Dragon", state: "ok", readAt: ago(0.5), requestedAt: nil))
        #expect(a.watchReadReply == "Read less than a minute ago")
        a.watch?.requestedAt = now
        #expect(a.watchReadReply == "Asked The Dragon to read the quota")
    }

    // MARK: Quota source panel

    @Test func quotaSourceNotes() {
        let offline = WatchNote("The Dragon can't read the quota now: its collector is offline, or runs without --antigravity-quota.", .warn)
        var a = watched(AccountWatch(collectorLabel: "The Dragon", state: "ok", readAt: ago(3), canRead: true))
        #expect(a.watchNotes(now: now).isEmpty)
        a.watch?.canRead = false
        #expect(a.watchNotes(now: now) == [offline])

        a.watch?.state = "signed_out"
        #expect(a.watchNotes(now: now) == [WatchNote("agy on The Dragon has no Google sign-in. Run agy there once and sign in.", .err), offline])
        a.watch?.state = "unavailable"
        #expect(a.watchNotes(now: now) == [WatchNote("agy on The Dragon gave no quota on its last try. Press Refresh to try again.", .warn), offline])
        a.watch?.state = nil
        a.watch?.canRead = true
        #expect(a.watchNotes(now: now) == [WatchNote("Not read yet. Press Refresh to ask The Dragon for a reading.", .plain)])

        a.watch?.requestedAt = ago(1)
        #expect(a.watchNotes(now: now) == [WatchNote("Asked The Dragon to read the quota. It usually arrives within a minute.", .plain)])

        a.watch?.revoked = true
        a.watch?.canRead = false
        #expect(a.watchNotes(now: now) == [WatchNote("The collector The Dragon was revoked, so its readings are no longer taken.", .err)],
                "a revoked collector's note stands alone")
    }

    // MARK: The overview's count

    @Test func readyCountLeavesWatchAccountsOut() {
        let week = QuotaWindow(name: "week", used: 20, resetsAt: now.addingTimeInterval(86400))
        let ready = Account(id: "c", provider: "claude", label: "a", quota: Quota(windows: [week]))
        let cooling = Account(id: "x", provider: "codex", label: "b", cooldowns: ["*": "2026-12-01T13:00:00Z"], cooldownKinds: ["*": "quota"])
        var watching = watched(AccountWatch(state: "ok", readAt: ago(3)))
        watching.quota = Quota(windows: [week])
        let r = [ready, cooling, watching].readiness(now: now)
        #expect(r.ready.map(\.id) == ["c"])
        #expect(r.total == 2, "5 of 6 ready never counts a watch-only account")
        #expect([watching].readiness(now: now).total == 0)
    }
}
