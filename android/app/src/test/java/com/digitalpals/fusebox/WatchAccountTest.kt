package com.digitalpals.fusebox

import com.digitalpals.fusebox.data.Account
import com.digitalpals.fusebox.data.AccountState
import com.digitalpals.fusebox.data.AccountWatch
import com.digitalpals.fusebox.data.AppUiState
import com.digitalpals.fusebox.data.FuseboxDate
import com.digitalpals.fusebox.data.FuseboxJson
import com.digitalpals.fusebox.data.Quota
import com.digitalpals.fusebox.data.QuotaWindow
import com.digitalpals.fusebox.data.WatchNote
import com.digitalpals.fusebox.data.authName
import com.digitalpals.fusebox.data.canRefreshQuota
import com.digitalpals.fusebox.data.isWatch
import com.digitalpals.fusebox.data.metered
import com.digitalpals.fusebox.data.refreshDescription
import com.digitalpals.fusebox.data.refreshLabel
import com.digitalpals.fusebox.data.state
import com.digitalpals.fusebox.data.statusWord
import com.digitalpals.fusebox.data.subtitle
import com.digitalpals.fusebox.data.watchAsked
import com.digitalpals.fusebox.data.watchNotes
import com.digitalpals.fusebox.data.watchReadToast
import com.digitalpals.fusebox.data.watchRefreshOff
import com.digitalpals.fusebox.data.watchRows
import com.digitalpals.fusebox.data.watchSubtitle
import com.digitalpals.fusebox.data.window
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import java.time.Instant
import java.time.ZoneId

/** Watch-only Antigravity accounts: the server's `watch` object and the web dashboard's rules for it. */
class WatchAccountTest {
    private val now = FuseboxDate.parse("2026-11-01T12:00:00Z")!!
    private val utc = ZoneId.of("UTC")

    private fun ago(seconds: Long): Instant = now.minusSeconds(seconds)

    private fun watched(
        state: String? = "ok",
        revoked: Boolean = false,
        canRead: Boolean = true,
        readAt: Instant? = ago(180),
        numbersReadAt: Instant? = readAt,
        requestedAt: Instant? = null,
        label: String? = "The Dragon",
    ) = Account(
        id = "w",
        provider = "antigravity",
        label = "watch@example.com",
        watch = AccountWatch(
            collectorID = "c1",
            collectorLabel = label,
            revoked = revoked,
            state = state,
            readAt = readAt,
            receivedAt = readAt,
            numbersReadAt = numbersReadAt,
            canRead = canRead,
            requestedAt = requestedAt,
        ),
    )

    @Test
    fun decodesWatchPresentAndAbsent() {
        val json = """
        {"id":"w","provider":"antigravity","label":"watch@example.com","kind":"oauth","disabled":false,
         "watch":{"collector_id":"5f0c","collector_label":"The Dragon","revoked":false,"state":"ok",
          "read_at":"2026-11-01T11:57:00Z","received_at":"2026-11-01T11:57:02Z","numbers_read_at":"2026-11-01T11:57:00Z",
          "can_read":true,"requested_at":null},
         "quota":{"plan_name":"Google AI Ultra","limits":[
          {"id":"antigravity:Gemini Models:weekly","name":"Gemini Models · weekly","scope":{"kind":"model_families","value":["gemini-"]},"used_percent":21,"resets_at":"2026-11-08T12:00:00Z"},
          {"id":"antigravity:Gemini Models:5h","name":"Gemini Models · 5h","scope":{"kind":"model_families","value":["gemini-"]},"used_percent":40,"resets_at":"2026-11-01T14:00:00Z"}
         ]}}
        """.trimIndent()
        val a = FuseboxJson.decodeFromString(Account.serializer(), json).normalized()
        assertNotNull(a.watch)
        val w = a.watch!!
        assertTrue(a.isWatch)
        assertEquals("5f0c", w.collectorID)
        assertEquals("The Dragon", w.collectorLabel)
        assertFalse(w.revoked)
        assertEquals("ok", w.state)
        assertEquals(FuseboxDate.parse("2026-11-01T11:57:00Z"), w.readAt)
        assertEquals(FuseboxDate.parse("2026-11-01T11:57:02Z"), w.receivedAt)
        assertEquals(w.readAt, w.numbersReadAt)
        assertTrue(w.canRead)
        assertNull(w.requestedAt)
        assertEquals("Watch only", a.authName)
        // Its quota keeps showing as for any Antigravity account.
        assertTrue(a.metered)
        assertEquals(40.0, a.window(short = true, now = now)!!.used!!, 1e-9)
        assertEquals(21.0, a.window(short = false, now = now)!!.used!!, 1e-9)

        // A collector without a label that hasn't read the account yet.
        val unread = FuseboxJson.decodeFromString(
            Account.serializer(),
            """{"id":"u","provider":"antigravity","label":"u","kind":"oauth","watch":{"collector_id":"5f0c","collector_label":null,"revoked":false,"state":null,"read_at":null,"received_at":null,"numbers_read_at":null,"can_read":false,"requested_at":null}}""",
        )
        assertNotNull(unread.watch)
        assertNull(unread.watch!!.state)
        assertNull(unread.watch!!.readAt)
        assertFalse(unread.watch!!.canRead)
        assertEquals("Antigravity · Watch only · not read yet", unread.watchSubtitle(now))

        // Every other account has no `watch`.
        val plain = FuseboxJson.decodeFromString(Account.serializer(), """{"id":"g","provider":"antigravity","label":"g","kind":"oauth"}""")
        assertNull(plain.watch)
        assertFalse(plain.isWatch)
        assertEquals("OAuth", plain.authName)
    }

    @Test
    fun stateWordsFollowTheWebsOrder() {
        fun check(a: Account, word: String, kind: AccountState.Kind, dot: AccountState.Dot) {
            val st = a.state(now)
            assertEquals(word, st.word)
            assertEquals(word, kind, st.kind)
            assertEquals(word, dot, st.dot)
        }
        check(watched(), "Watching", AccountState.Kind.WATCH, AccountState.Dot.OK)
        check(watched(state = "unavailable"), "No reading", AccountState.Kind.WATCH, AccountState.Dot.WARN)
        check(watched(state = "signed_out"), "agy signed out", AccountState.Kind.ERROR, AccountState.Dot.ERR)
        check(watched(state = null, readAt = null), "Not read yet", AccountState.Kind.WATCH, AccountState.Dot.IDLE)
        // Asked beats the reading's state; revoked beats asked.
        check(watched(state = "signed_out", requestedAt = ago(60)), "Reading…", AccountState.Kind.WATCH, AccountState.Dot.IDLE)
        check(watched(state = null, requestedAt = ago(60)), "Reading…", AccountState.Kind.WATCH, AccountState.Dot.IDLE)
        check(watched(revoked = true, requestedAt = ago(60)), "Collector revoked", AccountState.Kind.ERROR, AccountState.Dot.ERR)
        check(watched(revoked = true, state = "signed_out"), "Collector revoked", AccountState.Kind.ERROR, AccountState.Dot.ERR)
        // An unanswered request lapses after 5 minutes.
        assertTrue(watched(requestedAt = ago(299)).watchAsked(now))
        assertFalse(watched(requestedAt = ago(300)).watchAsked(now))
        check(watched(requestedAt = ago(6 * 60)), "Watching", AccountState.Kind.WATCH, AccountState.Dot.OK)
        check(watched(state = "signed_out", requestedAt = ago(6 * 60)), "agy signed out", AccountState.Kind.ERROR, AccountState.Dot.ERR)

        // Never Disabled, Ready, Cooling, Error or Serving.
        val busy = watched().copy(
            disabled = true,
            cooldowns = mapOf("*" to "2026-11-01T13:00:00Z"),
            cooldownKinds = mapOf("*" to "quota"),
            lastError = "invalid_grant",
        )
        check(busy, "Watching", AccountState.Kind.WATCH, AccountState.Dot.OK)
        assertEquals("Watching", watched().statusWord(inFlight = 2, now = now))
    }

    @Test
    fun subLineSaysWhoReadItAndWhen() {
        assertEquals("Antigravity · Watch only · read by The Dragon 3m ago", watched().watchSubtitle(now))
        assertEquals("Antigravity · Watch only · asking The Dragon to read", watched(requestedAt = ago(30)).watchSubtitle(now))
        assertEquals("Antigravity · Watch only · not read yet", watched(state = null, readAt = null).watchSubtitle(now))
        assertEquals("Antigravity · Watch only · read by its collector 3m ago", watched(label = null).watchSubtitle(now))
        assertEquals("Antigravity · Watch only · read by its collector 3m ago", watched(label = "").watchSubtitle(now))
        // A lapsed request reads as the last reading again.
        assertEquals("Antigravity · Watch only · read by The Dragon 3m ago", watched(requestedAt = ago(5 * 60)).watchSubtitle(now))
        // List rows keep the short line, as the web's overview does: it fits a phone's width.
        assertEquals("Antigravity · Watch only", watched().subtitle(now))
    }

    @Test
    fun refreshAsksTheCollectorAndIsOffWhenItCannot() {
        assertTrue(watched().canRefreshQuota)
        assertTrue(Account(id = "c", provider = "claude", label = "c").canRefreshQuota)
        assertFalse(Account(id = "g", provider = "antigravity", label = "g").canRefreshQuota)
        assertFalse(Account(id = "k", provider = "claude", label = "k", kind = "api-key").canRefreshQuota)

        assertFalse(watched().watchRefreshOff(now))
        assertTrue(watched(canRead = false).watchRefreshOff(now))
        assertTrue(watched(revoked = true).watchRefreshOff(now))
        assertTrue(watched(requestedAt = ago(60)).watchRefreshOff(now))
        assertFalse(watched(requestedAt = ago(6 * 60)).watchRefreshOff(now))
        assertFalse(Account(id = "c", provider = "claude", label = "c").watchRefreshOff(now))

        assertEquals("Refresh", watched().refreshLabel(now))
        assertEquals("Reading…", watched(requestedAt = ago(60)).refreshLabel(now))
        assertEquals("Refresh", Account(id = "c", provider = "claude", label = "c").refreshLabel(now))

        assertEquals("Ask The Dragon to read the quota with agy", watched().refreshDescription(now))
        assertEquals("Asked The Dragon to read the quota", watched(requestedAt = ago(60)).refreshDescription(now))
        assertEquals("The Dragon can't read the quota now", watched(canRead = false).refreshDescription(now))
        assertEquals("its collector can't read the quota now", watched(canRead = false, label = null).refreshDescription(now))

        // The reply's requested_at says whether a read was asked.
        val a = watched()
        assertEquals("Asked The Dragon to read the quota", a.watchReadToast(watched(requestedAt = now)))
        assertEquals("Read less than a minute ago", a.watchReadToast(watched(requestedAt = null)))
        assertEquals("Read less than a minute ago", a.watchReadToast(null))
    }

    @Test
    fun quotaSourceRowsAndNotes() {
        val read = ago(180)
        assertEquals(
            listOf("Collector" to "The Dragon", "Reads" to "When you press Refresh", "Last read" to "11:57 · 3m ago"),
            watched(readAt = read).watchRows(now, utc),
        )
        assertEquals(
            "Numbers from" to "2h ago",
            watched(readAt = read, numbersReadAt = ago(2 * 3600)).watchRows(now, utc).last(),
        )
        assertEquals("Last read" to "Not yet", watched(state = null, readAt = null, numbersReadAt = null).watchRows(now, utc).last())

        fun notes(a: Account) = a.watchNotes(now).map { it.level to it.text }
        val offline = WatchNote.Level.WARN to "The Dragon can't read the quota now: its collector is offline, or runs without --antigravity-quota."
        assertEquals(emptyList<Pair<WatchNote.Level, String>>(), notes(watched()))
        assertEquals(listOf(offline), notes(watched(canRead = false)))
        assertEquals(
            listOf(WatchNote.Level.ERR to "The collector The Dragon was revoked, so its readings are no longer taken."),
            notes(watched(revoked = true, canRead = false)),
        )
        assertEquals(
            listOf(WatchNote.Level.PLAIN to "Asked The Dragon to read the quota. It usually arrives within a minute."),
            notes(watched(requestedAt = ago(30))),
        )
        assertEquals(
            listOf(WatchNote.Level.ERR to "agy on The Dragon has no Google sign-in. Run agy there once and sign in.", offline),
            notes(watched(state = "signed_out", canRead = false)),
        )
        assertEquals(
            listOf(WatchNote.Level.WARN to "agy on The Dragon gave no quota on its last try. Press Refresh to try again."),
            notes(watched(state = "unavailable")),
        )
        assertEquals(
            listOf(WatchNote.Level.PLAIN to "Not read yet. Press Refresh to ask its collector for a reading."),
            notes(watched(state = null, readAt = null, label = null)),
        )
    }

    @Test
    fun readyCountLeavesWatchAccountsOut() {
        val week = listOf(QuotaWindow("week", 30.0, now.plusSeconds(3 * 86_400)))
        val ready = Account(id = "c1", provider = "claude", label = "c1")
        val cooling = Account(
            id = "c2",
            provider = "claude",
            label = "c2",
            cooldowns = mapOf("*" to "2026-11-01T13:00:00Z"),
            cooldownKinds = mapOf("*" to "quota"),
        )
        val watch = watched().copy(quota = Quota(windows = week))
        val off = Account(id = "c3", provider = "codex", label = "c3", disabled = true)
        val st = AppUiState(accounts = listOf(ready, cooling, watch, off))
        // The watch account still shows its meters among the subscriptions...
        assertEquals(listOf("c1", "c2", "w"), st.subscriptions.map { it.id })
        // ...but isn't counted in "N of M ready".
        assertEquals(listOf("c1", "c2"), st.routedSubscriptions.map { it.id })
        assertEquals(1 to 2, st.readyOf(now))
        assertEquals(0 to 0, AppUiState(accounts = listOf(watch)).readyOf(now))
    }
}
