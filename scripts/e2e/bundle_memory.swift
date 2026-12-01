import AppKit
import Foundation

// Bundle memory: what opening a large app bundle as a folder costs, and what stays
// after its window closes. A blank window settles, then the bundle opens in a second
// window (`-n`, as a Finder open or a drop does), indexes, and that window closes.
// Footprint is sampled over the next 90 s, with the malloc zone's in-use and
// fragmented bytes, so a run tells a leak (in-use stays up) from pages that the
// allocator cannot hand back (fragmentation) or windows that keep their surfaces.
//
// Informational: no limit is enforced yet.
//
// Environment:
//   E2E_BUNDLE_DIR        the folder to open (the workflow assembles one from npm packages)
//   E2E_BUNDLE_CYCLES     open/close cycles per build (default 3)
//   E2E_MEMORY_LAUNCHERS  "before=/a/velocity,after=/b/velocity": run each build in turn
//   E2E_MEMORY_DIAG       1: also a MallocStackLogging session with allocation call trees
//                         before the bundle opens and after it closes

/// The "TOTAL" row of vmmap's malloc zone table: bytes allocated and fragmented.
func mallocZoneTotals(_ pid: pid_t) -> String {
    let text = shell("\(inspector("/usr/bin/vmmap")) -summary \(pid) 2>&1").out
    var inTable = false
    for line in text.split(separator: "\n") {
        if line.hasPrefix("MALLOC ZONE") { inTable = true; continue }
        if inTable && line.hasPrefix("TOTAL") {
            let fields = line.split(separator: " ", omittingEmptySubsequences: true)
            // TOTAL virtual resident dirty swapped count allocated frag %frag regions;
            // sizes carry their unit (e.g. 41.1M).
            if fields.count >= 9 {
                return "dirty=\(fields[3]) swapped=\(fields[4]) allocated=\(fields[6]) frag=\(fields[7]) (\(fields[8]))"
            }
            return String(line)
        }
    }
    return "unavailable"
}

/// Footprint bytes that the kernel may take back at any time (freed malloc
/// pages waiting in the allocator's deferred-reclaim ring): the TOTAL row's
/// "Reclaimable" column of `footprint -f bytes`.
func reclaimableBytes(_ pid: pid_t) -> UInt64 {
    let text = shell("\(inspector("/usr/bin/footprint")) -f bytes \(pid) 2>&1").out
    for line in text.split(separator: "\n") where line.hasSuffix("TOTAL") {
        let fields = line.split(separator: " ", omittingEmptySubsequences: true)
        if fields.count >= 6, let value = UInt64(fields[4]) { return value }
    }
    return 0
}

func scenarioBundleMemory(_ options: ArraySlice<String>) -> Never {
    let report = Report("bundlemem")
    guard let workPath = options.first else { fail("scenario needs a work directory") }
    let env = ProcessInfo.processInfo.environment
    let work = URL(fileURLWithPath: workPath).deletingLastPathComponent()
    let artifacts = env["E2E_ARTIFACTS"] ?? "/tmp"
    let root = URL(fileURLWithPath: env["E2E_ROOT"] ?? FileManager.default.currentDirectoryPath)
    let diagnostics = env["E2E_MEMORY_DIAG"] == "1"
    let cycles = max(1, Int(env["E2E_BUNDLE_CYCLES"] ?? "") ?? 3)
    guard let bundle = env["E2E_BUNDLE_DIR"], FileManager.default.fileExists(atPath: bundle) else {
        report.check(false, "E2E_BUNDLE_DIR names an existing folder", detail: env["E2E_BUNDLE_DIR"] ?? "unset")
        report.finish()
    }
    report.info("os", detail: output("sw_vers -productVersion") ?? "?")
    report.info("screens", detail: NSScreen.screens.map { "\($0.frame.width)x\($0.frame.height)@\($0.backingScaleFactor)x" }.joined(separator: ", "))
    report.info("bundle", detail: shell("find '\(bundle)' -type f | wc -l; du -sh '\(bundle)' | cut -f1; find '\(bundle)' -type f -size -2048k -exec cat {} + | wc -c").out.replacingOccurrences(of: "\n", with: " | "))
    let builds = memoryBuilds(env, root: root)

    func surfaces(_ pid: pid_t) -> String {
        let categories = footprintCategories(pid)
        return ["IOSurface", "IOAccelerator (graphics)"].map { "\($0)=\(mib(categories[$0]?.dirty ?? 0))" }.joined(separator: " ")
    }

    /// One session: blank window, then `cycles` bundle windows opened and closed.
    func run(_ build: MemoryBuild, name: String, environment: [String: String], cycles: Int, stacks: Bool) {
        _ = shell("pkill -x velocity 2>/dev/null; true")
        sleep(seconds: 0.5)
        let session = MemorySession(build: build, name: name, root: work, repository: root,
                                    report: report, environment: environment)
        guard session.launch([]) else {
            report.check(false, "\(name): the blank window appeared")
            return
        }
        // Unsaved text, as in the reported case: an untouched startup window would be
        // reused for the folder instead of opening a second one.
        for line in 0..<3 {
            session.command("insert", #"{"characters":"unsaved note \#(line)\n"}"#)
        }
        let base = session.settle()
        report.note("\(name) blank window", detail: "\(mib(base)) MiB; malloc \(mallocZoneTotals(session.pid)); \(surfaces(session.pid))")
        if stacks { session.dump("stacks-blank", extra: true) }
        for cycle in 1...cycles {
            session.cli(["-n", bundle])
            let opened = waitUntil(30) { session.windows() >= 2 }
            report.check(opened, "\(name) cycle \(cycle): the bundle opens in a second window",
                         detail: "\(session.windows()) windows")
            guard opened else { break }
            // Indexing a few thousand files takes seconds; wait until the footprint is flat.
            let open = session.settle(minimum: 15, timeout: 180)
            let openMalloc = mallocZoneTotals(session.pid)
            // The CLI routes the command to the key window: the bundle window just opened.
            session.command("close_window")
            let closed = waitUntil(15) { session.windows() == 1 }
            report.check(closed, "\(name) cycle \(cycle): the bundle window closes", detail: "\(session.windows()) windows")
            guard closed else { break }
            let start = Date()
            var trail: [String] = []
            for second in [2.0, 5, 10, 30, 60, 90] {
                let wait = second - Date().timeIntervalSince(start)
                if wait > 0 { sleep(seconds: wait) }
                trail.append("+\(Int(second))s \(mib(session.footprint()))")
            }
            report.note("\(name) cycle \(cycle)",
                        detail: "open \(mib(open)) MiB (\(mib(Int64(open) - Int64(base)))) malloc \(openMalloc); after close: \(trail.joined(separator: ", "))")
            report.note("\(name) cycle \(cycle) +90s",
                        detail: "\(mib(Int64(session.footprint()) - Int64(base))) MiB over the blank window, \(mib(reclaimableBytes(session.pid))) MiB of it reclaimable; malloc \(mallocZoneTotals(session.pid)); \(surfaces(session.pid))")
            if cycle == 1 {
                session.dump(stacks ? "stacks-closed" : "closed-1", extra: stacks)
                _ = footprintCategories(session.pid, save: session.logs.appendingPathComponent("footprint-closed-1.txt").path)
            }
        }
        // Does an inactive app give the reclaimable pages back? Another app takes
        // the front for a minute, then Velocity is hidden.
        if let finder = NSRunningApplication.runningApplications(withBundleIdentifier: "com.apple.finder")
            .first?.processIdentifier {
            _ = activate(finder)
            var trail: [String] = []
            let start = Date()
            for second in [5.0, 30, 60] {
                let wait = second - Date().timeIntervalSince(start)
                if wait > 0 { sleep(seconds: wait) }
                trail.append("+\(Int(second))s \(mib(Int64(session.footprint()) - Int64(base))) (reclaimable \(mib(reclaimableBytes(session.pid))))")
            }
            NSRunningApplication(processIdentifier: session.pid)?.hide()
            sleep(seconds: 30)
            trail.append("hidden +30s \(mib(Int64(session.footprint()) - Int64(base))) (reclaimable \(mib(reclaimableBytes(session.pid))))")
            report.note("\(name) inactive (front=\(frontmostName()))", detail: "over the blank window: " + trail.joined(separator: ", "))
        }
        session.quit()
        session.archive(artifacts, as: name)
    }

    for build in builds {
        run(build, name: "bundle-\(build.label)", environment: [:], cycles: cycles, stacks: false)
    }
    if diagnostics, let build = builds.last {
        // MallocStackLogging costs memory of its own; this session only attributes.
        run(build, name: "bundle-\(build.label)-stacks", environment: ["MallocStackLogging": "lite"], cycles: 1, stacks: true)
    }
    _ = shell("pkill -x velocity 2>/dev/null; true")
    report.finish()
}
