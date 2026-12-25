import Foundation

/// GG Login (github.com/corridor/gg-login) runs on this Mac and keeps the
/// user's Codex signed in and locked down; the brain plans through it with the
/// user's ChatGPT plan. The sign-in itself is the brain's `login` command
/// (clients/native/src/login.rs). Pure logic here; only the sign-in state is
/// ever read.
public enum GGLogin {
    public static let providerName = "GG Login"
    public static let defaultBaseURL = "http://127.0.0.1:5180"
    public static let explainer =
        "Uses your ChatGPT plan through GG Login on this Mac, with no API key. Screenshots and your words go to OpenAI. It needs Node.js and Codex."
    /// Start, then the browser sign-in (GG Login waits 11 minutes for it).
    public static let signInTimeout: TimeInterval = 13 * 60

    public enum SignIn: Equatable, Sendable {
        case idle
        case running
        case done(String)
        case failed(String)
    }

    /// The health check's address, only on this Mac: GG Login trusts its computer.
    public static func healthURL(baseURL: String?) -> URL? {
        let base = (baseURL ?? defaultBaseURL).trimmingCharacters(in: CharacterSet(charactersIn: "/ "))
        guard let url = URL(string: base + "/health"), let host = url.host, Disclosure.isLoopback(host: host)
        else { return nil }
        return url
    }

    /// `GET /health` says a GG Login that answers about pictures, signed in with ChatGPT.
    public static func signedInWithChatGPT(health: Data) -> Bool {
        guard let v = try? JSONSerialization.jsonObject(with: health) as? [String: Any],
              v["name"] as? String == "gg-login", (v["can"] as? [String])?.contains("ask") == true,
              let codex = (v["clis"] as? [String: Any])?["codex"] as? [String: Any] else { return false }
        return codex["signed_in"] as? String == "chatgpt"
    }

    /// What `login` printed, as one line for the app.
    public static func result(exitCode: Int32?, output: String, cancelled: Bool, timedOut: Bool) -> SignIn {
        if cancelled { return .failed("Sign-in cancelled.") }
        if timedOut { return .failed("Sign-in took too long, so it stopped. Try again.") }
        let lines = output.split(whereSeparator: \.isNewline).map { $0.trimmingCharacters(in: .whitespaces) }
            .filter { !$0.isEmpty }
        if exitCode == 0 {
            return .done(lines.last { $0.hasPrefix("Signed in") } ?? "Signed in with ChatGPT.")
        }
        let why = (lines.last ?? "Sign-in did not finish. Try again.")
            .replacingOccurrences(of: "run `freefall login`", with: "press Sign in with ChatGPT")
        return .failed(String(why.prefix(300)))
    }
}
