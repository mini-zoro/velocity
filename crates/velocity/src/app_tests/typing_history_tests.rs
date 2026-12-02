use super::editor_input_tests::{app, input, named, set};
use super::*;
use vel_buffer::{Region, Selection};
use vel_config::keymap::Key;

#[test]
fn typing_undo_and_soft_undo_keep_their_boundaries() {
    let source = "x\n".repeat(64);
    let mut a = app(&source, "Plain Text", None);
    a.workspace
        .editor_mut()
        .set_selection(Selection::from_regions(
            (0..64).map(|row| Region::caret(row * 2)),
        ));
    for _ in 0..12 {
        input(&mut a, "a");
        a.changed_state(Instant::now(), true);
    }
    named(&mut a, "undo", json!({}));
    assert_eq!(a.workspace.editor().text.to_string(), source);
    named(&mut a, "redo", json!({}));
    assert_eq!(
        a.workspace.editor().text.len_bytes(),
        source.len() + 12 * 64
    );
    named(&mut a, "soft_undo", json!({}));
    assert_eq!(
        a.workspace.editor().text.len_bytes(),
        source.len() + 11 * 64
    );
    named(&mut a, "soft_redo", json!({}));
    assert_eq!(
        a.workspace.editor().text.len_bytes(),
        source.len() + 12 * 64
    );
    named(&mut a, "undo", json!({}));
    assert_eq!(
        a.workspace.editor().text.len_bytes(),
        source.len() + 11 * 64
    );
    named(&mut a, "undo", json!({}));
    assert_eq!(a.workspace.editor().text.to_string(), source);

    // Preserve the existing word/space/punctuation runs as well as the single
    // word above. CJK is a word run; a space does not join two Latin words.
    for (typing, runs) in [
        ("let x = 1; ", vec!["let ", "x ", "=", " 1", ";", " "]),
        ("你好世界中文输入", vec!["你好世界中文输入"]),
    ] {
        let mut a = app(&source, "Plain Text", None);
        a.workspace
            .editor_mut()
            .set_selection(Selection::from_regions(
                (0..64).map(|row| Region::caret(row * 2)),
            ));
        for ch in typing.chars() {
            input(&mut a, &ch.to_string());
            a.changed_state(Instant::now(), true);
        }
        let mut prefix = typing.len();
        for run in runs.into_iter().rev() {
            prefix -= run.len();
            named(&mut a, "undo", json!({}));
            assert_eq!(
                a.workspace.editor().text.to_string(),
                format!("{}x\n", &typing[..prefix]).repeat(64)
            );
        }
    }
}

// The exact same timing harness is injected into clean 385dcdd for comparison.
#[test]
#[ignore = "1000 full App keys, code with spaces and CJK, wrapped/unwrapped, 1/10000 carets; requires a recorded baseline or record mode"]
fn typing_cost_stays_flat() {
    let record = std::env::var_os("VELOCITY_R20_TYPING_RECORD");
    let baseline: Value = std::env::var_os("VELOCITY_R20_TYPING_BASELINE")
        .map(|p| serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap())
        .unwrap_or(Value::Null);
    assert!(
        record.is_some() || baseline.is_object(),
        "supply matching main measurements via VELOCITY_R20_TYPING_BASELINE or set VELOCITY_R20_TYPING_RECORD to record them"
    );
    let filter = std::env::var("VELOCITY_R20_TYPING_FILTER").unwrap_or_default();
    let mut report = serde_json::Map::new();
    let mut regressions = Vec::new();
    for (pattern, text) in [("code", "let x = 1; "), ("cjk", "你好世界中文输入")] {
        for (mode, wrap) in [("wrapped", true), ("unwrapped", false)] {
            for carets in [1, 10_000] {
                let name = format!("{pattern}/{mode}/{carets}");
                if !filter.is_empty() && !name.contains(&filter) {
                    continue;
                }
                let source = "x\n".repeat(carets);
                let mut a = app(&source, "Plain Text", None);
                set(&mut a, "word_wrap", json!(wrap));
                set(&mut a, "wrap_width", json!(80));
                set(&mut a, "wrap_width_style", json!("fixed"));
                let editor = a.workspace.editor_mut();
                editor.set_selection(Selection::from_regions(
                    (0..carets).map(|row| Region::caret(row * 2)),
                ));
                editor.buffer.set_history_limits(vel_buffer::HistoryLimits {
                    bytes: 1024 * 1024 * 1024,
                    ..Default::default()
                });
                a.sync_active_view();
                let keys: Vec<_> = text
                    .chars()
                    .map(|c| {
                        let text = c.to_string();
                        let key = Key::parse(if c == ' ' { "space" } else { &text }).unwrap();
                        (key, text)
                    })
                    .collect();
                let mut samples = Vec::new();
                for i in 0..1000 {
                    let (key, text) = &keys[i % keys.len()];
                    let start = Instant::now();
                    let viewport = a.viewport();
                    assert!(!a.dispatch_key_binding(None, key, start, viewport));
                    input(&mut a, text);
                    a.changed_state(start, true);
                    a.workspace.poll();
                    let viewport = a.viewport();
                    a.panels.poll(&mut a.workspace, viewport);
                    samples.push(start.elapsed().as_secs_f64() * 1000.);
                    if samples.len() % 100 == 0 {
                        let mut block = samples[samples.len() - 100..].to_vec();
                        block.sort_by(f64::total_cmp);
                        eprintln!(
                            "r20 App typing: {name}, keys {}-{}, median {:.4} ms",
                            samples.len() - 99,
                            samples.len(),
                            block[50]
                        );
                    }
                }
                let median = |block: &[f64]| {
                    let mut block = block.to_vec();
                    block.sort_by(f64::total_cmp);
                    block[block.len() / 2]
                };
                let first = median(&samples[..100]);
                let last = median(&samples[900..]);
                report.insert(name.clone(), json!({"first100_ms":first,"last100_ms":last,"blocks_ms":samples.chunks(100).map(median).collect::<Vec<_>>()}));
                // Record mode measures main without asserting its known bad growth.
                if baseline.is_object() {
                    let ratio_pass = last <= first * 1.5;
                    let absolute_pass = !wrap && last <= first + 1.0;
                    if carets == 10_000 {
                        eprintln!(
                            "r20 flatness: {name}: {}",
                            if ratio_pass {
                                "ratio <= 1.5"
                            } else if absolute_pass {
                                "unwrapped increase <= 1 ms"
                            } else {
                                "FAIL"
                            }
                        );
                    }
                    if carets == 10_000 && !ratio_pass && !absolute_pass {
                        regressions.push(format!("{name}: first {first:.4} ms, last {last:.4} ms"));
                    }
                    let base = &baseline[&name];
                    let base_first = base["first100_ms"]
                        .as_f64()
                        .expect("matching baseline first100_ms");
                    let base_last = base["last100_ms"]
                        .as_f64()
                        .expect("matching baseline last100_ms");
                    if first > base_first * if carets == 1 { 1.05 } else { 1.0 }
                        || (carets == 1 && last > base_last * 1.05)
                    {
                        regressions.push(format!("{name} regressed: {first:.4}/{last:.4} ms; main {base_first:.4}/{base_last:.4} ms"));
                    }
                }
                let bytes = a.workspace.editor().text.len_bytes();
                let last_bytes = keys[999 % keys.len()].1.len() * carets;
                let editor = a.workspace.editor_mut();
                assert!(editor.buffer.soft_undo(editor.id));
                assert_eq!(editor.buffer.text().len_bytes(), bytes - last_bytes);
                assert!(editor.buffer.soft_redo(editor.id));
                assert_eq!(editor.buffer.text().len_bytes(), bytes);
                // Words/whitespace retain today's separate typing runs. The
                // dedicated command-path test checks their exact undo boundary.
                while editor.buffer.undo(editor.id) {}
                assert_eq!(editor.buffer.text().to_string(), source);
            }
        }
    }
    if let Some(path) = record {
        std::fs::write(path, serde_json::to_string_pretty(&report).unwrap()).unwrap();
    }
    assert!(regressions.is_empty(), "{}", regressions.join("; "));
}
