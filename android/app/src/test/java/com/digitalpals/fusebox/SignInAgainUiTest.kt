package com.digitalpals.fusebox

import android.app.Application
import android.content.Intent
import android.graphics.Bitmap
import android.graphics.Canvas
import androidx.activity.ComponentActivity
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.ui.test.junit4.v2.createAndroidComposeRule
import androidx.compose.ui.test.onNodeWithText
import androidx.compose.ui.test.performClick
import androidx.compose.ui.test.performScrollTo
import androidx.compose.ui.unit.dp
import androidx.test.core.app.ApplicationProvider
import com.digitalpals.fusebox.data.Account
import com.digitalpals.fusebox.data.AppStore
import com.digitalpals.fusebox.data.DeepLink
import com.digitalpals.fusebox.data.DemoFixtures
import com.digitalpals.fusebox.data.FuseboxJson
import com.digitalpals.fusebox.data.canSignInAgain
import com.digitalpals.fusebox.data.SecureStorage
import com.digitalpals.fusebox.push.PushManager
import com.digitalpals.fusebox.ui.MainScreen
import com.digitalpals.fusebox.ui.adaptive.FoldableState
import com.digitalpals.fusebox.ui.adaptive.LocalFoldableState
import com.digitalpals.fusebox.ui.theme.FuseboxTheme
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import org.robolectric.annotation.GraphicsMode
import java.io.File
import java.io.FileOutputStream

/**
 * The account page's Sign-in card offers "Sign in again", which opens that account in the web
 * dashboard (the app has no sign-in flow of its own). API keys have no such button.
 *
 * Pass `-Dfusebox.screenshots.dir=/abs/path` to save PNG screenshots.
 */
@RunWith(RobolectricTestRunner::class)
@GraphicsMode(GraphicsMode.Mode.NATIVE)
@Config(sdk = [35], application = Application::class, qualifiers = "w412dp-h915dp-night-xhdpi")
class SignInAgainUiTest {

    @get:Rule
    val composeRule = createAndroidComposeRule<ComponentActivity>()

    private val expiredId = "file:claude-expired.json"
    private val keyId = "file:anthropic-key.json"

    private fun accounts(): List<Account> {
        val expired = """{"id":"$expiredId","provider":"claude","label":"lapsed@signin.example","kind":"oauth","disabled":false,
          "file":"/var/lib/fusebox/auths/claude-expired.json","expires_at":"2026-12-01T09:00:00Z",
          "last_error":"token refresh failed: invalid_grant (refresh token expired)"}"""
        val key = """{"id":"$keyId","provider":"claude","label":"Anthropic key","kind":"api-key","disabled":false}"""
        return listOf(expired, key).map { FuseboxJson.decodeFromString(Account.serializer(), it) }
    }

    private fun show(link: DeepLink) {
        val context = ApplicationProvider.getApplicationContext<Application>()
        val storage = SecureStorage(context)
        val store = AppStore(context, storage)
        val push = PushManager(context, storage)
        val bundle = DemoFixtures.build()
        store.loadDemoData(
            overview = bundle.overview,
            accounts = accounts() + bundle.accounts,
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
    fun expiredSubscriptionOpensItsDashboardPage() {
        show(DeepLink.Account(expiredId))
        composeRule.onNodeWithText("Opens this account in the web dashboard. Tap Sign in again there.").performScrollTo()
        maybeSaveScreenshot("signin-again-01-expired-claude-dark")

        composeRule.onNodeWithText("Sign in again").performScrollTo().performClick()
        val opened = shadowOf(composeRule.activity).nextStartedActivity
        assertEquals(Intent.ACTION_VIEW, opened.action)
        assertEquals("https://fusebox.demo.ts.net/#/accounts/file%3Aclaude-expired.json", opened.dataString)
    }

    @Test
    fun apiKeyHasNoSignInAgain() {
        show(DeepLink.Account(keyId))
        composeRule.onNodeWithText("Method").performScrollTo()
        maybeSaveScreenshot("signin-again-02-api-key-dark")
        composeRule.onNodeWithText("Sign in again").assertDoesNotExist()
    }

    @Test
    fun onlySignInsTheDashboardCanRedoOfferIt() {
        fun acct(json: String) = FuseboxJson.decodeFromString(Account.serializer(), json)
        assertTrue(acct("""{"id":"a","provider":"codex","label":"x"}""").canSignInAgain)
        assertTrue(acct("""{"id":"a","provider":"meta","label":"x"}""").canSignInAgain)
        assertTrue(acct("""{"id":"a","provider":"vertex","label":"x","kind":"service-account"}""").canSignInAgain)
        assertFalse(acct("""{"id":"a","provider":"codex","label":"x","kind":"api-key"}""").canSignInAgain)
        assertFalse(acct("""{"id":"a","provider":"openai-compat","label":"x","kind":"api-key"}""").canSignInAgain)
        assertFalse(acct("""{"id":"a","provider":"gemini","label":"x"}""").canSignInAgain)
        assertFalse(acct("""{"id":"a","provider":"antigravity","label":"x","watch":{"collector_id":"c1","revoked":false}}""").canSignInAgain)
    }

    @Test
    fun dashboardLinkEncodesTheIdLikeTheDashboard() {
        assertEquals("https://f.example/#/accounts/file%3Aclaude-a.json", DeepLink.dashboardAccountUrl("https://f.example", "file:claude-a.json"))
        assertEquals("https://f.example/#/accounts/a%20b(1)", DeepLink.dashboardAccountUrl("https://f.example/", "a b(1)"))
        assertEquals("https://f.example/#/accounts/x", DeepLink.dashboardAccountUrl("https://f.example/#/overview", "x"))
        // The dashboard reads the id back with decodeURIComponent: the app's own parser agrees.
        assertEquals(DeepLink.Account("file:a b+c.json"), DeepLink.routePath("#/accounts/file%3Aa%20b%2Bc.json"))
    }
}
