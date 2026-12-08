//! Compatibility regressions for TradingView behaviour.

use pine_core::DefaultPineOutput;
use pine_lang::ScriptBuilder;

#[test]
fn arrays_of_drawing_objects() {
    let source = "//@version=5\nindicator(\"t\", overlay = true)\nvar boxes = array.new<box>()\nvar lines = array.new<line>()\nvar labels = array.new<label>()\nif barstate.islast\n    array.push(boxes, box.new(bar_index - 1, high, bar_index, low))\nplot(array.size(boxes))\n";
    let out = ScriptBuilder::<DefaultPineOutput>::with_code(source)
        .with_data(pine_data::synthetic(5))
        .compile()
        .unwrap()
        .run()
        .unwrap();
    assert!(!out.outputs.is_empty());
}
