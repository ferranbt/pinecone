//! What a host needs to build a settings form from a script's inputs, and to apply what the user picked.

use std::collections::HashMap;

use pine_core::{DefaultPineOutput, InputOutput, InputValue, PlotOutput};
use pine_lang::ScriptBuilder;

fn run(source: &str, inputs: &[(&str, InputValue)]) -> Vec<DefaultPineOutput> {
    let inputs: HashMap<String, InputValue> = inputs
        .iter()
        .map(|(k, v)| (k.to_string(), v.clone()))
        .collect();
    ScriptBuilder::<DefaultPineOutput>::with_code(source)
        .with_inputs(inputs)
        .with_data(pine_data::synthetic(5))
        .compile()
        .unwrap()
        .run()
        .unwrap()
        .outputs
}

#[test]
fn inputs_carry_options_tooltip_and_inline() {
    let out = run(
        "//@version=5\nindicator(\"t\")\nm = input.string(\"EMA\", \"Type\", options=[\"SMA\", \"EMA\"], tooltip=\"Average\", inline=\"a\", group=\"G\")\nn = input.int(3, \"Len\", options=[3, 5], inline=\"a\", confirm=false, display=display.none)\nplot(close)\n",
        &[],
    );
    let inputs = out.last().unwrap().inputs();
    assert_eq!(
        inputs[0].options,
        vec![InputValue::Str("SMA".into()), InputValue::Str("EMA".into())]
    );
    assert_eq!(inputs[0].tooltip, "Average");
    assert_eq!(inputs[0].inline, "a");
    assert_eq!(
        inputs[1].options,
        vec![InputValue::Int(3), InputValue::Int(5)]
    );
}

#[test]
fn source_inputs_follow_overrides() {
    let src =
        "//@version=5\nindicator(\"t\")\ns = input.source(close, \"Src\")\nplot(s)\nplot(high)\n";
    let out = run(src, &[("Src", InputValue::Str("high".into()))]);
    let bar = out.last().unwrap();
    assert_eq!(bar.plots()[0].series, bar.plots()[1].series);
    assert_eq!(bar.inputs()[0].value, InputValue::Str("high".into()));
    let options = &bar.inputs()[0].options;
    assert!(
        options.contains(&InputValue::Str("hl2".into())),
        "the built-in sources are the choices"
    );
}

#[test]
fn color_inputs_follow_hex_overrides() {
    let src = "//@version=5\nindicator(\"t\")\nc = input.color(color.red, \"Col\")\nplot(close, color=c)\n";
    let out = run(src, &[("Col", InputValue::Str("#00ff00".into()))]);
    let c = out.last().unwrap().plots()[0].color.clone().unwrap();
    assert_eq!((c.r, c.g, c.b), (0, 255, 0));
}
