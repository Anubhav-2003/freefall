import AppKit
import AVFoundation
import FreefallClient
import FreefallCore
import SwiftUI

/// The three grants of this app as they are now, each with the button that
/// fixes it: the window a request that lacks one opens, and Settings > Permissions.
struct PermissionsView: View {
    @ObservedObject var state: AppState
    /// In its own window: a title and margins.
    var window = false
    @StateObject private var perms = PermissionsModel()
    @StateObject private var mic = MicrophonePermission()
    @ViewState private var note: String?

    private var screen: Bool { perms.screen || state.currentPermissions().screenRecordingWorks }
    private var allOn: Bool { screen && perms.accessibility && mic.status == .authorized }

    var body: some View {
        if window {
            VStack(alignment: .leading, spacing: 0) {
                Text(allOn ? "Freefall is ready" : "Freefall needs your permission")
                    .font(T.title).foregroundStyle(P.ink).padding([.horizontal, .top], 20)
                form
            }
            .frame(width: 500, height: 480)
            .tint(P.canopy)
        } else {
            form
        }
    }

    private var form: some View {
        Form {
            Section {
                row("Screen Recording", "See your screen, so it knows where to click.", on: screen,
                    service: "ScreenCapture") { PermissionsModel.open("Privacy_ScreenCapture") }
                row(ControlPermission.name(), "Press buttons and type for you.", on: perms.accessibility,
                    service: "Accessibility") { PermissionsModel.open("Privacy_Accessibility") }
                if let how = ControlPermission.note() {
                    Text(how).font(T.callout).foregroundStyle(P.ink2)
                }
                row("Microphone", "Hear you while you hold the talk keys.", on: mic.status == .authorized,
                    button: mic.status == .notDetermined ? "Allow" : "Open Settings", service: nil) {
                    Task { await mic.resolve { PermissionsModel.open("Privacy_Microphone") } }
                }
                .disabled(mic.requesting)
            }
            Section {
                LabeledContent {
                    Button("Restart Freefall") { restart() }
                } label: {
                    Text("Turned one on, and it still shows off here?")
                    Text("macOS applies some of these only after a restart.").font(T.callout).foregroundStyle(P.ink2)
                }
                if let note { Text(note).font(T.callout).foregroundStyle(P.ink2) }
            }
        }
        .formStyle(.grouped)
        .onAppear { perms.poll() }
        .onDisappear { perms.stopPolling() }
        .onReceive(NotificationCenter.default.publisher(for: NSApplication.didBecomeActiveNotification)) { _ in mic.refresh() }
    }

    private func row(_ name: String, _ why: String, on: Bool, button: String = "Open Settings", service: String?,
                     action: @escaping () -> Void) -> some View {
        LabeledContent {
            HStack {
                if on {
                    Label("On", systemImage: "checkmark.circle.fill").foregroundStyle(P.landed)
                } else {
                    if let service {
                        Button("Already on?") { forget(service, name: name, then: action) }
                            .buttonStyle(.link)
                            .help("macOS can keep the entry of an older copy of Freefall. This removes that entry, "
                                + "then asks again for this copy.")
                    }
                    Button(button, action: action).buttonStyle(.borderedProminent)
                }
            }
        } label: {
            Text(name)
            Text(why).font(T.callout).foregroundStyle(P.ink2)
        }
    }

    /// Drops this app's own entry for `service`, which can belong to an older
    /// copy, and asks again. Only ever turns a permission off.
    private func forget(_ service: String, name: String, then ask: @escaping () -> Void) {
        guard let id = Bundle.main.bundleIdentifier else { return }
        let p = Process()
        p.executableURL = URL(fileURLWithPath: "/usr/bin/tccutil")
        p.arguments = ["reset", service, id]
        p.standardOutput = FileHandle.nullDevice
        p.standardError = FileHandle.nullDevice
        p.terminationHandler = { done in
            let ok = done.terminationStatus == 0
            DispatchQueue.main.async {
                note = ok ? "Removed the old \(name) entry. Turn Freefall on in the list that just opened."
                    : "macOS did not remove the old entry. In System Settings, select Freefall, remove it with -, then add it with +."
                ask()
            }
        }
        do { try p.run() } catch { ask() }
    }

    /// Opens again once this process has exited, as an update does.
    private func restart() {
        let p = Process()
        p.executableURL = URL(fileURLWithPath: "/bin/sh")
        p.arguments = ["-c", "while kill -0 \"$1\" 2>/dev/null; do sleep 0.2; done; /usr/bin/open \"$2\"", "sh",
                       String(ProcessInfo.processInfo.processIdentifier), Bundle.main.bundlePath]
        do {
            try p.run()
            NSApp.terminate(nil)
        } catch {
            note = "Could not restart. Quit Freefall and open it again."
        }
    }
}
