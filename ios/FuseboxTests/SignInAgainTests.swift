import Foundation
import Testing
@testable import Fusebox

/// The account page's "Sign in again" opens the account in the web dashboard, for the sign-ins
/// the dashboard can redo (ui/app.js `canSignIn`).
@Suite("Sign in again")
struct SignInAgainTests {
    @Test func onlySignInsTheDashboardCanRedoOfferIt() {
        #expect(Account(id: "a", provider: "claude", label: "x").canSignInAgain)
        #expect(Account(id: "a", provider: "codex", label: "x").canSignInAgain)
        #expect(Account(id: "a", provider: "meta", label: "x").canSignInAgain)
        #expect(Account(id: "a", provider: "vertex", label: "x", kind: "service-account").canSignInAgain)
        #expect(!Account(id: "a", provider: "codex", label: "x", kind: "api-key").canSignInAgain)
        #expect(!Account(id: "a", provider: "openai-compat", label: "x", kind: "api-key").canSignInAgain)
        #expect(!Account(id: "a", provider: "gemini", label: "x").canSignInAgain)
        var watched = Account(id: "a", provider: "antigravity", label: "x")
        watched.watch = AccountWatch(state: "ok")
        #expect(!watched.canSignInAgain)
    }

    @Test func dashboardURLPointsAtTheAccount() {
        let server = URL(string: "https://f.example")!
        #expect(DeepLink.dashboardURL(server: server, account: "file:claude-a.json")?.absoluteString
            == "https://f.example/#/accounts/file%3Aclaude-a.json")
        #expect(DeepLink.dashboardURL(server: URL(string: "https://f.example/")!, account: "a b")?.absoluteString
            == "https://f.example/#/accounts/a%20b")
        #expect(DeepLink.dashboardURL(server: URL(string: "https://f.example/#/overview")!, account: "x")?.absoluteString
            == "https://f.example/#/accounts/x")
        // The dashboard reads the id back with decodeURIComponent; the app's own parser agrees.
        #expect(DeepLink.route(path: "#/accounts/file%3Aa%20b%2Bc.json") == .account("file:a b+c.json"))
    }
}
