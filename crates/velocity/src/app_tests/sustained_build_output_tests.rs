use super::tab_groups_tests::{app, named};
use super::*;

#[test]
fn sustained_build_output_has_steady_progress_and_lossless_tail() {
    let mut a = app(None);
    let source = r#"use Time::HiRes qw(time); $|=1; my $end=time()+3; my $line='fixture.rs:1:1: '.('x' x 4079)."\n"; while(time()<$end) {print $line;} print "TAIL_MARKER\n";"#;
    named(
        &mut a,
        "exec",
        json!({"cmd":["/usr/bin/perl","-e",source.replace('$',r"\$")],"file_regex":"^([^:]+):([0-9]+):([0-9]+): (.*)$"}),
    );
    let deadline = Instant::now() + crate::test_timing::HANG_GUARD;
    let mut active = false;
    let mut polls = 0;
    let mut updates = 0;
    let mut longest = Duration::ZERO;
    let cadence = Duration::from_millis(16);
    let mut ui_elapsed = Duration::ZERO;
    let mut last_update = Duration::ZERO;
    let mut excluded_sleep = Duration::ZERO;
    while a.builds.task.is_some() {
        let sleep_started = Instant::now();
        std::thread::sleep(cadence);
        let poll_started = Instant::now();
        let slept = poll_started - sleep_started;
        // A parallel test can deschedule this thread well past its 16 ms timer.
        // Exclude only that oversleep; all UI poll work and missed data polls
        // still count towards the <50 ms transport-progress assertion.
        excluded_sleep += slept.saturating_sub(cadence);
        let changed = a.builds.poll(&mut a.panels);
        let now = Instant::now();
        ui_elapsed += slept.min(cadence) + (now - poll_started);
        if active && a.builds.task.is_some() {
            polls += 1;
            if changed {
                updates += 1;
                longest = longest.max(ui_elapsed - last_update);
                last_update = ui_elapsed;
            }
        } else if changed {
            active = true;
            last_update = ui_elapsed;
        }
        assert!(now < deadline, "build timeout");
    }
    eprintln!(
        "App sustained build: {updates}/{polls} data polls; longest UI gap {longest:?}; excluded scheduler oversleep {excluded_sleep:?}"
    );
    // The poll count depends on how often a busy machine schedules this thread (a CI
    // runner managed ~33 in the window), so it is a timing-run contract.
    let strict = crate::test_timing::strict_timing();
    if strict {
        assert!(polls >= 20, "{polls} polls");
    }
    // Lock starvation (the original defect) shows up as polls without data: most polls
    // came back empty. A loaded machine also deschedules the producer, so any run allows
    // half the polls to be empty and a timing run (`VELOCITY_STRICT_TIMING=1`) 10%.
    assert!(
        updates > 0,
        "no output before the build finished ({polls} polls)"
    );
    let ratio = if strict { 90 } else { 50 };
    assert!(
        updates * 100 >= polls * ratio,
        "{updates}/{polls} data polls (at least {ratio}%)"
    );
    // The wall-clock gap also includes this thread's own poll work, which a loaded
    // parallel gate can deschedule; the 50 ms budget is a timing-run contract.
    crate::test_timing::within(longest, Duration::from_millis(50), "longest UI gap");
    assert!(a.panels.output.contains("TAIL_MARKER\n"));
    assert!(
        a.panels.output.find("TAIL_MARKER").unwrap() < a.panels.output.find("[Finished").unwrap()
    );
    assert!(a.panels.output.len() <= 8 * 1024 * 1024);
    assert!(!a.builds.diagnostics.is_empty());
}
