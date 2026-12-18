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
import com.digitalpals.fusebox.data.SecureStorage
import com.digitalpals.fusebox.push.PushManager
import com.digitalpals.fusebox.ui.MainScreen
import com.digitalpals.fusebox.ui.adaptive.FoldableState
import com.digitalpals.fusebox.ui.adaptive.LocalFoldableState
import com.digitalpals.fusebox.ui.theme.FuseboxTheme
import org.junit.Assert.assertEquals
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
 * The account page's Sign-in card links to the provider's own subscription page (signed-in
 * accounts) or billing console (API keys), like the web dashboard.
 *
 * Pass `-Dfusebox.screenshots.dir=/abs/path` to save PNG screenshots.
 */
@RunWith(RobolectricTestRunner::class)
@GraphicsMode(GraphicsMode.Mode.NATIVE)
@Config(sdk = [35], application = Application::class, qualifiers = "w412dp-h915dp-night-xhdpi")
class ManageLinkUiTest {

    @get:Rule
    val composeRule = createAndroidComposeRule<ComponentActivity>()

    private val subId = "file:claude-max.json"
    private val keyId = "file:openai-key.json"
    private val kimiKeyId = "file:kimi-key.json"

    private fun accounts(): List<Account> = listOf(
        """{"id":"$subId","provider":"claude","label":"max@signin.example","kind":"oauth","disabled":false,
          "file":"/var/lib/fusebox/auths/claude-max.json"}""",
        """{"id":"$keyId","provider":"codex","label":"OpenAI key","kind":"api-key","disabled":false,
          "file":"/var/lib/fusebox/auths/openai-key.json"}""",
        """{"id":"$kimiKeyId","provider":"kimi","label":"Kimi key","kind":"api-key","disabled":false}""",
    ).map { FuseboxJson.decodeFromString(Account.serializer(), it) }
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
    fun subscriptionOpensTheProvidersPlanPage() {
        show(DeepLink.Account(subId))
        composeRule.onNodeWithText("Opens this account in the web dashboard. Tap Sign in again there.").performScrollTo()
        maybeSaveScreenshot("manage-link-01-claude-subscription-dark")

        composeRule.onNodeWithText("Subscription").assertExists()
        composeRule.onNodeWithText("Manage on claude.ai").performScrollTo().performClick()
        val opened = shadowOf(composeRule.activity).nextStartedActivity
        assertEquals(Intent.ACTION_VIEW, opened.action)
        assertEquals("https://claude.ai/settings/billing", opened.dataString)
    }

    @Test
    fun apiKeyOpensItsBillingConsole() {
        show(DeepLink.Account(keyId))
        composeRule.onNodeWithText("/var/lib/fusebox/auths/openai-key.json").performScrollTo()
        maybeSaveScreenshot("manage-link-02-openai-key-dark")

        composeRule.onNodeWithText("Billing").assertExists()
        composeRule.onNodeWithText("Subscription").assertDoesNotExist()
        composeRule.onNodeWithText("platform.openai.com").performScrollTo().performClick()
        val opened = shadowOf(composeRule.activity).nextStartedActivity
        assertEquals("https://platform.openai.com/settings/organization/billing/overview", opened.dataString)
    }

    @Test
    fun keyWithoutABillingPageHasNoRow() {
        show(DeepLink.Account(kimiKeyId))
        composeRule.onNodeWithText("Method").performScrollTo()
        composeRule.onNodeWithText("Billing").assertDoesNotExist()
        composeRule.onNodeWithText("Manage on kimi.com").assertDoesNotExist()
    }
}
