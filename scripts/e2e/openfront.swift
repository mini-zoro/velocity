import AppKit
import ApplicationServices
import Foundation

/// A Finder or Dock open that lands in a new window leaves that window in front:
/// the window that received the request used to be ordered front after it, which
/// covered the new one (a file dropped on a window takes the same path).
func scenarioOpenFront(_ options: ArraySlice<String>) -> Never {
    let report = Report("openfront")
    let environment = Environment.from(options)
    environment.reset()
    // "always" sends a Finder file to its own window, as a folder always is.
    writeScenarioPreferences(environment.dataDir,
                             #"{"ui_language":"en","update_check":false,"open_files_in_new_window":"always"}"#)
    var variables = ProcessInfo.processInfo.environment
    variables["VELOCITY_LOG_DIR"] = environment.work.appendingPathComponent("logs").path

    func finish(_ pid: pid_t = 0) -> Never {
        if pid > 0 {
            if report.failures > 0 { dumpOnFailure(report, pid: pid, label: "openfront") }
            if processAlive(pid) { _ = kill(pid, SIGTERM) }
        }
        report.finish()
    }
    let fixture: Environment
    let bundle: URL
    do {
        (fixture, bundle) = try disposableBundle(environment)
    } catch {
        report.check(false, "create a disposable app bundle", detail: "\(error)")
        finish()
    }
    let first = fixture.fixture("first.txt", contents: "first\n")
    let pid = launchVelocity(fixture, files: [first], variables: variables) { message, pid in
        report.check(false, "launch the fixture", detail: message)
        finish(pid)
    }
    guard activate(pid), waitUntil(5, { frontmostPid() == pid }), velocityWindows(pid).count == 1 else {
        report.check(false, "one frontmost fixture window before the opens",
                     detail: "front=\(frontmostName()) windows=\(windowTitles(pid))")
        finish(pid)
    }

    let folder = environment.work.appendingPathComponent("front-folder")
    try? FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
    try? "inside\n".write(to: folder.appendingPathComponent("inside.txt"), atomically: true, encoding: .utf8)
    let file = URL(fileURLWithPath: fixture.fixture("second.txt", contents: "second\n"))
    variables["VELOCITY_DATA_DIR"] = fixture.dataDir.path

    for (label, url) in [("a folder", folder), ("a file", file)] {
        let before = velocityWindows(pid).compactMap { axRect($0) }
        var completion: (pid_t?, String?)?
        let configuration = NSWorkspace.OpenConfiguration()
        configuration.environment = variables
        NSWorkspace.shared.open([url], withApplicationAt: bundle, configuration: configuration) { app, error in
            let result = (app?.processIdentifier, error?.localizedDescription)
            DispatchQueue.main.async { completion = result }
        }
        // As in the problems scenario: a runner that cannot route a LaunchServices
        // document event to an unregistered bundle says nothing about the editor.
        guard waitUntil(6, {
            _ = RunLoop.current.run(mode: .default, before: Date(timeIntervalSinceNow: 0.05))
            return completion != nil
        }), completion?.0 == pid, completion?.1 == nil else {
            report.note("LaunchServices could not route the open to the fixture PID; skipping the rest",
                        detail: "\(String(describing: completion))")
            finish(pid)
        }
        var opened: AXUIElement?
        let appeared = waitUntil(8) {
            let fresh = velocityWindows(pid).filter { window in
                guard let rect = axRect(window) else { return false }
                return !before.contains { abs($0.minX - rect.minX) < 2 && abs($0.minY - rect.minY) < 2 }
            }
            opened = fresh.count == 1 ? fresh[0] : nil
            return opened != nil && velocityWindows(pid).count == before.count + 1
        }
        guard appeared, let opened, let frame = axRect(opened) else {
            report.check(false, "opening \(label) from Finder opens one new window",
                         detail: "\(windowTitles(pid))")
            finish(pid)
        }
        // Let a late reorder happen before judging the order.
        sleep(seconds: 0.8)
        let main = axDocumentWindow(pid)
        report.check(main.map { sameWindow($0, opened) } ?? false,
                     "the new window for \(label) is the main window",
                     detail: "new=\(axWindowTitle(opened)) main=\(main.map(axWindowTitle) ?? "none")")
        let order = windowList().filter { $0.pid == pid && $0.bounds.width > 40 && $0.bounds.height > 40 }
        let top = order.first?.bounds
        report.check(top.map { abs($0.minX - frame.minX) < 2 && abs($0.minY - frame.minY) < 2 } ?? false,
                     "the new window for \(label) is above Velocity's other windows",
                     detail: "new=\(frame) order=\(order.map { $0.bounds })")
        report.check(frontmostPid() == pid, "Velocity is frontmost after opening \(label)",
                     detail: frontmostName())
        if report.failures > 0 { finish(pid) }
    }
    finish(pid)
}
