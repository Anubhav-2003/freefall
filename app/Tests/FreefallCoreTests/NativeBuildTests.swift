import Foundation
import Testing
@testable import FreefallCore

struct NativeBuildTests {
    let app = "/Applications/Freefall.app"
    var brain: String { BrainLaunch.nativeBrain(bundlePath: app) }

    @Test func aBundleWithTheNativeBrainNeverRunsPython() throws {
        let serve = try BrainLaunch.command(
            install: .init(python: "/venv/bin/python", root: "/repo"), bundlePath: app, uvCandidates: ["/bin/uv"],
            host: "127.0.0.1", port: 8771, providerSpec: "gg-login:default", extraArguments: ["--stt-language", "fr"],
            exists: { _ in true })
        #expect(serve.executable == brain && serve.native && serve.bundled)
        #expect(serve.arguments == ["serve", "--host", "127.0.0.1", "--port", "8771", "--app-provider",
                                    "gg-login:default", "--stt-language", "fr"])
        let notes = try BrainLaunch.pythonCommand(AppNotes.listArguments, install: nil, bundlePath: app,
                                                  uvCandidates: [], exists: { $0 == brain })
        #expect(notes.arguments == ["notes", "--json", "list"])
        #expect(UpdateCheck.Runner(command: notes).prefix.isEmpty)
        #expect(BrainLaunch.isNativeBuild(bundlePath: app, exists: { $0 == brain }))
    }

    @Test func ggLoginIsTheFirstNoKeyChoiceAndNamesOpenAI() {
        #expect(BrainLaunch.providers.first { $0.keyAccount == nil }?.name == GGLogin.providerName)
        #expect(BrainLaunch.spec(provider: GGLogin.providerName, model: "") == "gg-login:default")
        #expect(Disclosure.recipients(provider: GGLogin.providerName, model: "default", liveProvider: nil,
                                      openAIKey: false) == ["OpenAI"])
        let pick = ModelChoice.firstWorking(keySaved: { _ in false }, chatgpt: .chatgpt, ggLogin: true,
                                            ollamaModels: [])
        #expect(pick.provider == GGLogin.providerName && pick.model == "default")
    }

    @Test func onlyAChatGPTSignInCountsAndOnlyOnThisMac() {
        func health(_ signedIn: String) -> Data {
            Data(#"{"name":"gg-login","can":["ask"],"clis":{"codex":{"found":true,"signed_in":"\#(signedIn)"}}}"#.utf8)
        }
        #expect(GGLogin.signedInWithChatGPT(health: health("chatgpt")))
        #expect(!GGLogin.signedInWithChatGPT(health: health("api_key")))
        #expect(GGLogin.healthURL(baseURL: nil)?.absoluteString == "http://127.0.0.1:5180/health")
        #expect(GGLogin.healthURL(baseURL: "http://gpu.lan:5180") == nil)
    }

    @Test func theSignInResultIsOneLine() {
        let ok = "Opening...\nSigned in with ChatGPT through GG Login 0.6.0.\nTry it: freefall --mode guide\n"
        #expect(GGLogin.result(exitCode: 0, output: ok, cancelled: false, timedOut: false)
                == .done("Signed in with ChatGPT through GG Login 0.6.0."))
        #expect(GGLogin.result(exitCode: 1, output: "Install Codex, then run `freefall login` again.\n",
                               cancelled: false, timedOut: false)
                == .failed("Install Codex, then press Sign in with ChatGPT again."))
    }
}
