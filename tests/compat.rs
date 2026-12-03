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
fn hex_color_literals_are_colors() {
    let out = run(
        "//@version=5\nindicator(\"t\")\nplot(close, color=#ff6d00)\nplot(open, color=#2962ff80)\nhline(0, color=#787b86)\n",
        3,
    );
    let plots = out.last().unwrap().plots();
    let c = plots[0].color.as_ref().unwrap();
    assert_eq!((c.r, c.g, c.b, c.t), (0xff, 0x6d, 0x00, 0));
    let c = plots[1].color.as_ref().unwrap();
    assert_eq!((c.r, c.g, c.b), (0x29, 0x62, 0xff));
    assert_eq!(c.t, 50, "alpha 0x80 is about half transparent");
}

#[test]
fn ta_tr_is_a_value_and_a_function() {
    let out = run(
        "//@version=5\nindicator(\"t\")\nplot(ta.tr, \"value\")\nplot(ta.tr(false), \"call\")\nplot(ta.sma(ta.tr, 3), \"avg\")\n",
        30,
    );
    for bar in &out {
        let plots = bar.plots();
        let (value, call) = (plots[0].series, plots[1].series);
        assert!(
            value == call || (value.is_nan() && call.is_nan()),
            "{value} vs {call}"
        );
    }
    assert!(out.last().unwrap().plots()[2].series.is_finite());
}

#[test]
fn ta_tr_handles_the_first_bar_as_tradingview_does() {
    // No previous close: ta.tr / ta.tr(false) are na, ta.tr(true) is high - low.
    let out = run(
        "//@version=5\nindicator(\"t\")\nplot(ta.tr)\nplot(ta.tr(false))\nplot(ta.tr(true))\nplot(high - low)\n",
        2,
    );
    let first = out[0].plots();
    assert!(first[0].series.is_nan());
    assert!(first[1].series.is_nan());
    assert_eq!(first[2].series, first[3].series);
    assert!(out[1].plots()[0].series.is_finite());
}
