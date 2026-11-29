import AppKit
import ApplicationServices
import Foundation

private func problemsBundle(_ environment: Environment) throws -> (Environment, URL) {
    let bundle = environment.work.appendingPathComponent("Velocity-\(UUID().uuidString).app")
    let contents = bundle.appendingPathComponent("Contents")
    let launcher = contents.appendingPathComponent("MacOS/velocity")
    let fm = FileManager.default
    try fm.createDirectory(at: launcher.deletingLastPathComponent(), withIntermediateDirectories: true)
    try fm.copyItem(at: URL(fileURLWithPath: environment.executable).resolvingSymlinksInPath(),
                    to: launcher)
    let plist = try PropertyListSerialization.data(fromPropertyList: [
        "CFBundleIdentifier": "dev.velocity.E2EProblems.\(UUID().uuidString)",
        "CFBundleExecutable": "velocity",
        "CFBundleName": "Velocity",
        "CFBundlePackageType": "APPL",
        "CFBundleVersion": "1",
    ], format: .xml, options: 0)
    try plist.write(to: contents.appendingPathComponent("Info.plist"), options: .atomic)
    return (Environment(work: environment.work, dataDir: environment.dataDir, launcher: launcher), bundle)
}

private struct ProblemDialog {
    let window: AXUIElement
    let texts: [String]

    /// Titles in the order the alert added them, and the title AX reports as the
    /// default (Return) button. NSAlert names its buttons action-button-1…n; their
    /// on-screen order depends on the alert layout, so positions decide nothing.
    func buttons() -> (titles: [String], ordered: Bool, defaultTitle: String?) {
        let buttons = axFindAll(window, role: "AXButton")
        let numbered = buttons.compactMap { button -> (Int, String)? in
            guard let id = axString(button, kAXIdentifierAttribute),
                  id.hasPrefix("action-button-"), let n = Int(id.dropFirst("action-button-".count))
            else { return nil }
            return (n, axString(button, kAXTitleAttribute) ?? "")
        }
        let ordered = numbered.count == buttons.count
        let titles = ordered ? numbered.sorted { $0.0 < $1.0 }.map(\.1)
            : buttons.map { axString($0, kAXTitleAttribute) ?? "" }
        let defaultTitle = AXReadErrors.shared.quietly {
            axElement(window, kAXDefaultButtonAttribute).flatMap { axString($0, kAXTitleAttribute) }
        }
        return (titles, ordered, defaultTitle)
    }
}

private func problemDialogs(_ pid: pid_t) -> [ProblemDialog]? {
    let mark = AXReadErrors.shared.mark
    let windows = axWindows(pid)
    guard !windows.isEmpty else { return nil }
    let dialogs = windows.compactMap { window -> ProblemDialog? in
        var owner: pid_t = 0
        let subrole = axString(window, kAXSubroleAttribute)
        guard AXUIElementGetPid(window, &owner) == .success, owner == pid,
              subrole == "AXDialog" || subrole == "AXSystemDialog" || axRole(window) == "AXDialog"
        else { return nil }
        let texts = [axString(window, kAXTitleAttribute) ?? ""] + axFindAll(window, role: "AXStaticText").compactMap {
            axString($0, kAXValueAttribute) ?? axString($0, kAXTitleAttribute)
        }
        return ProblemDialog(window: window, texts: texts)
    }
    return AXReadErrors.shared.mark == mark ? dialogs : nil
}

func scenarioProblems(_ options: ArraySlice<String>) -> Never {
    let report = Report("problems")
    let environment = Environment.from(options)
    environment.reset()
    writeScenarioPreferences(environment.dataDir, #"{"ui_language":"en","update_check":false,"reload_file_on_change":false}"#)
    var variables = ProcessInfo.processInfo.environment
    variables["VELOCITY_LOG_DIR"] = environment.work.appendingPathComponent("logs").path

    func finish(_ pid: pid_t = 0) -> Never {
        if pid > 0 {
            if report.failures > 0 { dumpOnFailure(report, pid: pid, label: "problems") }
            if processAlive(pid) { _ = kill(pid, SIGTERM) }
        }
        report.finish()
    }
    let fixture: Environment
    let bundle: URL
    do {
        (fixture, bundle) = try problemsBundle(environment)
    } catch {
        report.check(false, "create a disposable app bundle", detail: "\(error)")
        finish()
    }

    let filename = "save-conflict.txt"
    let file = URL(fileURLWithPath: fixture.fixture(filename, contents: "original\n"))
    let pid = launchVelocity(fixture, files: [file.path], variables: variables) { message, pid in
        report.check(false, "launch the fixture", detail: message)
        finish(pid)
    }
    guard activate(pid), let editor = velocityWindows(pid).first else {
        report.check(false, "activate the fixture workbench")
        finish(pid)
    }
    func front(_ action: String) {
        report.check(frontmostPid() == pid, "Velocity is frontmost before \(action)")
        if report.failures > 0 { finish(pid) }
    }
    for character in "xyz" {
        front("typing \(character)")
        typeUnicode(String(character))
    }
    report.check(waitUntil(3) { editorValue(editor).text?.contains("xyz") == true },
                 "the fixture has unsaved edits before the disk write")
    if report.failures > 0 { finish(pid) }

    let saveTitle = "“\(filename)” was changed by another application"
    let watcherTitle = "File changed on disk"
    func checkSaveConflict(dismissWith key: String) {
        let label = key.capitalized
        for attempt in 1...2 {
            // Save immediately after writing changed bytes. If the watcher gets
            // there first, acknowledge those bytes and retry with a fresh version.
            let external = "external version \(label) \(attempt)\n"
            do { try external.write(to: file, atomically: true, encoding: .utf8) }
            catch { report.check(false, "change the fixture on disk", detail: "\(error)"); finish(pid) }
            front("Command-S for the \(label) check")
            postKey("s", flags: .maskCommand)
            var dialog: ProblemDialog?
            let shown = waitUntil(6) {
                guard let dialogs = problemDialogs(pid), dialogs.count == 1,
                      dialogs[0].texts.contains(saveTitle) || dialogs[0].texts.contains(watcherTitle)
                else { return false }
                dialog = dialogs[0]
                return true
            }
            guard shown, let dialog else { break }
            report.info("native conflict dialog", detail: "\(dialog.texts)")
            let isSave = dialog.texts.contains(saveTitle)
            if isSave && key == "escape" {
                let (titles, ordered, defaultTitle) = dialog.buttons()
                let expected = ["Cancel", "Overwrite"]
                report.check(ordered ? titles == expected : titles.count == expected.count && Set(titles) == Set(expected),
                             "the save-conflict buttons are Cancel and Overwrite",
                             detail: "\(titles)\(ordered ? "" : " (no AppKit button identifiers)")")
                if let defaultTitle {
                    report.check(defaultTitle == "Cancel", "Cancel is the save-conflict default button",
                                 detail: defaultTitle)
                } else {
                    report.note("AX reports no default button; Return keeping the disk version covers it")
                }
                if report.failures > 0 { finish(pid) }
            }
            let dismissal = isSave ? key : "return"
            let title = isSave ? saveTitle : watcherTitle
            front("\(dismissal.capitalized) in the \(isSave ? "save" : "watcher") prompt")
            postKey(dismissal)
            report.check(waitUntil(3) {
                problemDialogs(pid)?.contains(where: { $0.texts.contains(title) }) == false
            }, "\(dismissal.capitalized) dismisses the conflict dialog")
            if report.failures > 0 { finish(pid) }
            if isSave {
                report.check(true, "Velocity owns a save-time conflict AX dialog for \(label)")
                report.check((try? Data(contentsOf: file)) == Data(external.utf8),
                             "\(label) left the external contents unchanged")
                if report.failures > 0 { finish(pid) }
                return
            }
            report.note("the watcher prompt appeared first; Return chose Keep Edits")
        }
        report.check(false, "Velocity owns a save-time conflict AX dialog for \(label)")
        finish(pid)
    }
    func settleWatcher() {
        // Cancel does not acknowledge the external version. Settle an independent watcher prompt.
        if waitUntil(4, {
            problemDialogs(pid)?.contains(where: { $0.texts.contains(watcherTitle) }) == true
        }) {
            front("Return in the watcher prompt")
            postKey("return")
            report.check(waitUntil(3) { problemDialogs(pid)?.isEmpty == true },
                         "the watcher prompt is dismissed")
            if report.failures > 0 { finish(pid) }
        }
    }
    checkSaveConflict(dismissWith: "return")
    settleWatcher()
    front("typing a character before the Escape check")
    typeUnicode("!")
    report.check(waitUntil(3) { editorValue(editor).text?.contains("!") == true },
                 "the editor accepts another edit before the second save")
    if report.failures > 0 { finish(pid) }
    checkSaveConflict(dismissWith: "escape")
    settleWatcher()

    let deniedName = "unreadable-open.txt"
    let denied = URL(fileURLWithPath: fixture.fixture(deniedName, contents: "unreadable\n"))
    guard chmod(denied.path, 0o000) == 0 else {
        report.check(false, "make the open fixture unreadable")
        finish(pid)
    }
    var completion: (pid_t?, String?)?
    let configuration = NSWorkspace.OpenConfiguration()
    variables["VELOCITY_DATA_DIR"] = fixture.dataDir.path
    configuration.environment = variables
    NSWorkspace.shared.open([denied], withApplicationAt: bundle, configuration: configuration) { app, error in
        let result = (app?.processIdentifier, error?.localizedDescription)
        DispatchQueue.main.async { completion = result }
    }
    // Some runners cannot route a LaunchServices document event to an unregistered
    // disposable bundle. A delivery to this PID must pass; a failed/misdirected
    // launch says nothing about the editor and skips only this half.
    guard waitUntil(6, {
        _ = RunLoop.current.run(mode: .default, before: Date(timeIntervalSinceNow: 0.05))
        return completion != nil
    }), completion?.0 == pid, completion?.1 == nil else {
        report.note("LaunchServices could not route the open to the fixture PID; skipping the open half")
        finish(pid)
    }
    let openTitle = "Could not open “\(deniedName)”"
    report.check(waitUntil(5) {
        guard let dialogs = problemDialogs(pid), dialogs.count == 1 else { return false }
        return dialogs[0].texts.contains(openTitle)
    }, "one Velocity-owned AX dialog names the unreadable file")
    front("Return in the open error")
    postKey("return")
    report.check(waitUntil(3) { problemDialogs(pid)?.isEmpty == true },
                 "Return dismisses the open error")
    for character in "qrs" {
        front("typing \(character) after dismissal")
        typeUnicode(String(character))
    }
    report.check(waitUntil(3) { editorValue(editor).text?.contains("qrs") == true },
                 "the editor accepts typing after the open error")
    report.check(!waitUntil(1) { problemDialogs(pid)?.isEmpty == false },
                 "the same open request did not open another dialog")
    finish(pid)
}
