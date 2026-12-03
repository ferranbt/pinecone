//! Execution limits and resource caps for running untrusted scripts.

use pine_core::{DefaultPineOutput, LabelOutput, LineOutput};
use pine_lang::{ExecutionLimits, ScriptBuilder};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn run(
    source: &str,
    bars: usize,
    limits: ExecutionLimits,
) -> Result<Vec<DefaultPineOutput>, String> {
    ScriptBuilder::<DefaultPineOutput>::with_code(source)
        .with_data(pine_data::synthetic(bars))
        .with_limits(limits)
        .compile()
        .map_err(|e| e.to_string())?
        .run()
        .map(|run| run.outputs)
        .map_err(|e| e.to_string())
}

fn count<T>(get: impl Fn(usize) -> Option<T>, max_id: usize) -> usize {
    (0..max_id).filter(|id| get(*id).is_some()).count()
}

#[test]
fn infinite_while_loop_hits_iteration_limit() {
    let source = "//@version=5\nindicator(\"t\")\nx = 0\nwhile true\n    x += 1\nplot(x)\n";
    let limits = ExecutionLimits {
        max_loop_iterations_per_bar: Some(10_000),
        ..ExecutionLimits::unlimited()
    };
    let err = run(source, 3, limits).unwrap_err();
    assert!(err.contains("Loop limit exceeded"), "{err}");
}

#[test]
fn iteration_limit_resets_every_bar() {
    // 600 iterations per bar stays under a 1,000 cap on every bar, even though
    // the run as a whole loops far more than that.
    let source = "//@version=5\nindicator(\"t\")\ns = 0\nfor i = 0 to 599\n    s += 1\nplot(s)\n";
    let limits = ExecutionLimits {
        max_loop_iterations_per_bar: Some(1_000),
        ..ExecutionLimits::unlimited()
    };
    let outputs = run(source, 50, limits).expect("within budget");
    assert_eq!(outputs.len(), 50);
}

#[test]
fn bar_time_limit_stops_a_slow_loop() {
    let source = "//@version=5\nindicator(\"t\")\nx = 0\nwhile true\n    x += 1\nplot(x)\n";
    let limits = ExecutionLimits {
        max_loop_iterations_per_bar: None,
        max_bar_duration: Some(Duration::from_millis(50)),
        cancel: None,
    };
    let started = Instant::now();
    let err = run(source, 3, limits).unwrap_err();
    assert!(err.contains("Time limit exceeded"), "{err}");
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[test]
fn cancel_flag_stops_execution() {
    let cancel = Arc::new(AtomicBool::new(true));
    let source = "//@version=5\nindicator(\"t\")\nplot(close)\n";
    let limits = ExecutionLimits {
        cancel: Some(cancel),
        ..ExecutionLimits::default()
    };
    let err = run(source, 3, limits).unwrap_err();
    assert!(err.contains("cancelled"), "{err}");
}

#[test]
fn hline_is_declared_once_not_per_bar() {
    let source = "//@version=5\nindicator(\"t\")\nhline(70)\nhline(30)\nplot(close)\n";
    let outputs = run(source, 200, ExecutionLimits::default()).unwrap();
    let last = outputs.last().unwrap();
    assert_eq!(count(|id| last.get_line(id), 1_000), 2);
}

#[test]
fn labels_are_capped_at_the_default_fifty() {
    let source = "//@version=5\nindicator(\"t\")\nlabel.new(bar_index, high, \"x\")\nplot(close)\n";
    let outputs = run(source, 200, ExecutionLimits::default()).unwrap();
    let last = outputs.last().unwrap();
    assert_eq!(count(|id| last.get_label(id), 1_000), 50);
    // The oldest are collected: the newest label survives, the first does not.
    assert!(last.get_label(199).is_some());
    assert!(last.get_label(0).is_none());
}

#[test]
fn max_labels_count_raises_the_cap() {
    let source = "//@version=5\nindicator(\"t\", max_labels_count=120)\nlabel.new(bar_index, high, \"x\")\nplot(close)\n";
    let outputs = run(source, 200, ExecutionLimits::default()).unwrap();
    assert_eq!(
        count(|id| outputs.last().unwrap().get_label(id), 1_000),
        120
    );
}

#[test]
fn deleting_a_label_frees_its_slot() {
    // Delete every label right after creating it, except on the last bar: the
    // deletions must not count against the cap or evict live labels.
    let source = "//@version=5\nindicator(\"t\", max_labels_count=5)\nl = label.new(bar_index, high, \"x\")\nif bar_index < 100\n    label.delete(l)\nplot(close)\n";
    let outputs = run(source, 101, ExecutionLimits::default()).unwrap();
    assert_eq!(count(|id| outputs.last().unwrap().get_label(id), 1_000), 1);
}

#[test]
fn hlines_survive_the_line_cap() {
    let source = "//@version=5\nindicator(\"t\", max_lines_count=3)\nh = hline(50)\nline.new(bar_index, low, bar_index, high)\nplot(close)\n";
    let outputs = run(source, 100, ExecutionLimits::default()).unwrap();
    let last = outputs.last().unwrap();
    // 3 capped lines plus the pinned hline (created first, id 0).
    assert_eq!(count(|id| last.get_line(id), 1_000), 4);
    assert!(last.get_line(0).is_some());
}

#[test]
fn arrays_are_capped_at_100k_elements() {
    let source = "//@version=5\nindicator(\"t\")\nvar a = array.new_float(0)\nfor i = 0 to 9999\n    array.push(a, close)\nplot(array.size(a))\n";
    let err = run(source, 20, ExecutionLimits::default()).unwrap_err();
    assert!(err.contains("Array is too large"), "{err}");

    let source =
        "//@version=5\nindicator(\"t\")\na = array.new_float(1000000000)\nplot(array.size(a))\n";
    let err = run(source, 1, ExecutionLimits::default()).unwrap_err();
    assert!(err.contains("Array is too large"), "{err}");
}

#[test]
fn drawings_can_be_listed_in_creation_order() {
    let source = "//@version=5\nindicator(\"t\", max_labels_count=3)\nlabel.new(bar_index, high, str.tostring(bar_index))\nplot(close)\n";
    let outputs = run(source, 10, ExecutionLimits::default()).unwrap();
    let texts: Vec<_> = outputs
        .last()
        .unwrap()
        .labels()
        .map(|(_, l)| l.text.clone())
        .collect();
    assert_eq!(texts, ["7", "8", "9"]);
}

#[test]
fn deep_nesting_is_rejected_before_it_overflows_the_stack() {
    // Debug frames are many times larger than release ones; give the test the room a release
    // build would not need.
    std::thread::Builder::new()
        .stack_size(64 << 20)
        .spawn(deep_nesting_cases)
        .unwrap()
        .join()
        .unwrap();
}

fn deep_nesting_cases() {
    // Nesting well within the limit still parses.
    let ok = format!(
        "//@version=5\nindicator(\"t\")\nx = {}1{}\nplot(x)\n",
        "(".repeat(60),
        ")".repeat(60)
    );
    run(&ok, 1, ExecutionLimits::default()).unwrap();

    for expr in [
        format!("{}1{}", "(".repeat(20_000), ")".repeat(20_000)),
        format!("1{}", " + 1".repeat(20_000)),
        format!("close{}", "[0]".repeat(20_000)),
        format!("{}1", "-".repeat(20_000)),
    ] {
        let source = format!("//@version=5\nindicator(\"t\")\nx = {expr}\nplot(x)\n");
        let err = run(&source, 1, ExecutionLimits::default()).unwrap_err();
        assert!(err.contains("nested too deeply"), "{err}");
    }
}

#[test]
fn matrices_and_strings_are_capped() {
    let source = "//@version=5\nindicator(\"t\")\nm = matrix.new<float>(100000, 100000, 0.0)\nplot(matrix.rows(m))\n";
    assert!(run(source, 1, ExecutionLimits::default())
        .unwrap_err()
        .contains("Matrix is too large"));

    let source = "//@version=5\nindicator(\"t\")\ns = str.repeat(\"abcdefgh\", 100000000)\nplot(str.length(s))\n";
    assert!(run(source, 1, ExecutionLimits::default())
        .unwrap_err()
        .contains("String is too long"));

    let source = "//@version=5\nindicator(\"t\")\nvar s = \"x\"\nfor i = 0 to 40\n    s := s + s\nplot(str.length(s))\n";
    assert!(run(source, 1, ExecutionLimits::default())
        .unwrap_err()
        .contains("String is too long"));
}
