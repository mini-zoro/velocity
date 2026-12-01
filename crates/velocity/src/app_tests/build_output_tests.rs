//! Build output retention, cancellation and login environment capture.
use super::build_commands_tests::{app, finish, key, named};
use super::*;

#[path = "../../../vel-build/tests/support/detached.rs"]
mod detached_fixture;

#[test]
fn continuous_daemon_finishes_and_cancels_promptly() {
    for cancel in [false, true] {
        let fixture = detached_fixture::DetachedFixture::new();
        let script = fixture.script(true, "sleep .05; echo ROOT_EXIT");
        let mut a = app("", None);
        named(&mut a, "exec", json!({"cmd":["/bin/sh","-c",script]}));
        let limit = Instant::now() + crate::test_timing::HANG_GUARD;
        while !a.panels.output.contains("ROOT_EXIT") {
            a.builds.poll(&mut a.panels);
            assert!(Instant::now() < limit);
            std::thread::sleep(Duration::from_millis(1));
        }
        let at = Instant::now();
        if cancel {
            named(&mut a, "cancel_build", json!({}));
        }
        finish(&mut a);
        // The detached daemon keeps writing for 60 s; finishing well before that shows
        // the build did not wait for it. 100/700 ms is the timing-run contract.
        let elapsed = at.elapsed();
        let contract = Duration::from_millis(if cancel { 100 } else { 700 });
        assert!(
            elapsed < crate::test_timing::budget(contract, Duration::from_secs(30)),
            "cancel={cancel}: {elapsed:?}"
        );
        assert!(
            a.panels
                .output
                .contains(if cancel { "[Cancelled]" } else { "[Finished" })
        );
    }
}
#[test]
fn output_spill_and_line_boundary_retention() {
    let mut a = app("", None);
    named(
        &mut a,
        "exec",
        json!({"cmd":["/usr/bin/awk","BEGIN {for(i=1;i<=24000;i++) printf \"fixture.rs:%d:1: WHOLE %01000d\\n\",i,i; print \"TAIL_MARKER\"}"],"file_regex":"^([^:]+):([0-9]+):1: (.*)$"}),
    );
    std::thread::sleep(Duration::from_secs(1));
    finish(&mut a);
    assert!(a.panels.output.len() <= 8 * 1024 * 1024);
    let mut lines = a.panels.output.lines();
    assert!(lines.next().unwrap().starts_with("[output truncated]"));
    assert!(lines.next().unwrap().starts_with("fixture.rs:"));
    assert!(a.panels.output.contains("TAIL_MARKER"));
    assert!(a.panels.message.contains("24000 errors"));
    let lines = a.panels.output.lines().collect::<Vec<_>>();
    for diagnostic in &a.builds.diagnostics {
        assert!(
            lines[diagnostic.output_line]
                .starts_with(&format!("fixture.rs:{}:1: WHOLE ", diagnostic.line))
        );
    }
    assert_eq!(a.builds.diagnostics.first().unwrap().output_line, 1);
}
#[test]
fn oversized_output_line_discards_its_continuation() {
    let dir = tempfile::tempdir().unwrap();
    let release = dir.path().join("release");
    let program = format!(
        r#"/usr/bin/awk 'BEGIN {{for(i=0;i<9216;i++) printf "%01024d",0}}'; while [ ! -e '{}' ]; do sleep .01; done; printf 'FRAGMENT\nWHOLE_LINE\nTAIL_MARKER\n'"#,
        release.display()
    );
    let mut a = app("", None);
    named(&mut a, "exec", json!({"cmd":["/bin/sh","-c",program]}));
    let deadline = Instant::now() + crate::test_timing::HANG_GUARD;
    while !a.panels.output.starts_with("[output truncated]") {
        a.builds.poll(&mut a.panels);
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(a.panels.output.lines().count(), 1);
    assert!(a.panels.output.starts_with("[output truncated]"));
    std::fs::write(release, "").unwrap();
    finish(&mut a);
    assert!(
        a.panels
            .output
            .split_once('\n')
            .unwrap()
            .1
            .starts_with("WHOLE_LINE\nTAIL_MARKER\n"),
        "{}",
        a.panels.output
    );
}
fn with_login_app(name: &str, sleep: &str, ignored: bool, body: impl FnOnce(&Path)) {
    if let Some(root) = std::env::var_os("VELOCITY_R18_LOGIN_FIXTURE") {
        body(Path::new(&root));
        return;
    }
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let shell = dir.path().join("shell");
    let delay = if sleep == "barrier" {
        format!(
            "while [ ! -f '{}/release' ]; do sleep .01; done",
            dir.path().display()
        )
    } else {
        format!("sleep {sleep}")
    };
    std::fs::write(&shell,format!("#!/bin/sh\nprintf x >> '{}/calls'\n{delay}\nexport PROFILE_READY=ready\nexec /bin/sh -c \"$3\"\n",dir.path().display())).unwrap();
    std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o755)).unwrap();
    let module = module_path!().split_once("::").unwrap().1;
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    command.args(["--exact", &format!("{module}::{name}"), "--nocapture"]);
    if ignored {
        command.arg("--ignored");
    }
    let result = command
        .env("VELOCITY_R18_LOGIN_FIXTURE", dir.path())
        .env("SHELL", shell)
        .env("HOME", dir.path())
        .env_remove("ZDOTDIR")
        .env_remove("BASH_ENV")
        .env_remove("ENV")
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    eprint!("{}", String::from_utf8_lossy(&result.stderr));
}
#[test]
fn login_double_build_keeps_shared_capture() {
    with_login_app(
        "login_double_build_keeps_shared_capture",
        "barrier",
        false,
        |root| {
            let mut a = app("", None);
            a.workspace.build_systems = vec![
                vel_build::BuildSystem::from_value(
                    "fixture",
                    json!({"cmd":["/usr/bin/printenv","PROFILE_READY"],"quiet":true}),
                )
                .unwrap(),
            ]
            .into();
            // Selection prewarms the same cache; the fixture holds startup at a
            // barrier so both actual Cmd+B requests happen during that capture.
            named(&mut a, "set_build_system", json!({"name":"fixture"}));
            let deadline = Instant::now() + crate::test_timing::HANG_GUARD;
            while std::fs::read_to_string(root.join("calls"))
                .unwrap_or_default()
                .is_empty()
            {
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(2));
            }
            assert!(key(&mut a, "super+b"));
            assert!(a.builds.task.is_some());
            assert!(key(&mut a, "super+b"));
            std::fs::write(root.join("release"), "").unwrap();
            finish(&mut a);
            // Process scheduling can exceed the production fallback budget under
            // parallel load; a late success must still come from this one capture.
            while a.panels.output != "ready\n" {
                assert!(
                    a.panels.message.contains("startup still running"),
                    "{}",
                    a.panels.message
                );
                assert!(Instant::now() < deadline, "shared capture never completed");
                std::thread::sleep(Duration::from_millis(10));
                assert!(key(&mut a, "super+b"));
                finish(&mut a);
            }
            for _ in 0..2 {
                assert!(key(&mut a, "super+b"));
                finish(&mut a);
                assert_eq!(a.panels.output, "ready\n");
            }
            assert_eq!(std::fs::read_to_string(root.join("calls")).unwrap(), "x");
        },
    );
}
#[test]
fn alternating_builds_reuse_the_same_login_shell_environment() {
    with_login_app(
        "alternating_builds_reuse_the_same_login_shell_environment",
        "3",
        false,
        |root| {
            let mut a = app("", None);
            a.workspace.build_systems=[("A","/a"),("B","/b")].into_iter().map(|(name,path)|
            vel_build::BuildSystem::from_value(name,json!({"cmd":["/usr/bin/env"],"quiet":true,"env":{"BUILD_FLAG":name,"SHELL":"/does/not/exist"},"path":format!("$PATH:{path}")})).unwrap()).collect();
            for name in ["A", "B"] {
                named(&mut a, "set_build_system", json!({"name":name}));
                assert!(key(&mut a, "super+b"));
                finish(&mut a);
            }
            let deadline = Instant::now() + crate::test_timing::HANG_GUARD;
            loop {
                assert!(key(&mut a, "super+b"));
                finish(&mut a);
                if a.panels.output.lines().any(|l| l == "PROFILE_READY=ready") {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "late capture never became available"
                );
                std::thread::sleep(Duration::from_millis(25));
            }
            for name in ["A", "B"].into_iter().cycle().take(8) {
                named(&mut a, "set_build_system", json!({"name":name}));
                assert!(key(&mut a, "super+b"));
                finish(&mut a);
                let values: std::collections::BTreeMap<_, _> = a
                    .panels
                    .output
                    .lines()
                    .filter_map(|l| l.split_once('='))
                    .collect();
                assert_eq!(values.get("PROFILE_READY"), Some(&"ready"));
                assert_eq!(values.get("BUILD_FLAG"), Some(&name));
                assert_eq!(values.get("SHELL"), Some(&"/does/not/exist"));
                assert!(values["PATH"].ends_with(if name == "A" { ":/a" } else { ":/b" }));
            }
            assert_eq!(std::fs::read_to_string(root.join("calls")).unwrap(), "x");
        },
    );
}
#[test]
#[ignore = "isolated three-second quiet-build CPU measurement"]
fn quiet_build_cpu_timing() {
    with_login_app("quiet_build_cpu_timing", "0", true, |_| {
        let mut a = app("", None);
        named(&mut a, "exec", json!({"cmd":["/bin/true"]}));
        finish(&mut a);
        fn cpu() -> f64 {
            // SAFETY: rusage is an initialized writable value; getrusage retains no pointer.
            let mut r: libc::rusage = unsafe { std::mem::zeroed() };
            // SAFETY: r points to the initialized writable rusage value above.
            assert_eq!(unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut r) }, 0);
            (r.ru_utime.tv_sec + r.ru_stime.tv_sec) as f64
                + (r.ru_utime.tv_usec + r.ru_stime.tv_usec) as f64 / 1e6
        }
        let before = cpu();
        named(&mut a, "exec", json!({"cmd":["/bin/sleep","3"]}));
        finish(&mut a);
        let ms = (cpu() - before) * 1000.;
        eprintln!("R18_QUIET_BUILD cpu_ms={ms:.3}");
        assert!(ms < 30., "quiet build CPU {ms:.3} ms");
    });
}

#[test]
fn build_output_burst_is_bounded_and_publishes_tail_after_exit() {
    let dir = tempfile::tempdir().unwrap();
    let exited = dir.path().join("exited");
    let mut a = app("", None);
    let program = format!(
        r#"my $s=('x' x 8191)."\n"; for(1..51200) {{print $s}} print "fixture.rs:7:1: FINAL_ERROR\nTAIL_MARKER\n"; close STDOUT; open(F,">{}"); print F "done"; close F;"#,
        exited.display()
    );
    named(
        &mut a,
        "exec",
        json!({"cmd":["/usr/bin/perl","-e",program.replace('$',r"\$")],"file_regex":"^(fixture.rs):([0-9]+):([0-9]+): (.*)$"}),
    );
    let deadline = Instant::now() + Duration::from_secs(120);
    while !exited.exists() {
        assert!(Instant::now() < deadline, "producer timeout");
        std::thread::sleep(Duration::from_millis(1));
    }
    let at = Instant::now();
    let task = a.builds.task.as_ref().unwrap();
    let stats = task.events.stats();
    assert!(stats.buffered_bytes <= 8 * 1024 * 1024);
    assert!(stats.peak_bytes <= 8 * 1024 * 1024);
    assert_eq!(stats.spill_file_bytes, 0, "transport creates no spill file");
    assert!(stats.dropped_bytes > 380 * 1024 * 1024);
    finish(&mut a);
    eprintln!("400 MiB burst: stats={stats:?}");
    crate::test_timing::within(
        at.elapsed(),
        Duration::from_millis(500),
        "400 MiB burst finish after exit",
    );
    assert!(a.panels.output.len() <= 8 * 1024 * 1024);
    assert!(a.panels.output.contains("TAIL_MARKER"));
    assert!(a.panels.output.contains("bytes dropped)"));
    assert!(
        a.panels.output.find("TAIL_MARKER").unwrap() < a.panels.output.find("[Finished").unwrap()
    );
    assert!(a.panels.message.contains("1 error"));
    let d = a.builds.diagnostics.last().unwrap();
    assert_eq!(
        a.panels.output.lines().nth(d.output_line),
        Some("fixture.rs:7:1: FINAL_ERROR")
    );
}

#[test]
fn cancel_discards_burst_backlog_immediately() {
    let mut a = app("", None);
    named(
        &mut a,
        "exec",
        json!({"cmd":["/usr/bin/perl","-e",r#"$|=1; my $s=('x' x 8191)."\n"; while(1) {print $s}"#.replace('$',r"\$")]}),
    );
    let deadline = Instant::now() + crate::test_timing::HANG_GUARD;
    while a.builds.task.as_ref().unwrap().events.stats().dropped_bytes == 0 {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(1));
    }
    // The producer never stops, so without a working cancel this loop never ends; the
    // relaxed bound is a hang guard, 100 ms the timing-run contract. The behaviour is
    // checked below: cancelled, never finished, and the backlog discarded.
    let limit =
        crate::test_timing::budget(Duration::from_millis(100), crate::test_timing::HANG_GUARD);
    let at = Instant::now();
    named(&mut a, "cancel_build", json!({}));
    while a.builds.task.is_some() {
        a.builds.poll(&mut a.panels);
        assert!(at.elapsed() < limit, "cancel took {:?}", at.elapsed());
        std::thread::yield_now();
    }
    eprintln!("burst cancel: {:?}", at.elapsed());
    assert!(a.panels.output.contains("[Cancelled]"));
    assert!(!a.panels.output.contains("[Finished"));
    assert!(a.panels.output.len() < 1024);
}

#[test]
fn default_build_capture_uses_fixture_home_and_shell() {
    let mut a = app("", None);
    named(&mut a, "exec", json!({"cmd":["/usr/bin/env"]}));
    finish(&mut a);
    let env = a
        .panels
        .output
        .lines()
        .filter_map(|line| line.split_once('='))
        .collect::<std::collections::BTreeMap<_, _>>();
    let home = Path::new(env["HOME"]);
    let shell = Path::new(env["SHELL"]);
    assert_eq!(shell.parent(), Some(home));
    assert!(shell.is_file());
    assert_ne!(home, Path::new(&std::env::var("HOME").unwrap()));
    assert!(
        std::fs::read_to_string(shell)
            .unwrap()
            .contains("exec /bin/sh -c")
    );
}

#[test]
fn cancel_after_producer_exit_discards_retained_tail() {
    let mut a = app("", None);
    let source =
        r#"my $s=('x' x 8191)."\n"; for(1..15360) {print $s} print "TAIL\n";"#.replace('$', r"\$");
    named(&mut a, "exec", json!({"cmd":["/usr/bin/perl","-e",source]}));
    let deadline = Instant::now() + crate::test_timing::HANG_GUARD;
    while !a.builds.task.as_ref().unwrap().finished() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(a.builds.task.as_ref().unwrap().events.stats().dropped_bytes > 0);
    // The behaviour is checked below (cancelled, the retained tail never shown); the
    // relaxed bound is a hang guard, 100 ms the timing-run contract.
    let limit =
        crate::test_timing::budget(Duration::from_millis(100), crate::test_timing::HANG_GUARD);
    let at = Instant::now();
    named(&mut a, "cancel_build", json!({}));
    while a.builds.task.is_some() {
        a.builds.poll(&mut a.panels);
        assert!(at.elapsed() < limit, "cancel took {:?}", at.elapsed());
        std::thread::yield_now();
    }
    assert!(a.panels.output.contains("[Cancelled]"));
    assert!(!a.panels.output.contains("TAIL"));
}

#[test]
fn diagnostics_arrive_before_completion_without_replay() {
    let dir = tempfile::tempdir().unwrap();
    let release = dir.path().join("release");
    let mut a = app("", None);
    let source = format!(
        "/usr/bin/awk 'BEGIN {{for(i=1;i<=40000;i++) printf \"fixture.rs:%d:1: diagnostic\\n\",i}}'; while [ ! -f '{}' ]; do sleep .01; done",
        release.display()
    );
    named(
        &mut a,
        "exec",
        json!({"shell_cmd":source,"file_regex":"^([^:]+):([0-9]+):([0-9]+): (.*)$"}),
    );
    let deadline = Instant::now() + crate::test_timing::HANG_GUARD;
    while a.builds.diagnostics.last().is_none_or(|d| d.line != 40000) {
        assert!(a.builds.task.is_some());
        a.builds.poll(&mut a.panels);
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(
        a.builds.task.is_some(),
        "diagnostics must publish before completion"
    );
    assert_eq!(a.builds.diagnostics.len(), 32768);
    let rows = a.panels.output.lines().collect::<Vec<_>>();
    for d in &a.builds.diagnostics {
        assert_eq!(
            rows[d.output_line],
            format!("fixture.rs:{}:1: diagnostic", d.line)
        );
    }
    std::fs::write(release, "").unwrap();
    finish(&mut a);
    assert!(a.panels.message.contains("40000 errors"));
}
