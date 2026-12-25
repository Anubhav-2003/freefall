import Foundation
import FreefallCore
import SwiftUI

/// A model the signed-in ChatGPT plan offers, as `freefall models` prints it.
struct PlanModel: Codable, Equatable, Identifiable {
    /// The quick one made for screens: a new setup starts on it.
    static let preferred = "gpt-6.1-terra"

    var id: String
    var name: String
    var about: String
}

extension AppState {
    /// The selected provider is a ChatGPT plan, whichever way it signs in.
    var onChatGPTPlan: Bool { [ChatGPTPlan.providerName, GGLogin.providerName].contains(provider) }

    /// The model in use, in words.
    var modelTitle: String {
        if onChatGPTPlan, model.isEmpty || model == "default" { return "Codex default" }
        return planModels.first { $0.id == model }?.name ?? (model.isEmpty ? provider : model)
    }

    /// Ask the plan what it offers. A setup still on "default", which nobody
    /// could see or change, moves to the preferred model once.
    func loadPlanModels() {
        guard onChatGPTPlan, planModels.isEmpty, !loadingPlanModels else { return }
        loadingPlanModels = true
        DispatchQueue.global(qos: .userInitiated).async { [weak self] in
            let p = Process(), out = Pipe()
            p.executableURL = URL(fileURLWithPath: BrainLaunch.nativeBrain(bundlePath: Bundle.main.bundlePath))
            p.arguments = ["models"]
            var env = BrainLaunch.childEnvironment(base: ProcessInfo.processInfo.environment, keys: [:])
            env.removeValue(forKey: "FREEFALL_EXIT_WITH_APP")
            p.environment = env
            p.currentDirectoryURL = FileManager.default.homeDirectoryForCurrentUser
            p.standardInput = FileHandle.nullDevice
            p.standardOutput = out
            p.standardError = FileHandle.nullDevice
            var found: [PlanModel] = []
            if (try? p.run()) != nil {
                DispatchQueue.global().asyncAfter(deadline: .now() + 40) { if p.isRunning { p.terminate() } }
                let data = out.fileHandleForReading.readDataToEndOfFile()
                p.waitUntilExit()
                found = (try? JSONDecoder().decode([PlanModel].self, from: data)) ?? []
            }
            DispatchQueue.main.async {
                guard let self else { return }
                self.loadingPlanModels = false
                self.planModels = found
                if self.onChatGPTPlan, self.model == "default", self.current == nil,
                   !self.defaults.bool(forKey: "planModelChosen"), found.contains(where: { $0.id == PlanModel.preferred }) {
                    self.usePlanModel(PlanModel.preferred)
                }
            }
        }
    }

    func usePlanModel(_ id: String) {
        defaults.set(true, forKey: "planModelChosen")
        guard model != id else { return }
        model = id
        applyBrainSettings()
    }
}

/// The model in use, and a menu of the plan's others.
struct PlanModelMenu: View {
    @ObservedObject var state: AppState

    var body: some View {
        Menu {
            ForEach(state.planModels) { m in
                Button { state.usePlanModel(m.id) } label: {
                    if m.id == state.model { Image(systemName: "checkmark") }
                    Text(m.name)
                    Text(m.about)
                }
            }
            if state.planModels.isEmpty {
                Text(state.loadingPlanModels ? "Loading your plan's models" : "Could not load your plan's models")
                if !state.loadingPlanModels { Button("Try again") { state.loadPlanModels() } }
            }
        } label: {
            Label(state.modelTitle, systemImage: "cpu").font(T.callout)
        }
        .menuStyle(.borderlessButton).fixedSize()
        .disabled(state.current != nil)
        .help(state.current == nil ? "The model that works for you. Click to change it." : "Change the model when this task ends.")
        .accessibilityLabel("Model: \(state.modelTitle)")
        .onAppear { state.loadPlanModels() }
    }
}
