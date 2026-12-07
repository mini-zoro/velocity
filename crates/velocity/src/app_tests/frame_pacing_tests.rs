use super::*;

#[test]
fn animation_polls_follow_the_display_rate() {
    // 60 Hz keeps the historical 16.7 ms cadence.
    assert_eq!(
        poll_interval(false, true, 60.),
        Duration::from_secs_f64(1. / 60.)
    );
    // A faster panel must not be paced at a fixed 16 ms: that is a 60 Hz clock
    // drifting against a 120/144 Hz scanout.
    assert!(poll_interval(false, true, 120.) < Duration::from_millis(9));
    assert!(poll_interval(false, true, 144.) < Duration::from_millis(7));
    // Background work keeps its faster poll, and an idle editor stays cheap.
    assert_eq!(poll_interval(true, true, 144.), Duration::from_millis(8));
    assert_eq!(
        poll_interval(false, false, 144.),
        Duration::from_millis(200)
    );
}

#[test]
fn animation_polls_clamp_unusable_rates() {
    // A failed frequency query must not become a zero, infinite or NaN period.
    for fps in [0., -1., f32::NAN, f32::INFINITY, 100_000.] {
        let period = poll_interval(false, true, fps);
        assert!(period >= Duration::from_millis(1), "{fps}");
        assert!(period <= Duration::from_secs(1), "{fps}");
    }
}
