//! TradingView idioms that real scripts depend on.

use pine_core::{DefaultPineOutput, PlotOutput};
use pine_lang::ScriptBuilder;

fn run(source: &str, bars: usize) -> Vec<DefaultPineOutput> {
    ScriptBuilder::<DefaultPineOutput>::with_code(source)
        .with_data(pine_data::synthetic(bars))
        .compile()
        .unwrap()
        .run()
        .unwrap()
        .outputs
}

#[test]
fn comparisons_ignore_float_rounding() {
    // 0.1 + 0.2 is 0.30000000000000004 in floating point; TradingView treats it as 0.3.
    let out = run(
        "//@version=5\nindicator(\"t\")\nx = 0.1 + 0.2\nplot(x < 0.3 ? 1 : 0, \"lt\")\nplot(x > 0.3 ? 1 : 0, \"gt\")\nplot(x == 0.3 ? 1 : 0, \"eq\")\nplot(x >= 0.3 ? 1 : 0, \"ge\")\nplot(0.29 < 0.3 ? 1 : 0, \"real\")\n",
        2,
    );
    let p = out.last().unwrap().plots();
    let v: Vec<f64> = p.iter().map(|p| p.series).collect();
    assert_eq!(v, vec![0.0, 0.0, 1.0, 1.0, 1.0]);
}
