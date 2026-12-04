package com.digitalpals.fusebox

import com.digitalpals.fusebox.data.Account
import com.digitalpals.fusebox.data.AccountState
import com.digitalpals.fusebox.data.AccountWatch
import com.digitalpals.fusebox.data.AppUiState
import com.digitalpals.fusebox.data.FuseboxDate
import com.digitalpals.fusebox.data.FuseboxJson
import com.digitalpals.fusebox.data.Quota
import com.digitalpals.fusebox.data.QuotaWindow
import com.digitalpals.fusebox.data.RequestLog
import com.digitalpals.fusebox.data.WatchNote
import com.digitalpals.fusebox.data.authName
import com.digitalpals.fusebox.data.canRefreshQuota
import com.digitalpals.fusebox.data.clientName
import com.digitalpals.fusebox.data.endpoint
import com.digitalpals.fusebox.data.isWatch
import com.digitalpals.fusebox.data.metered
import com.digitalpals.fusebox.data.reasonText
import com.digitalpals.fusebox.data.state
import com.digitalpals.fusebox.data.statusWord
import com.digitalpals.fusebox.data.subtitle
import com.digitalpals.fusebox.data.transportTag
import com.digitalpals.fusebox.data.watchNotes
import com.digitalpals.fusebox.data.watchRows
import com.digitalpals.fusebox.data.watchSubtitle
import com.digitalpals.fusebox.data.whySentence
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
        readAt: Instant? = ago(180),
        numbersReadAt: Instant? = readAt,
        label: String? = "The Dragon",
        accountKey: String? = null,
    ) = Account(
        id = "w",
        provider = "antigravity",
        label = "watch@example.com",
        watch = AccountWatch(
            collectorID = "c1",
            accountKey = accountKey,
            collectorLabel = label,
            revoked = revoked,
            state = state,
            readAt = readAt,
            receivedAt = readAt,
            numbersReadAt = numbersReadAt,
        ),
    )

    @Test
    fun decodesWatchPresentAndAbsent() {
        val json = """
        {"id":"w","provider":"antigravity","label":"watch@example.com","kind":"oauth","disabled":false,
         "watch":{"collector_id":"5f0c","account_key":"antigravity_work","collector_label":"The Dragon","revoked":false,"state":"ok",
          "read_at":"2026-11-01T11:57:00Z","received_at":"2026-11-01T11:57:02Z","numbers_read_at":"2026-11-01T11:57:00Z"},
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
        assertEquals("antigravity_work", w.accountKey)
        assertEquals("The Dragon", w.collectorLabel)
        assertFalse(w.revoked)
        assertEquals("ok", w.state)
        assertEquals(FuseboxDate.parse("2026-11-01T11:57:00Z"), w.readAt)
        assertEquals(FuseboxDate.parse("2026-11-01T11:57:02Z"), w.receivedAt)
        assertEquals(w.readAt, w.numbersReadAt)
        assertEquals("OAuth", a.authName)
        // Its quota keeps showing as for any Antigravity account.
        assertTrue(a.metered)
        assertEquals(40.0, a.window(short = true, now = now)!!.used!!, 1e-9)
        assertEquals(21.0, a.window(short = false, now = now)!!.used!!, 1e-9)

        // A collector without a label that hasn't read the account yet.
        val unread = FuseboxJson.decodeFromString(
            Account.serializer(),
            """{"id":"u","provider":"antigravity","label":"u","kind":"oauth","watch":{"collector_id":"5f0c","collector_label":null,"revoked":false,"state":null,"read_at":null,"received_at":null,"numbers_read_at":null}}""",
        )
        assertNotNull(unread.watch)
        assertNull(unread.watch!!.state)
        assertNull(unread.watch!!.readAt)
        assertEquals("Antigravity · OAuth · waiting for its collector", unread.watchSubtitle(now))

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
        check(watched(), "Ready", AccountState.Kind.WATCH, AccountState.Dot.OK)
        check(watched(readAt = ago(25 * 60)), "Stale", AccountState.Kind.WATCH, AccountState.Dot.WARN)
        check(watched(state = "unavailable"), "No reading", AccountState.Kind.WATCH, AccountState.Dot.WARN)
        check(watched(state = "signed_out"), "agy signed out", AccountState.Kind.ERROR, AccountState.Dot.ERR)
        check(watched(state = null, readAt = null), "Waiting", AccountState.Kind.WATCH, AccountState.Dot.IDLE)
        check(watched(revoked = true, state = "signed_out"), "Collector revoked", AccountState.Kind.ERROR, AccountState.Dot.ERR)

        // Never Disabled, Cooling, or Error while healthy; lights up as Serving N when active runs exist.
        val busy = watched().copy(
            disabled = true,
            cooldowns = mapOf("*" to "2026-11-01T13:00:00Z"),
            cooldownKinds = mapOf("*" to "quota"),
            lastError = "invalid_grant",
        )
        check(busy, "Ready", AccountState.Kind.WATCH, AccountState.Dot.OK)
        assertEquals("Serving 2", watched().statusWord(inFlight = 2, now = now))
        assertEquals("Ready", watched().statusWord(inFlight = 0, now = now))
    }

    @Test
    fun subLineSaysWhoReadItAndWhen() {
        assertEquals("Antigravity · OAuth · read by The Dragon 3m ago", watched().watchSubtitle(now))
        assertEquals("Antigravity · OAuth · waiting for The Dragon", watched(state = null, readAt = null).watchSubtitle(now))
        assertEquals("Antigravity · OAuth · waiting for its collector", watched(state = null, readAt = null, label = null).watchSubtitle(now))
        assertEquals("Antigravity · OAuth · read by its collector 3m ago", watched(label = null).watchSubtitle(now))
        assertEquals("Antigravity · OAuth · read by its collector 3m ago", watched(label = "").watchSubtitle(now))
        // List rows keep the short line, matching other OAuth accounts.
        assertEquals("Antigravity · OAuth", watched().subtitle(now))
    }

    @Test
    fun refreshIsNotOfferedForWatchOnlyAccounts() {
        assertFalse(watched().canRefreshQuota)
        assertTrue(Account(id = "c", provider = "claude", label = "c").canRefreshQuota)
        assertFalse(Account(id = "g", provider = "antigravity", label = "g").canRefreshQuota)
        assertFalse(Account(id = "k", provider = "claude", label = "k", kind = "api-key").canRefreshQuota)
    }

    @Test
    fun quotaSourceRowsAndNotes() {
        val read = ago(180)
        assertEquals(
            listOf("Collector" to "The Dragon", "Last read" to "11:57 · 3m ago"),
            watched(readAt = read, accountKey = "antigravity").watchRows(now, utc),
        )
        assertEquals(
            listOf("Collector" to "The Dragon", "Instance" to "antigravity_work", "Last read" to "11:57 · 3m ago"),
            watched(readAt = read, accountKey = "antigravity_work").watchRows(now, utc),
        )
        assertEquals(
            "Numbers from" to "2h ago",
            watched(readAt = read, numbersReadAt = ago(2 * 3600)).watchRows(now, utc).last(),
        )
        assertEquals("Last read" to "Not yet", watched(state = null, readAt = null, numbersReadAt = null).watchRows(now, utc).last())

        fun notes(a: Account) = a.watchNotes(now).map { it.level to it.text }
        assertEquals(emptyList<Pair<WatchNote.Level, String>>(), notes(watched()))
        assertEquals(
            listOf(WatchNote.Level.ERR to "The collector The Dragon was revoked, so its readings are no longer taken."),
            notes(watched(revoked = true)),
        )
        assertEquals(
            listOf(WatchNote.Level.ERR to "agy on The Dragon has no Google sign-in. Run agy there once and sign in."),
            notes(watched(state = "signed_out")),
        )
        assertEquals(
            listOf(WatchNote.Level.WARN to "agy on The Dragon gave no quota on its last try. The collector tries again every few minutes."),
            notes(watched(state = "unavailable")),
        )
        assertEquals(
            listOf(WatchNote.Level.PLAIN to "Waiting for the first reading. Run the collector on its collector with --antigravity-quota."),
            notes(watched(state = null, readAt = null, label = null)),
        )
    }

    @Test
    fun readyCountIncludesHealthyWatchAccounts() {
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
        val signedOut = watched(state = "signed_out").copy(id = "w2", quota = Quota(windows = week))
        val off = Account(id = "c3", provider = "codex", label = "c3", disabled = true)
        val st = AppUiState(accounts = listOf(ready, cooling, watch, signedOut, off))
        assertEquals(listOf("c1", "c2", "w", "w2"), st.subscriptions.map { it.id })
        assertEquals(2 to 4, st.readyOf(now))
        assertEquals(1 to 1, AppUiState(accounts = listOf(watch)).readyOf(now))
        assertEquals(0 to 1, AppUiState(accounts = listOf(signedOut)).readyOf(now))
    }

    @Test
    fun t3CodeDirectRequestFormattingMatchesDashboard() {
        val req = RequestLog(
            id = 42,
            ts = now,
            client = "t3_code",
            clientApp = "T3 Code",
            provider = "antigravity",
            model = "gemini-4-neon-xhigh",
            account = "digitaljohnpals@gmail.com",
            routingReason = "observed_via_collector",
            transport = "collector",
            status = 200,
        )
        assertEquals("T3 Code", req.clientName)
        assertEquals("T3 Code (collector)", req.endpoint)
        assertEquals("live", req.transportTag)
        assertEquals("Direct", req.reasonText)
        assertEquals(
            "Ran directly in T3 Code and was reported by a collector. Fusebox did not route this request.",
            req.whySentence,
        )
    }
}
