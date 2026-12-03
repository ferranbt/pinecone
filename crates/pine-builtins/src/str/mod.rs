use pine_builtin_macro::BuiltinFunction;
use pine_core::{PineOutput, PineVersion};
use pine_interpreter::{Interpreter, RuntimeError, Value};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

/// Translate a Pine (Java `SimpleDateFormat`) date format into a `chrono`
/// `strftime` format. Longer tokens are replaced first so `MMMM`/`MMM`/`MM` do
/// not collide, and single-quoted runs (the `'T'` in the default) are literal.
fn java_to_chrono(fmt: &str) -> String {
    fmt.replace("yyyy", "%Y")
        .replace("yy", "%y")
        .replace("MMMM", "%B")
        .replace("MMM", "%b")
        .replace("MM", "%m")
        .replace("dd", "%d")
        .replace("HH", "%H")
        .replace("hh", "%I")
        .replace("mm", "%M")
        .replace("ss", "%S")
        .replace('Z', "%z")
        .replace('\'', "")
}

/// str.format_time(time, format, timezone) - Format a UNIX-ms timestamp. The
/// timezone is ignored (times are formatted in UTC).
#[derive(BuiltinFunction)]
#[builtin(name = "str.format_time")]
struct StrFormatTime {
    time: f64,
    #[arg(default = "yyyy-MM-dd'T'HH:mm:ssZ")]
    format: String,
    #[arg(default = "")]
    timezone: String,
}

impl StrFormatTime {
    fn execute<O: PineOutput>(&self, _ctx: &mut Interpreter<O>) -> Result<Value<O>, RuntimeError> {
        let _ = &self.timezone;
        let Some(dt) = chrono::DateTime::from_timestamp_millis(self.time as i64) else {
            return Ok(Value::Na);
        };
        Ok(Value::String(
            dt.format(&java_to_chrono(&self.format)).to_string(),
        ))
    }
}

/// str.length(string) - Returns the length of a string
#[derive(BuiltinFunction)]
#[builtin(name = "str.length")]
struct StrLength {
    string: String,
}

impl StrLength {
    fn execute<O: PineOutput>(&self, _ctx: &mut Interpreter<O>) -> Result<Value<O>, RuntimeError> {
        Ok(Value::Number(self.string.len() as f64))
    }
}

/// str.lower(source) - Converts string to lowercase
#[derive(BuiltinFunction)]
#[builtin(name = "str.lower")]
struct StrLower {
    source: String,
}

impl StrLower {
    fn execute<O: PineOutput>(&self, _ctx: &mut Interpreter<O>) -> Result<Value<O>, RuntimeError> {
        Ok(Value::String(self.source.to_lowercase()))
    }
}

/// str.upper(source) - Converts string to uppercase
#[derive(BuiltinFunction)]
#[builtin(name = "str.upper")]
struct StrUpper {
    source: String,
}

impl StrUpper {
    fn execute<O: PineOutput>(&self, _ctx: &mut Interpreter<O>) -> Result<Value<O>, RuntimeError> {
        Ok(Value::String(self.source.to_uppercase()))
    }
}

/// str.contains(source, str) - Checks if source contains substring
#[derive(BuiltinFunction)]
#[builtin(name = "str.contains")]
struct StrContains {
    source: String,
    str: String,
}

impl StrContains {
    fn execute<O: PineOutput>(&self, _ctx: &mut Interpreter<O>) -> Result<Value<O>, RuntimeError> {
        Ok(Value::Bool(self.source.contains(&self.str)))
    }
}

/// str.startswith(source, str) - Checks if source starts with substring
#[derive(BuiltinFunction)]
#[builtin(name = "str.startswith")]
struct StrStartsWith {
    source: String,
    str: String,
}

impl StrStartsWith {
    fn execute<O: PineOutput>(&self, _ctx: &mut Interpreter<O>) -> Result<Value<O>, RuntimeError> {
        Ok(Value::Bool(self.source.starts_with(&self.str)))
    }
}

/// str.endswith(source, str) - Checks if source ends with substring
#[derive(BuiltinFunction)]
#[builtin(name = "str.endswith")]
struct StrEndsWith {
    source: String,
    str: String,
}

impl StrEndsWith {
    fn execute<O: PineOutput>(&self, _ctx: &mut Interpreter<O>) -> Result<Value<O>, RuntimeError> {
        Ok(Value::Bool(self.source.ends_with(&self.str)))
    }
}

/// str.substring(source, begin_pos, end_pos) - Extracts substring
#[derive(BuiltinFunction)]
#[builtin(name = "str.substring")]
struct StrSubstring {
    source: String,
    begin_pos: f64,
    #[arg(default = -1.0)]
    end_pos: f64,
}

impl StrSubstring {
    fn execute<O: PineOutput>(&self, _ctx: &mut Interpreter<O>) -> Result<Value<O>, RuntimeError> {
        let begin = self.begin_pos as usize;
        let end = if self.end_pos < 0.0 {
            self.source.len()
        } else {
            (self.end_pos as usize).min(self.source.len())
        };

        if begin >= self.source.len() || begin >= end {
            return Ok(Value::String(String::new()));
        }

        // Handle UTF-8 correctly by using char indices
        let chars: Vec<char> = self.source.chars().collect();
        let result: String = chars[begin..end.min(chars.len())].iter().collect();
        Ok(Value::String(result))
    }
}

/// str.replace(source, target, replacement, occurrence) - Replaces Nth occurrence
#[derive(BuiltinFunction)]
#[builtin(name = "str.replace")]
struct StrReplace {
    source: String,
    target: String,
    replacement: String,
    #[arg(default = 0.0)]
    occurrence: f64,
}

impl StrReplace {
    fn execute<O: PineOutput>(&self, _ctx: &mut Interpreter<O>) -> Result<Value<O>, RuntimeError> {
        let occurrence = self.occurrence as usize;
        let mut result = self.source.clone();

        if let Some(pos) = self
            .source
            .match_indices(&self.target)
            .nth(occurrence)
            .map(|(i, _)| i)
        {
            result.replace_range(pos..pos + self.target.len(), &self.replacement);
        }

        Ok(Value::String(result))
    }
}

/// str.replace_all(source, target, replacement) - Replaces all occurrences
#[derive(BuiltinFunction)]
#[builtin(name = "str.replace_all")]
struct StrReplaceAll {
    source: String,
    target: String,
    replacement: String,
}

impl StrReplaceAll {
    fn execute<O: PineOutput>(&self, _ctx: &mut Interpreter<O>) -> Result<Value<O>, RuntimeError> {
        Ok(Value::String(
            self.source.replace(&self.target, &self.replacement),
        ))
    }
}

/// str.split(string, separator) - Splits string into array
#[derive(BuiltinFunction)]
#[builtin(name = "str.split")]
struct StrSplit {
    string: String,
    separator: String,
}

impl StrSplit {
    fn execute<O: PineOutput>(&self, _ctx: &mut Interpreter<O>) -> Result<Value<O>, RuntimeError> {
        let parts: Vec<Value<O>> = self
            .string
            .split(&self.separator)
            .map(|s| Value::String(s.to_string()))
            .collect();
        Ok(Value::Array(Rc::new(RefCell::new(parts))))
    }
}

/// str.tonumber(string) - Converts string to number
#[derive(BuiltinFunction)]
#[builtin(name = "str.tonumber")]
struct StrToNumber {
    string: String,
}

impl StrToNumber {
    fn execute<O: PineOutput>(&self, _ctx: &mut Interpreter<O>) -> Result<Value<O>, RuntimeError> {
        match self.string.trim().parse::<f64>() {
            Ok(num) => Ok(Value::Number(num)),
            Err(_) => Ok(Value::Na),
        }
    }
}

/// str.tostring(value, format) - Converts value to string
#[derive(BuiltinFunction)]
#[builtin(name = "str.tostring")]
struct StrToString<O: PineOutput> {
    value: Value<O>,
    /// A `format.*` or `#.###` pattern. Accepted but not yet applied, so the
    /// rendering below is the default one.
    #[arg(default = String::new())]
    format: String,
}

impl<O: PineOutput> StrToString<O> {
    fn execute(&self, _ctx: &mut Interpreter<O>) -> Result<Value<O>, RuntimeError> {
        let _ = &self.format;
        Ok(Value::String(render_value(&self.value)))
    }
}

/// Render a value the way `str.tostring` does. Arrays render their elements the
/// same way inside `[...]`, matching Pine (`str.tostring([102]) == "[102]"`).
fn render_value<O: PineOutput>(value: &Value<O>) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Int(n) => n.to_string(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => if *b { "true" } else { "false" }.to_string(),
        Value::Na => "NaN".to_string(),
        Value::Color(color) => {
            format!("rgba({}, {}, {}, {})", color.r, color.g, color.b, color.t)
        }
        Value::Array(arr) => {
            let parts: Vec<String> = arr.borrow().iter().map(render_value).collect();
            format!("[{}]", parts.join(", "))
        }
        Value::Series(series) => render_value(&series.current),
        Value::Object { type_name, .. } => format!("[Object:{}]", type_name),
        Value::Function { .. } => "[Function]".to_string(),
        Value::BuiltinFunction(_) => "[BuiltinFunction]".to_string(),
        Value::Expr(_) => "[Expr]".to_string(),
        Value::Type { name, .. } => format!("[Type:{}]", name),
        Value::Enum {
            enum_name,
            field_name,
            ..
        } => format!("{}::{}", enum_name, field_name),
        Value::Matrix { data, .. } => {
            let matrix_ref = data.borrow();
            let rows = matrix_ref.len();
            let cols = if rows > 0 { matrix_ref[0].len() } else { 0 };
            format!("[Matrix:{}x{}]", rows, cols)
        }
        Value::Map { data, .. } => {
            let parts: Vec<String> = data
                .borrow()
                .iter()
                .map(|(k, v)| format!("{}={}", render_value(k), render_value(v)))
                .collect();
            format!("{{{}}}", parts.join(", "))
        }
    }
}

/// str.pos(source, str) - Returns position of substring
#[derive(BuiltinFunction)]
#[builtin(name = "str.pos")]
struct StrPos {
    source: String,
    str: String,
}

impl StrPos {
    fn execute<O: PineOutput>(&self, _ctx: &mut Interpreter<O>) -> Result<Value<O>, RuntimeError> {
        // The spec: "the position of the first occurrence ..., 'na' otherwise".
        match self.source.find(&self.str) {
            Some(pos) => Ok(Value::Int(pos as i64)),
            None => Ok(Value::Na),
        }
    }
}

/// str.repeat(source, count) - Repeats string count times
#[derive(BuiltinFunction)]
#[builtin(name = "str.repeat")]
struct StrRepeat {
    source: String,
    count: f64,
}

impl StrRepeat {
    fn execute<O: PineOutput>(&self, _ctx: &mut Interpreter<O>) -> Result<Value<O>, RuntimeError> {
        let count = self.count.max(0.0) as usize;
        pine_interpreter::check_string_len(self.source.len().saturating_mul(count))?;
        Ok(Value::String(self.source.repeat(count)))
    }
}

/// str.trim(source) - Strip leading and trailing whitespace.
#[derive(BuiltinFunction)]
#[builtin(name = "str.trim")]
struct StrTrim {
    source: String,
}

impl StrTrim {
    fn execute<O: PineOutput>(&self, _ctx: &mut Interpreter<O>) -> Result<Value<O>, RuntimeError> {
        Ok(Value::String(self.source.trim().to_string()))
    }
}

/// str.match(source, regex) - The first substring matching `regex`, else empty.
#[derive(BuiltinFunction)]
#[builtin(name = "str.match")]
struct StrMatch {
    source: String,
    regex: String,
}

impl StrMatch {
    fn execute<O: PineOutput>(&self, _ctx: &mut Interpreter<O>) -> Result<Value<O>, RuntimeError> {
        let matched = regex::Regex::new(&self.regex)
            .ok()
            .and_then(|re| re.find(&self.source).map(|m| m.as_str().to_string()))
            .unwrap_or_default();
        Ok(Value::String(matched))
    }
}

/// str.format(formatString, ...args) - Substitute `{N}` placeholders with the
/// Nth argument. A trailing format spec (`{0,number,#.##}`) is accepted but not
/// applied; `{{`/`}}` are literal braces. Fully variadic since the macro can't
/// place a fixed parameter before a variadic one — the format string is arg 0.
#[derive(BuiltinFunction)]
#[builtin(name = "str.format")]
struct StrFormat<O: PineOutput> {
    #[arg(variadic)]
    parts: Vec<Value<O>>,
}

impl<O: PineOutput> StrFormat<O> {
    fn execute(&self, _ctx: &mut Interpreter<O>) -> Result<Value<O>, RuntimeError> {
        let Some((format_string, args)) = self.parts.split_first() else {
            return Ok(Value::String(String::new()));
        };
        Ok(Value::String(format_with(
            &format_value(format_string),
            args,
        )))
    }
}

/// `str.format`: `{0}`, `{1,number,#.##}`… replaced by the arguments (the
/// pattern after the index is ignored); `{{`/`}}` are literal braces. Also the
/// message formatting of `log.info(formatString, arg0, …)`.
pub(crate) fn format_with<O: PineOutput>(format_string: &str, args: &[Value<O>]) -> String {
    {
        let mut out = String::new();
        let mut chars = format_string.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                '{' if chars.peek() == Some(&'{') => {
                    chars.next();
                    out.push('{');
                }
                '}' if chars.peek() == Some(&'}') => {
                    chars.next();
                    out.push('}');
                }
                '{' => {
                    let inner: String = chars.by_ref().take_while(|&c| c != '}').collect();
                    let index = inner
                        .split(',')
                        .next()
                        .unwrap_or("")
                        .trim()
                        .parse::<usize>();
                    match index.ok().and_then(|i| args.get(i)) {
                        Some(value) => out.push_str(&format_value(value)),
                        None => out.push_str(&format!("{{{inner}}}")),
                    }
                }
                _ => out.push(c),
            }
        }
        out
    }
}

/// Renders a value for `str.format`.
fn format_value<O: PineOutput>(v: &Value<O>) -> String {
    match v {
        // An untyped builtin (log.*) gets a series as is: format its current value.
        Value::Series(series) => format_value(&series.current),
        Value::Int(n) => n.to_string(),
        Value::Number(n) if n.fract() == 0.0 && n.is_finite() => (*n as i64).to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        Value::Bool(b) => b.to_string(),
        Value::Na => "NaN".to_string(),
        other => format!("{other:?}"),
    }
}

/// Register all str namespace functions and return the namespace object
pub fn register<O: PineOutput>(version: PineVersion) -> HashMap<String, Value<O>> {
    let mut str_ns: HashMap<String, Value<O>> = std::collections::HashMap::new();

    str_ns.insert("length".to_string(), StrLength::builtin_value::<O>());
    str_ns.insert("lower".to_string(), StrLower::builtin_value::<O>());
    str_ns.insert("upper".to_string(), StrUpper::builtin_value::<O>());
    str_ns.insert("contains".to_string(), StrContains::builtin_value::<O>());
    str_ns.insert(
        "startswith".to_string(),
        StrStartsWith::builtin_value::<O>(),
    );
    str_ns.insert("endswith".to_string(), StrEndsWith::builtin_value::<O>());
    str_ns.insert("substring".to_string(), StrSubstring::builtin_value::<O>());
    str_ns.insert("replace".to_string(), StrReplace::builtin_value::<O>());
    str_ns.insert(
        "replace_all".to_string(),
        StrReplaceAll::builtin_value::<O>(),
    );
    str_ns.insert("split".to_string(), StrSplit::builtin_value::<O>());
    str_ns.insert("tonumber".to_string(), StrToNumber::builtin_value::<O>());
    str_ns.insert("tostring".to_string(), StrToString::<O>::builtin_value());
    str_ns.insert("pos".to_string(), StrPos::builtin_value::<O>());
    str_ns.insert("repeat".to_string(), StrRepeat::builtin_value::<O>());
    str_ns.insert("trim".to_string(), StrTrim::builtin_value::<O>());
    str_ns.insert("match".to_string(), StrMatch::builtin_value::<O>());
    str_ns.insert("format".to_string(), StrFormat::<O>::builtin_value());
    str_ns.insert(
        "format_time".to_string(),
        StrFormatTime::builtin_value::<O>(),
    );

    let mut out: HashMap<String, Value<O>> = HashMap::new();

    // `str.*` has been a namespace since v4; `tostring`/`tonumber` only moved
    // into it in v5, so before then they are global instead.
    if version < PineVersion::V5 {
        for name in ["tostring", "tonumber"] {
            let func = str_ns.remove(name).expect("registered above");
            out.insert(name.to_string(), func);
        }
    }

    out.insert(
        "str".to_string(),
        Value::Object {
            type_name: "str".to_string(),
            fields: Rc::new(RefCell::new(str_ns)),
            call: None,
            value: None,
        },
    );
    out
}

#[cfg(test)]
mod tests {
    use super::java_to_chrono;

    #[test]
    fn translates_pine_date_formats() {
        // The default format: the quoted `'T'` is literal, `Z` is the zone.
        assert_eq!(
            java_to_chrono("yyyy-MM-dd'T'HH:mm:ssZ"),
            "%Y-%m-%dT%H:%M:%S%z"
        );
        // Month name width and the 12-hour clock.
        assert_eq!(java_to_chrono("MMMM dd, yyyy"), "%B %d, %Y");
        assert_eq!(java_to_chrono("MMM"), "%b");
        assert_eq!(java_to_chrono("hh:mm"), "%I:%M");
        // Month (`MM`) and minute (`mm`) are distinguished by case, not order.
        assert_eq!(java_to_chrono("MM/mm"), "%m/%M");
        // Two-digit year.
        assert_eq!(java_to_chrono("yy"), "%y");
    }
}
