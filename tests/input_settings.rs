//! Input metadata a host reads to build a settings form. Override behavior is covered by the
//! `basics/inputs*.pine` integration tests; this checks what a script cannot log.

use pine_core::{DefaultPineOutput, InputOutput, InputValue};
use pine_lang::ScriptBuilder;

#[test]
fn inputs_carry_settings_metadata() {
    let source = "//@version=5\nindicator(\"t\")\nm = input.string(\"EMA\", \"Type\", options=[\"SMA\", \"EMA\"], tooltip=\"Average\", inline=\"a\", group=\"G\")\nn = input.int(3, \"Len\", options=[3, 5], inline=\"a\", confirm=true, display=display.none)\ns = input.source(close, \"Src\")\nplot(close)\n";
    let out = ScriptBuilder::<DefaultPineOutput>::with_code(source)
        .with_data(pine_data::synthetic(2))
        .compile()
        .unwrap()
        .run()
        .unwrap()
        .outputs;
    let inputs = out.last().unwrap().inputs();
    assert_eq!(
        inputs[0].options,
        vec![InputValue::Str("SMA".into()), InputValue::Str("EMA".into())]
    );
    assert_eq!(
        (
            inputs[0].tooltip.as_str(),
            inputs[0].inline.as_str(),
            inputs[0].group.as_str()
        ),
        ("Average", "a", "G")
    );
    assert_eq!(
        inputs[1].options,
        vec![InputValue::Int(3), InputValue::Int(5)]
    );
    assert!(inputs[1].confirm);
    assert!(!inputs[1].display.is_empty());
    assert!(
        inputs[2].options.contains(&InputValue::Str("hl2".into())),
        "a source input offers the built-in sources"
    );
}
