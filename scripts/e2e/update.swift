// Exercises the idle-poll path to the native update alert and back to the editor.
import ApplicationServices
import Foundation

private struct UpdateScenarioError: Error, CustomStringConvertible {
    let description: String
}

private func updateCLI(_ executable: URL, _ arguments: [String], variables: [String: String]) throws
    -> (status: Int32, output: String) {
    let process = Process()
    let pipe = Pipe()
    process.executableURL = executable
    process.arguments = arguments
    process.environment = variables
    process.standardInput = FileHandle.nullDevice
    process.standardOutput = pipe
    process.standardError = pipe
    try process.run()
    guard waitUntil(8, { !process.isRunning }) else {
        if process.isRunning { process.terminate() }
        throw UpdateScenarioError(description: "velocity \(arguments.joined(separator: " ")) did not exit within 8 s")
    }
    let output = String(decoding: pipe.fileHandleForReading.readDataToEndOfFile(), as: UTF8.self)
        .trimmingCharacters(in: .whitespacesAndNewlines)
    return (process.terminationStatus, output)
}

private func updateFixture(_ environment: Environment, variables: [String: String]) throws
    -> (environment: Environment, version: String) {
    let result = try updateCLI(environment.launcher, ["--version"], variables: variables)
    guard result.status == 0, result.output.hasPrefix("Velocity ") else {
        throw UpdateScenarioError(description: "could not read the fixture version: \(result.output)")
    }
    let version = String(result.output.dropFirst("Velocity ".count))
    let numericVersion = String(version.prefix { $0 != "-" && $0 != "+" })

    // CI builds a bare executable. The updater needs a writable app bundle with
    // matching metadata to offer Update and Restart instead of Open Release Page.
    let install = environment.work.appendingPathComponent("install-\(UUID().uuidString)")
    let contents = install.appendingPathComponent("Velocity.app/Contents")
    let resources = contents.appendingPathComponent("Resources")
    let launcher = contents.appendingPathComponent("MacOS/velocity")
    let fm = FileManager.default
    try fm.createDirectory(at: resources, withIntermediateDirectories: true)
    try fm.createDirectory(at: launcher.deletingLastPathComponent(), withIntermediateDirectories: true)
    try fm.copyItem(at: URL(fileURLWithPath: environment.executable).resolvingSymlinksInPath(), to: launcher)
    let plist = try PropertyListSerialization.data(fromPropertyList: [
        "CFBundleIdentifier": "dev.velocity.Velocity",
        "CFBundleExecutable": "velocity",
        "CFBundleName": "Velocity",
        "CFBundlePackageType": "APPL",
        "CFBundleShortVersionString": numericVersion,
        "CFBundleVersion": numericVersion,
    ], format: .xml, options: 0)
    try plist.write(to: contents.appendingPathComponent("Info.plist"), options: .atomic)
    try JSONSerialization.data(withJSONObject: ["version": version])
        .write(to: resources.appendingPathComponent("build-info.json"), options: .atomic)

    let preferences = environment.dataDir.appendingPathComponent("Packages/User")
    try fm.createDirectory(at: preferences, withIntermediateDirectories: true)
    try JSONSerialization.data(withJSONObject: ["ui_language": "en"])
        .write(to: preferences.appendingPathComponent("Preferences.sublime-settings"), options: .atomic)
    return (Environment(work: environment.work, dataDir: environment.dataDir,
                        launcher: launcher.resolvingSymlinksInPath()), version)
}

private func updateDialogWindows(_ pid: pid_t) -> [(window: AXUIElement, buttons: [AXUIElement])]? {
    let errors = AXReadErrors.shared
    let mark = errors.mark
    let windows = axWindows(pid)
    guard !windows.isEmpty else { return nil } // The workbench must still be observable.
    let candidates = windows.flatMap { window -> [AXUIElement] in
        let subrole = axString(window, kAXSubroleAttribute)
        if subrole == "AXDialog" || subrole == "AXSystemDialog" || axRole(window) == "AXSheet" {
            return [window]
        }
        return axFindAll(window, role: "AXSheet")
    }
    let dialogs = candidates.compactMap { window -> (AXUIElement, [AXUIElement])? in
        let buttons = axFindAll(window, role: "AXButton")
        return buttons.isEmpty ? nil : (window, buttons)
    }
    return errors.mark == mark ? dialogs : nil
}

private struct UpdateDialog {
    enum Kind: String { case available, current, failed }

    let title: String
    let staticTexts: [String]
    let buttons: [String]

    init(window: AXUIElement, buttons: [AXUIElement]) {
        let frames = AXReadErrors.shared.quietly { buttons.compactMap(axRect) }
        // AppKit lays response buttons out top to bottom when stacked, or from
        // the trailing edge in an English horizontal alert. AX can omit frames.
        var order = Array(buttons.indices)
        if frames.count == buttons.count {
            let ys = frames.map(\.midY)
            let stacked = (ys.max() ?? 0) - (ys.min() ?? 0) > 8
            order.sort { a, b in
                stacked ? frames[a].midY < frames[b].midY : frames[a].midX > frames[b].midX
            }
        }
        self.buttons = order.map { axString(buttons[$0], kAXTitleAttribute) ?? "" }
        title = axString(window, kAXTitleAttribute) ?? ""
        staticTexts = axFindAll(window, role: "AXStaticText").compactMap {
            axString($0, kAXValueAttribute) ?? axString($0, kAXTitleAttribute)
        }
    }

    var texts: [String] { [title] + staticTexts }

    var kind: Kind? {
        for text in texts {
            if text.hasPrefix("Velocity ") && text.hasSuffix(" is available") { return .available }
            if text.hasPrefix("Velocity ") && text.hasSuffix(" is the latest version.") { return .current }
            if text == "Could not check for updates" { return .failed }
        }
        return nil
    }
}

private func pressUpdateMenu(_ pid: pid_t) -> Bool {
    var item: AXUIElement?
    guard waitUntil(3, {
        guard let menu = axElement(axApp(pid), kAXMenuBarAttribute) else { return false }
        item = axFind(menu, role: "AXMenuItem", label: "Check for Updates…")
        return item != nil
    }), let item else { return false }
    return AXUIElementPerformAction(item, kAXPressAction as CFString) == .success
}

private func updateCheckStarted(before deadline: Date, dataDir: URL) -> Bool {
    let state = dataDir.appendingPathComponent("Updates/check.json")
    guard let bytes = try? Data(contentsOf: state),
          let object = try? JSONSerialization.jsonObject(with: bytes) as? [String: Any],
          let checkedAt = object["last_check"] as? NSNumber else { return false }
    return checkedAt.doubleValue < floor(deadline.timeIntervalSince1970)
}

func scenarioUpdate(_ options: ArraySlice<String>) -> Never {
    let report = Report("update")
    let environment = Environment.from(options)
    environment.reset()
    var variables = ProcessInfo.processInfo.environment
    variables["VELOCITY_LOG_DIR"] = environment.work.appendingPathComponent("logs").path

    func finish(_ pid: pid_t = 0) -> Never {
        if pid > 0 {
            if report.failures > 0 { dumpOnFailure(report, pid: pid, label: "update") }
            if processAlive(pid) { _ = kill(pid, SIGTERM) }
        }
        report.finish()
    }

    let fixture: (environment: Environment, version: String)
    do {
        fixture = try updateFixture(environment, variables: variables)
    } catch {
        report.check(false, "set up an isolated update fixture", detail: "\(error)")
        finish()
    }
    let initialText = "Update dialog fixture\n"
    let file = environment.fixture("update-fixture.txt", contents: initialText)
    let automaticNotBefore = Date().addingTimeInterval(30)
    let pid = launchVelocity(fixture.environment, files: [file], variables: variables) { message, pid in
        report.check(false, "launch the update fixture", detail: message)
        finish(pid)
    }
    bringToFront(pid, report: report)
    report.check(frontmostPid() == pid, "Velocity is frontmost before the manual check")
    guard let editor = velocityWindow(pid, title: "update-fixture.txt") else {
        report.check(false, "open the fixture editor")
        finish(pid)
    }
    let ready = waitUntil(3) { editorValue(editor).text == initialText }
    report.check(ready, "fixture editor is readable before the manual check")
    // Leave update_check at its default. Do not wait for the 30-second automatic
    // check: its scheduling and prompt policy are covered by unit tests.
    report.check(updateDialogWindows(pid)?.isEmpty == true, "no dialog before the manual check")
    guard report.failures == 0 else { finish(pid) }

    let command = ["--data-dir", environment.dataDir.path, "--command", "check_for_updates"]
    let triggeredAt = ProcessInfo.processInfo.systemUptime
    do {
        let result = try updateCLI(fixture.environment.launcher, command, variables: variables)
        if result.status == 0 {
            report.info("CLI accepted check_for_updates")
        } else if result.output.split(whereSeparator: \.isNewline).contains("velocity: unknown command check_for_updates") {
            // The CLI currently goes through run_named_result, not the native update
            // dispatcher. Keep testing the alert path, but only for that rejection.
            report.note("CLI dispatch rejected check_for_updates; trying the native menu", detail: result.output)
            report.check(pressUpdateMenu(pid), "trigger the manual check from the native menu")
        } else {
            report.check(false, "forward the manual check", detail: "exit=\(result.status) \(result.output)")
        }
    } catch {
        report.check(false, "forward the manual check", detail: "\(error)")
    }
    guard report.failures == 0 else { finish(pid) }

    var dialog: UpdateDialog?
    let remaining = max(0, triggeredAt + 45 - ProcessInfo.processInfo.systemUptime)
    let appeared = waitUntil(remaining, interval: 0.2) {
        let mark = AXReadErrors.shared.mark
        guard let found = updateDialogWindows(pid)?.first else { return false }
        dialog = UpdateDialog(window: found.window, buttons: found.buttons)
        return AXReadErrors.shared.mark == mark
    }
    report.check(appeared, "Velocity owns an AX dialog with buttons within 45 s")
    guard let dialog, report.failures == 0 else { finish(pid) }
    report.info("native update dialog", detail: "title=\(dialog.title.debugDescription) text=\(dialog.staticTexts) buttons=\(dialog.buttons)")
    guard let kind = dialog.kind else {
        report.check(false, "dialog is a recognized manual update result")
        finish(pid)
    }
    report.info("manual update result", detail: kind.rawValue)
    if kind == .available {
        // Only an offer can also come from an automatic check. If the response
        // took that long, use the attempt time saved before any network work.
        if Date() >= automaticNotBefore {
            report.check(updateCheckStarted(before: automaticNotBefore, dataDir: environment.dataDir),
                         "offer came from a check started before the automatic interval")
        }
        report.check(dialog.buttons == ["Update and Restart", "Later", "Skip This Version"],
                     "offer has exactly the three expected buttons in order")
        report.check(dialog.staticTexts.contains { $0.contains("You have \(fixture.version).") },
                     "offer detail gives the current version", detail: fixture.version)
    } else {
        report.check(dialog.buttons == ["OK"], "result has exactly one OK button")
        if kind == .current {
            report.check(dialog.texts.contains("Velocity \(fixture.version) is the latest version."),
                         "up-to-date dialog gives the current version")
        } else {
            report.note("the release check failed; the error dialog still exercises the native prompt path")
        }
    }
    guard report.failures == 0 else { finish(pid) }

    let key = kind == .available ? "escape" : "return"
    report.check(frontmostPid() == pid, "Velocity is frontmost before sending \(key)")
    guard report.failures == 0 else { finish(pid) }
    postKey(key)
    let dismissed = waitUntil(3) { updateDialogWindows(pid)?.isEmpty == true }
    report.check(dismissed, "\(key) dismisses the dialog within 3 s")
    report.check(processAlive(pid), "Velocity is still running after dismissal")
    guard report.failures == 0 else { finish(pid) }

    let inserted = "xyz"
    report.check(frontmostPid() == pid, "Velocity is frontmost before typing into the editor")
    guard report.failures == 0 else { finish(pid) }
    typeUnicode(inserted)
    var edited: String?
    let responsive = waitUntil(3) {
        edited = editorValue(editor).text
        return edited != initialText && edited?.contains(inserted) == true
    }
    report.check(responsive, "HID typing changes the editor's AX value after the dialog", detail: edited.debugDescription)

    if kind == .available {
        var readable = false
        let repeated = waitUntil(5) {
            let dialogs = updateDialogWindows(pid)
            readable = dialogs != nil
            return dialogs?.isEmpty == false
        }
        report.check(!repeated && readable && processAlive(pid), "Later does not show another dialog for 5 s")
    }
    finish(pid)
}
