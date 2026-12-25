import Foundation
import FreefallClient
import FreefallCore
import SwiftUI

/// "Sign in with ChatGPT": runs the bundled brain's `login`, which starts GG
/// Login and opens Codex's own sign-in page. The app never sees a token.
extension AppState {
    /// GET /health on this Mac, no proxy, 2 s. Any failure is "not signed in".
    func readGGLogin(then done: @escaping () -> Void) {
        guard let url = GGLogin.healthURL(baseURL: brainBaseURL(vendor: "gg-login")) else { return done() }
        let config = URLSessionConfiguration.ephemeral
        config.connectionProxyDictionary = [:]
        config.timeoutIntervalForResource = 2
        let session = URLSession(configuration: config)
        var request = URLRequest(url: url)
        request.setValue("1", forHTTPHeaderField: "x-gg-login-client")
        session.dataTask(with: request) { [weak self] data, _, _ in
            let signedIn = data.map(GGLogin.signedInWithChatGPT(health:)) ?? false
            session.finishTasksAndInvalidate()
            DispatchQueue.main.async {
                self?.ggLoginSignedIn = signedIn
                done()
            }
        }.resume()
    }

    func signInWithGGLogin() {
        guard ggLoginSigningIn != .running else { return }
        ggLoginSigningIn = .running
        var cancelled = false
        var timedOut = false
        let p = Process(), out = Pipe()
        p.executableURL = URL(fileURLWithPath: BrainLaunch.nativeBrain(bundlePath: Bundle.main.bundlePath))
        p.arguments = ["login"]
        // No key reaches it, and it does not wait on the app's stdin.
        var env = BrainLaunch.childEnvironment(base: ProcessInfo.processInfo.environment, keys: [:])
        env.removeValue(forKey: "FREEFALL_EXIT_WITH_APP")
        p.environment = env
        p.currentDirectoryURL = FileManager.default.homeDirectoryForCurrentUser
        p.standardInput = FileHandle.nullDevice
        p.standardOutput = out
        p.standardError = out
        do {
            try p.run()
        } catch {
            ggLoginSigningIn = .failed("Could not start the sign-in: \(error.localizedDescription)")
            return
        }
        let timer = DispatchWorkItem {
            timedOut = true
            p.terminate()
        }
        DispatchQueue.main.asyncAfter(deadline: .now() + GGLogin.signInTimeout, execute: timer)
        cancelGGLoginSignIn = {
            cancelled = true
            p.terminate()
        }
        DispatchQueue.global(qos: .userInitiated).async { [weak self] in
            // GG Login gets null pipes of its own, so this ends with `login`.
            let text = String(decoding: out.fileHandleForReading.readDataToEndOfFile(), as: UTF8.self)
            p.waitUntilExit()
            let code = p.terminationStatus
            DispatchQueue.main.async {
                timer.cancel()
                guard let self else { return }
                self.cancelGGLoginSignIn = nil
                let result = GGLogin.result(exitCode: code, output: text, cancelled: cancelled, timedOut: timedOut)
                self.ggLoginSigningIn = result
                if case .done = result { self.useGGLogin() }
            }
        }
    }

    /// The sign-in worked: plan with it. The consent step names OpenAI before
    /// anything is sent.
    func useGGLogin() {
        ggLoginSignedIn = true
        providerPickedForMe = false
        if provider != GGLogin.providerName {
            provider = GGLogin.providerName
            model = BrainLaunch.provider(named: provider).defaultModel
        }
        applyBrainSettings()
    }
}

/// The one sign-in button, what it does and what it answered.
struct GGLoginRow: View {
    @ObservedObject var state: AppState

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            Text(GGLogin.explainer).font(T.callout).foregroundStyle(P.ink2)
                .fixedSize(horizontal: false, vertical: true)
            if state.ggLoginSigningIn == .running {
                HStack(spacing: 8) {
                    ProgressView().controlSize(.small)
                    Text("Signing in. Finish on the page that opens in your browser.").font(T.callout).foregroundStyle(P.ink2)
                    Button("Cancel") { state.cancelGGLoginSignIn?() }.buttonStyle(LinkButton())
                }
            } else {
                Button("Sign in with ChatGPT") { state.signInWithGGLogin() }.buttonStyle(SecondaryButton())
            }
            switch state.ggLoginSigningIn {
            case .done(let line):
                Text(line).font(T.callout).foregroundStyle(P.ink2).fixedSize(horizontal: false, vertical: true)
            case .failed(let why):
                Text(why).font(T.callout).foregroundStyle(P.cutaway).fixedSize(horizontal: false, vertical: true)
                    .textSelection(.enabled)
            case .idle where state.ggLoginSignedIn:
                Text("GG Login is signed in with ChatGPT.").font(T.caption).foregroundStyle(P.ink3)
            default:
                EmptyView()
            }
        }
        .onAppear { state.checkGGLogin {} }
    }
}
