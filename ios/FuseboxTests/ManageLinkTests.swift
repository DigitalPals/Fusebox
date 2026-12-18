import Foundation
import Testing
@testable import Fusebox

/// The account page's Subscription/Billing row links to the provider's own page, as the web
/// dashboard's Sign-in card does (ui/app.js `MANAGE`, `manageOf`, `manageRowHTML`).
@Suite("Manage at the provider")
struct ManageLinkTests {
    private func link(_ provider: String, _ kind: String = "oauth") -> ManageLink? {
        Account(id: "a", provider: provider, label: "x", kind: kind).manageLink
    }

    @Test func signedInAccountsLinkToTheirSubscription() {
        #expect(link("claude") == ManageLink(label: "Subscription", url: URL(string: "https://claude.ai/settings/billing")!,
                                             text: "Manage on claude.ai"))
        #expect(link("codex")?.url.absoluteString == "https://chatgpt.com/#settings/Account")
        #expect(link("antigravity")?.text == "Manage on Google One")
        #expect(link("kimi", "device-code")?.label == "Subscription")
        #expect(link("kimi", "device-code")?.url.absoluteString == "https://www.kimi.com/code/console")
        #expect(link("devin")?.text == "Manage on windsurf.com")
    }

    @Test func keysAndServiceAccountsLinkToBilling() {
        #expect(link("claude", "api-key") == ManageLink(label: "Billing",
            url: URL(string: "https://platform.claude.com/settings/billing")!, text: "platform.claude.com"))
        #expect(link("codex", "api-key")?.url.absoluteString
            == "https://platform.openai.com/settings/organization/billing/overview")
        #expect(link("gemini", "api-key")?.text == "Google AI Studio")
        #expect(link("xai", "api-key")?.text == "console.x.ai")
        #expect(link("meta", "api-key")?.text == "dev.meta.ai")
        #expect(link("vertex", "service-account") == ManageLink(label: "Billing",
            url: URL(string: "https://console.cloud.google.com/billing")!, text: "Google Cloud"))
    }

    @Test func noRowWithoutAKnownPage() {
        #expect(link("openai-compat", "api-key") == nil)
        #expect(link("kimi", "api-key") == nil)
        #expect(link("devin", "api-key") == nil)
        #expect(link("someone-new") == nil)
    }
}
