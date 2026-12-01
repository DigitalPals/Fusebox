package com.digitalpals.fusebox

import android.app.Application
import android.graphics.Bitmap
import android.graphics.Canvas
import androidx.activity.ComponentActivity
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.ui.test.assertIsDisplayed
import androidx.compose.ui.test.assertIsEnabled
import androidx.compose.ui.test.assertIsNotEnabled
import androidx.compose.ui.test.junit4.v2.createAndroidComposeRule
import androidx.compose.ui.test.onAllNodesWithText
import androidx.compose.ui.test.onNodeWithContentDescription
import androidx.compose.ui.test.onNodeWithText
import androidx.compose.ui.test.performScrollTo
import androidx.compose.ui.unit.dp
import androidx.test.core.app.ApplicationProvider
import com.digitalpals.fusebox.data.Account
import com.digitalpals.fusebox.data.AppStore
import com.digitalpals.fusebox.data.DeepLink
import com.digitalpals.fusebox.data.DemoFixtures
import com.digitalpals.fusebox.data.FuseboxDate
import com.digitalpals.fusebox.data.FuseboxJson
import com.digitalpals.fusebox.data.SecureStorage
import com.digitalpals.fusebox.push.PushManager
import com.digitalpals.fusebox.ui.MainScreen
import com.digitalpals.fusebox.ui.adaptive.FoldableState
import com.digitalpals.fusebox.ui.adaptive.LocalFoldableState
import com.digitalpals.fusebox.ui.theme.FuseboxTheme
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config
import org.robolectric.annotation.GraphicsMode
import java.io.File
import java.io.FileOutputStream
import java.time.Instant

/**
 * Watch-only Antigravity accounts on the folded (cover) screen: the overview row, and the account
 * page with its Refresh (asks the collector), no on/off switch, and the Quota source card.
 *
 * Pass `-Dfusebox.screenshots.dir=/abs/path` to save PNG screenshots.
 */
@RunWith(RobolectricTestRunner::class)
@GraphicsMode(GraphicsMode.Mode.NATIVE)
@Config(sdk = [35], application = Application::class, qualifiers = "w412dp-h915dp-night-xhdpi")
class WatchAccountUiTest {

    @get:Rule
    val composeRule = createAndroidComposeRule<ComponentActivity>()

    private val watchingId = "file:antigravity-watch.json"
    private val signedOutId = "file:antigravity-watch-2.json"

    private fun watchAccounts(now: Instant): List<Account> {
        fun iso(i: Instant) = FuseboxDate.format(i)
        fun limits(short: Int, week: Int) = """[
          {"id":"antigravity:Gemini Models:5h","name":"Gemini Models · 5h","scope":{"kind":"model_families","value":["gemini-"]},"used_percent":$short,"resets_at":"${iso(now.plusSeconds(3 * 3600))}"},
          {"id":"antigravity:Gemini Models:weekly","name":"Gemini Models · weekly","scope":{"kind":"model_families","value":["gemini-"]},"used_percent":$week,"resets_at":"${iso(now.plusSeconds(4 * 86_400))}"}]"""
        val watching = """{"id":"$watchingId","provider":"antigravity","label":"studio@watch.example","kind":"oauth","disabled":false,
          "watch":{"collector_id":"c1","collector_label":"The Dragon","revoked":false,"state":"ok","read_at":"${iso(now.minusSeconds(180))}",
           "received_at":"${iso(now.minusSeconds(178))}","numbers_read_at":"${iso(now.minusSeconds(180))}","can_read":true,"requested_at":null},
          "quota":{"plan_name":"Google AI Ultra","limits":${limits(35, 62)}}}"""
        val signedOut = """{"id":"$signedOutId","provider":"antigravity","label":"lab@watch.example","kind":"oauth","disabled":false,
          "watch":{"collector_id":"c2","collector_label":"Mac Studio","revoked":false,"state":"signed_out","read_at":"${iso(now.minusSeconds(600))}",
           "received_at":"${iso(now.minusSeconds(598))}","numbers_read_at":"${iso(now.minusSeconds(2 * 3600))}","can_read":false,"requested_at":null},
          "quota":{"plan_name":"Google AI Pro","limits":${limits(10, 48)}}}"""
        return listOf(watching, signedOut).map { FuseboxJson.decodeFromString(Account.serializer(), it) }
    }

    private fun show(link: DeepLink?) {
        val context = ApplicationProvider.getApplicationContext<Application>()
        val storage = SecureStorage(context)
        val store = AppStore(context, storage)
        val push = PushManager(context, storage)
        val bundle = DemoFixtures.build()
        store.loadDemoData(
            overview = bundle.overview,
            accounts = watchAccounts(Instant.now()) + bundle.accounts,
            faults = emptyList(),
            requests = bundle.requests,
            activity = bundle.activity,
        )
        composeRule.setContent {
            FuseboxTheme(darkTheme = true) {
                CompositionLocalProvider(LocalFoldableState provides FoldableState(widthDp = 412.dp, heightDp = 915.dp)) {
                    MainScreen(store = store, pushManager = push, pendingLink = link, onConsumeLink = {})
                }
            }
        }
        composeRule.waitForIdle()
    }

    private fun maybeSaveScreenshot(name: String) {
        val dirPath = System.getProperty("fusebox.screenshots.dir")?.takeIf { it.isNotBlank() } ?: return
        val dir = File(dirPath).apply { mkdirs() }
        composeRule.waitForIdle()
        var saved: Bitmap? = null
        composeRule.runOnUiThread {
            val view = composeRule.activity.window.decorView
            val bmp = Bitmap.createBitmap(view.width.coerceAtLeast(1), view.height.coerceAtLeast(1), Bitmap.Config.ARGB_8888)
            view.draw(Canvas(bmp))
            saved = bmp
        }
        val bmp = saved ?: return
        FileOutputStream(File(dir, "$name.png")).use { bmp.compress(Bitmap.CompressFormat.PNG, 100, it) }
    }

    @Test
    fun overviewShowsWatchStateAndSubLine() {
        show(DeepLink.Overview)
        composeRule.onNodeWithText("studio@watch.example").assertIsDisplayed()
        composeRule.onNodeWithText("Watching").assertIsDisplayed()
        // Rows keep the short line, as the web's overview does; the page has the full one.
        composeRule.onAllNodesWithText("Antigravity · Ultra")[0].assertIsDisplayed()
        composeRule.onNodeWithText("agy signed out").assertIsDisplayed()
        maybeSaveScreenshot("watch-01-folded-overview-dark")
    }

    @Test
    fun accountPageRefreshAsksTheCollectorAndShowsQuotaSource() {
        show(DeepLink.Account(watchingId))
        composeRule.onNodeWithText("Watching").assertIsDisplayed()
        composeRule.onNodeWithContentDescription("Ask The Dragon to read the quota with agy").assertIsDisplayed().assertIsEnabled()
        composeRule.onNodeWithText("Enabled").assertDoesNotExist()
        composeRule.onNodeWithText("Antigravity · Watch only · read by The Dragon 3m ago").assertIsDisplayed()
        composeRule.onNodeWithText("NEW SESSIONS").assertDoesNotExist()
        maybeSaveScreenshot("watch-02-folded-account-dark")

        composeRule.onNodeWithText("QUOTA SOURCE").performScrollTo().assertIsDisplayed()
        composeRule.onNodeWithText("When you press Refresh").assertExists()
        composeRule.onNodeWithText("Watch only").assertExists()
        composeRule.onNodeWithText("Method").performScrollTo()
        maybeSaveScreenshot("watch-03-folded-account-quota-source-dark")
    }

    @Test
    fun signedOutCollectorOfflineTurnsRefreshOff() {
        show(DeepLink.Account(signedOutId))
        composeRule.onNodeWithText("agy signed out").assertIsDisplayed()
        composeRule.onNodeWithContentDescription("Mac Studio can't read the quota now").assertIsNotEnabled()
        maybeSaveScreenshot("watch-04-folded-signed-out-dark")

        composeRule.onNodeWithText("agy on Mac Studio has no Google sign-in. Run agy there once and sign in.").performScrollTo().assertIsDisplayed()
        composeRule.onNodeWithText("Mac Studio can't read the quota now: its collector is offline, or runs without --antigravity-quota.").assertExists()
        composeRule.onNodeWithText("Numbers from").assertExists()
        composeRule.onNodeWithText("Method").performScrollTo()
        maybeSaveScreenshot("watch-05-folded-signed-out-quota-source-dark")
    }
}
