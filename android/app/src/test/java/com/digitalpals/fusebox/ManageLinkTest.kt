package com.digitalpals.fusebox

import com.digitalpals.fusebox.data.Account
import com.digitalpals.fusebox.data.FuseboxJson
import com.digitalpals.fusebox.data.ManageLink
import com.digitalpals.fusebox.data.manageLink
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

/** The account page's Subscription/Billing link follows ui/app.js `manageOf`. */
class ManageLinkTest {

    private fun link(provider: String, kind: String? = null): ManageLink? {
        val k = kind?.let { ""","kind":"$it"""" } ?: ""
        return FuseboxJson.decodeFromString(Account.serializer(), """{"id":"a","provider":"$provider","label":"x"$k}""").manageLink
    }

    @Test
    fun signedInAccountsLinkToTheirSubscription() {
        assertEquals(ManageLink("Subscription", "https://claude.ai/settings/billing", "Manage on claude.ai"), link("claude"))
        assertEquals(ManageLink("Subscription", "https://chatgpt.com/#settings/Account", "Manage on chatgpt.com"), link("codex", "oauth"))
        assertEquals(ManageLink("Subscription", "https://one.google.com/settings", "Manage on Google One"), link("antigravity"))
        assertEquals(ManageLink("Subscription", "https://one.google.com/settings", "Manage on Google One"), link("gemini"))
        assertEquals(ManageLink("Subscription", "https://grok.com/plans", "Manage on grok.com"), link("xai", "device-code"))
        assertEquals(ManageLink("Subscription", "https://www.kimi.com/code/console", "Manage on kimi.com"), link("kimi"))
        assertEquals(ManageLink("Subscription", "https://www.meta.ai/", "Manage on meta.ai"), link("meta"))
        assertEquals(ManageLink("Subscription", "https://windsurf.com/subscription/manage-plan", "Manage on windsurf.com"), link("devin"))
    }

    @Test
    fun keysAndServiceAccountsLinkToBilling() {
        assertEquals(ManageLink("Billing", "https://platform.claude.com/settings/billing", "platform.claude.com"), link("claude", "api-key"))
        assertEquals(
            ManageLink("Billing", "https://platform.openai.com/settings/organization/billing/overview", "platform.openai.com"),
            link("codex", "api-key"),
        )
        assertEquals(ManageLink("Billing", "https://aistudio.google.com/apikey", "Google AI Studio"), link("gemini", "api-key"))
        assertEquals(ManageLink("Billing", "https://console.x.ai/", "console.x.ai"), link("xai", "api-key"))
        assertEquals(ManageLink("Billing", "https://dev.meta.ai/", "dev.meta.ai"), link("meta", "api-key"))
        assertEquals(ManageLink("Billing", "https://console.cloud.google.com/billing", "Google Cloud"), link("vertex", "service-account"))
    }

    @Test
    fun noLinkWithoutAKnownPage() {
        assertNull(link("openai-compat", "api-key"))
        assertNull(link("openai-compat"))
        // A key never falls back to the provider's subscription page.
        assertNull(link("kimi", "api-key"))
        assertNull(link("devin", "api-key"))
    }
}
