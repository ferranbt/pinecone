mod num;
mod signature;

pub use num::Num;
pub use signature::{BuiltinSignature, Param, ParamType};

use pine_core::{Color, DefaultPineOutput, PineOutput, PineVersion, SeriesBuffer, MAX_LOOKBACK};

use pine_ast::{
    walk_expr, Argument, BinOp, Expr, Literal, MethodParam, Program, Stmt, TypeField, UnOp, Visitor,
};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use thiserror::Error;

pub use pine_core::LibraryLoader;

/// Convert a builtin call argument into a custom parameter type — one that isn't
/// a macro primitive (`String`, `f64`, `bool`, `Color`, `Value`, `Num`).
///
/// The rule: the type implements [`serde::Deserialize`] and is deserialized from
/// the argument's `Value::String`, so a fieldless enum with
/// `#[serde(rename_all = "snake_case")]` accepts the lowercase constants scripts
/// write (`"close"`, `"signed"`, …). On mismatch the error names the argument and
/// — for an enum — lists the accepted variants.
pub trait FromArg<O: PineOutput>: Sized {
    fn from_arg(arg: &str, value: &Value<O>) -> Result<Self, RuntimeError>;
}

impl<O: PineOutput, T: serde::de::DeserializeOwned> FromArg<O> for T {
    fn from_arg(arg: &str, value: &Value<O>) -> Result<Self, RuntimeError> {
        let s = value
            .as_string()
            .map_err(|_| RuntimeError::TypeError(format!("`{arg}` expects a string constant")))?;
        let de = serde::de::value::StrDeserializer::<serde::de::value::Error>::new(s.as_str());
        T::deserialize(de).map_err(|e| RuntimeError::TypeError(format!("`{arg}`: {e}")))
    }
}

/// Bind `name` to `var` in `scope`. A name already bound there keeps its
/// history: a variable is one series across bars however often it is assigned.
fn rebind<O: PineOutput>(scope: &mut FastMap<String, Variable<O>>, name: String, var: Variable<O>) {
    match scope.get_mut(&name) {
        Some(existing) => {
            existing.value = var.value;
            existing.is_const = var.is_const;
            existing.is_var_persistent = var.is_var_persistent;
        }
        None => {
            scope.insert(name, var);
        }
    }
}

/// Whether a binding carries history at all: const bindings (the builtin
/// namespaces, and user constants) and callables do not, and a value-carrying
/// object (`time`, …) is committed separately, since its value is computed.
fn carries_history<O: PineOutput>(var: &Variable<O>) -> bool {
    !var.is_const
        && !matches!(
            var.value,
            Value::Function { .. }
                | Value::BuiltinFunction(_)
                | Value::Type { .. }
                | Value::Expr(_)
                | Value::Object { value: Some(_), .. }
        )
}

/// The names a program subscripts (`name[n]`), collected once so that only the
/// value-carrying objects a script actually looks back on are committed.
struct SubscriptedNames(FastSet<String>);

impl Visitor for SubscriptedNames {
    fn visit_expr(&mut self, expr: &Expr) {
        if let Expr::Index { expr: inner, .. } = expr {
            if let Expr::Variable { name, .. } = inner.as_ref() {
                self.0.insert(name.clone());
            }
        }
        walk_expr(self, expr);
    }
}

/// Record `value` as what `var` held on the bar that just finished, in the
/// binding's slot of the history arena — allocated on its first commit, so a
/// binding that is never committed costs nothing there.
fn push_history<O: PineOutput>(
    histories: &mut Vec<SeriesBuffer<Value<O>>>,
    var: &mut Variable<O>,
    value: Value<O>,
) {
    let id = *var.history.get_or_insert_with(|| {
        histories.push(SeriesBuffer::default());
        (histories.len() - 1) as u32
    });
    histories[id as usize].push(value, MAX_LOOKBACK);
}

/// Commit the bar's final value of `var` as history, so `name[1]` reads it on
/// the next bar. Only for bindings that [`carries_history`].
fn commit_binding<O: PineOutput>(
    histories: &mut Vec<SeriesBuffer<Value<O>>>,
    var: &mut Variable<O>,
) {
    let value = match &var.value {
        // A series commits the number it held, so a lookback reads as a plain value.
        Value::Series(series) => (*series.current).clone(),
        other => other.clone(),
    };
    push_history(histories, var, value);
}

/// Interned ids for call-site nodes reached inside a user function start here,
/// above any id the parser assigns, so the two never collide.
const NESTED_SITE_BASE: u32 = 1 << 31;

/// Apply a numeric binary operator under Pine's int/float rule (see [`Num`]).
/// An na operand, a non-numeric operand, or a `None` from `op` (a zero divisor)
/// all yield `na`.
fn numeric_op<O: PineOutput>(
    left: &Value<O>,
    right: &Value<O>,
    op: impl Fn(Num, Num) -> Option<Num>,
) -> Result<Value<O>, RuntimeError> {
    // Reject a genuinely non-numeric operand (a string), while letting na through.
    left.to_number()?;
    right.to_number()?;

    match (left.as_num(), right.as_num()) {
        (Some(a), Some(b)) => Ok(op(a, b).map_or(Value::Na, Value::from)),
        _ => Ok(Value::Na),
    }
}

/// The longest string a script may build, in bytes.
pub const MAX_STRING_LEN: usize = 1 << 20;

/// Reject building a string longer than [`MAX_STRING_LEN`], so repeated
/// concatenation cannot exhaust memory.
pub fn check_string_len(len: usize) -> Result<(), RuntimeError> {
    if len > MAX_STRING_LEN {
        return Err(RuntimeError::UserError(format!(
            "String is too long: {len} bytes, the maximum is {MAX_STRING_LEN}"
        )));
    }
    Ok(())
}

#[derive(Error, Debug)]
pub enum RuntimeError {
    #[error("Variable '{0}' not found")]
    UndefinedVariable(String),

    #[error("Type error: {0}")]
    TypeError(String),

    #[error("Division by zero")]
    DivisionByZero,

    #[error("Index out of bounds: {0}")]
    IndexOutOfBounds(usize),

    #[error("Cannot iterate: from={0}, to={1}")]
    InvalidForLoop(f64, f64),

    #[error("Break statement outside of loop")]
    BreakOutsideLoop,

    #[error("Continue statement outside of loop")]
    ContinueOutsideLoop,

    #[error("Library error: {0}")]
    LibraryError(String),

    #[error("Cannot reassign const variable '{0}'")]
    ConstReassignment(String),

    #[error("{0}")]
    UserError(String),

    #[error("Loop limit exceeded: more than {0} loop iterations on a single bar")]
    LoopLimitExceeded(u64),

    #[error("Time limit exceeded: a single bar ran longer than {0} ms")]
    TimeLimitExceeded(u128),

    #[error("Execution cancelled")]
    Cancelled,
}

/// Bounds on how much work a script may do, so a host can run untrusted
/// scripts without a runaway loop wedging the thread it runs on.
///
/// Loop iterations are counted across every loop a bar executes. The time
/// limit and the cancel flag are checked at the start of each bar and every
/// [`ExecutionLimits::CHECK_INTERVAL`] loop iterations, so they stay cheap
/// while still stopping a tight loop promptly.
#[derive(Clone, Debug)]
pub struct ExecutionLimits {
    /// Maximum loop iterations (all `for`/`for…in`/`while` loops combined) on
    /// a single bar. `None` disables the limit.
    pub max_loop_iterations_per_bar: Option<u64>,
    /// Maximum wall time a single bar may run. `None` disables the limit.
    pub max_bar_duration: Option<std::time::Duration>,
    /// Set from another thread to stop the script at the next check.
    pub cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
}

impl ExecutionLimits {
    /// Loop iterations between checks of the clock and the cancel flag.
    pub const CHECK_INTERVAL: u64 = 64;

    /// No limits: the historical behaviour.
    pub fn unlimited() -> Self {
        Self {
            max_loop_iterations_per_bar: None,
            max_bar_duration: None,
            cancel: None,
        }
    }
}

impl Default for ExecutionLimits {
    /// A generous iteration cap that legitimate scripts never reach, so an
    /// accidental infinite loop fails instead of hanging. No time limit.
    fn default() -> Self {
        Self {
            max_loop_iterations_per_bar: Some(1_000_000),
            max_bar_duration: None,
            cancel: None,
        }
    }
}

/// Control flow signals for loops
#[derive(Debug, Clone, PartialEq)]
enum LoopControl {
    None,
    Break,
    Continue,
}

/// Variable storage with const qualifier tracking. Deliberately not `Clone`: a
/// binding is moved between scopes, never duplicated, and its history lives in
/// the interpreter's arena rather than here.
struct Variable<O: PineOutput = DefaultPineOutput> {
    value: Value<O>,
    is_const: bool,
    /// true when declared with `var`/`varip` — this variable survives function call boundaries
    is_var_persistent: bool,
    /// This binding's slot in [`Interpreter::histories`], once the end-of-bar
    /// commit has recorded a value for it. `name[n]` reads that slot.
    history: Option<u32>,
}

impl<O: PineOutput> Variable<O> {
    fn new(value: Value<O>, is_const: bool, is_var_persistent: bool) -> Self {
        Self {
            value,
            is_const,
            is_var_persistent,
            history: None,
        }
    }
}

/// Represents a time series with an identifier and current value
#[derive(Clone, Debug)]
pub struct Series<O: PineOutput = DefaultPineOutput> {
    pub id: String,
    pub current: Box<Value<O>>,
    pub history: Option<Rc<RefCell<SeriesBuffer<f64>>>>,
}

/// The lazy scalar an object carries, so a single name can be *both* a namespace
/// and a value: `dayofweek.monday` reads a member while bare `dayofweek` invokes
/// this to get the current day. Computed from live interpreter state on each use
/// (never called with `()`), so there is no per-bar value to keep refreshed.
pub type ObjectValueFn<O> = Rc<dyn Fn(&mut Interpreter<O>) -> Result<Value<O>, RuntimeError>>;

pub type PerBarAdvance<O> = Rc<dyn Fn(&mut Interpreter<O>)>;

/// The insertion-ordered key/value pairs backing a [`Value::Map`].
pub type MapEntries<O> = Rc<RefCell<Vec<(Value<O>, Value<O>)>>>;

/// The named members backing a namespace object — the `fields` of a
/// [`Value::Object`], and what an `import` caches per library path.
pub type ObjectFields<O> = Rc<RefCell<HashMap<String, Value<O>>>>;

/// A map on the evaluation path. Keys are short identifiers (or small ints)
type FastMap<K, V> = HashMap<K, V, ahash::RandomState>;
type FastSet<K> = HashSet<K, ahash::RandomState>;

/// Value types in the interpreter
#[derive(Clone)]
pub enum Value<O: PineOutput> {
    Int(i64),
    Number(f64),
    String(String),
    Bool(bool),
    Na,                                // PineScript's N/A value
    Array(Rc<RefCell<Vec<Value<O>>>>), // Mutable shared array reference
    Series(Series<O>),                 // Time series - ID and current value only
    Object {
        type_name: String, // The type name of this object (e.g., "InfoLabel")
        fields: Rc<RefCell<HashMap<String, Value<O>>>>, // Dictionary/Object with string keys
        call: Option<Builtin<O>>,
        value: Option<ObjectValueFn<O>>,
    },
    /// A user-defined function. The AST is shared, not copied, since a call
    /// clones the function's value on every invocation.
    Function {
        params: Rc<[pine_ast::FunctionParam]>,
        body: Rc<[Stmt]>,
    },
    BuiltinFunction(Builtin<O>), // Builtin callable plus the arguments it accepts
    /// An unevaluated expression, passed to a builtin that captured it (a lazy
    /// parameter) to run in another context — e.g. `request.security`.
    Expr(Rc<Expr>),
    Type {
        name: String,
        fields: Vec<TypeField>,
    }, // User-defined type
    Enum {
        enum_name: String,  // The enum type name (e.g., "Signal")
        field_name: String, // The specific field/member name (e.g., "buy")
        title: String,      // The title of this enum member
    }, // Enum member value
    Color(Color), // Color value
    Matrix {
        element_type: String, // Type of elements: "int", "float", "string", "bool"
        data: Rc<RefCell<Vec<Vec<Value<O>>>>>, // 2D matrix - mutable shared reference to rows of columns
    },
    Map {
        key_type: String,
        value_type: String,
        data: MapEntries<O>,
    },
}

impl<O: PineOutput> From<Num> for Value<O> {
    /// A [`Num`] carries its own type, so it lands on the matching variant.
    fn from(n: Num) -> Self {
        match n {
            Num::Int(n) => Value::Int(n),
            Num::Float(n) => Value::Number(n),
        }
    }
}

/// Whether two numbers compare as equal. TradingView compares floats with a
/// small relative tolerance, so a value that differs from another only by
/// floating-point rounding (`733.92` against a computed `733.9200000000001`)
/// is neither less nor greater than it: a SuperTrend whose close lands exactly
/// on its level does not flip.
pub fn close_enough(a: f64, b: f64) -> bool {
    (a - b).abs() <= 1e-10 * a.abs().max(b.abs())
}

/// A `#RRGGBB` or `#RRGGBBAA` literal. Pine's alpha byte (FF opaque) becomes its 0-100
/// transparency (0 opaque).
pub fn hex_color(hex: &str) -> Option<Color> {
    let digits = hex.strip_prefix('#')?;
    let byte = |i: usize| u8::from_str_radix(digits.get(i..i + 2)?, 16).ok();
    let (r, g, b) = (byte(0)?, byte(2)?, byte(4)?);
    let t = match digits.len() {
        6 => 0,
        8 => ((255 - u32::from(byte(6)?)) * 100 + 127) / 255,
        _ => return None,
    };
    Some(Color::new(r, g, b, t as u8))
}

impl<O: PineOutput> Value<O> {
    pub fn new_color(r: u8, g: u8, b: u8, t: u8) -> Value<O> {
        Value::Color(Color::new(r, g, b, t))
    }
}

// Manual Debug impl since function pointers don't implement Debug
impl<O: PineOutput> std::fmt::Debug for Value<O> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Value::Int(n) => write!(f, "Int({:?})", n),
            Value::Number(n) => write!(f, "Number({:?})", n),
            Value::String(s) => write!(f, "String({:?})", s),
            Value::Bool(b) => write!(f, "Bool({:?})", b),
            Value::Na => write!(f, "Na"),
            Value::Array(a) => write!(f, "Array({:?})", a),
            Value::Series(s) => write!(f, "Series({:?})", s),
            Value::Object {
                type_name, fields, ..
            } => write!(f, "Object({}:{:?})", type_name, fields),
            Value::Function { params, .. } => write!(f, "Function({} params)", params.len()),
            Value::BuiltinFunction(_) => write!(f, "BuiltinFunction"),
            Value::Expr(_) => write!(f, "Expr"),
            Value::Type { name, .. } => write!(f, "Type({})", name),
            Value::Enum {
                enum_name,
                field_name,
                ..
            } => write!(f, "Enum({}::{})", enum_name, field_name),
            Value::Color(color) => write!(
                f,
                "Color(rgba({}, {}, {}, {}))",
                color.r, color.g, color.b, color.t
            ),
            Value::Matrix { element_type, data } => {
                write!(f, "Matrix<{}>({:?})", element_type, data)
            }
            Value::Map {
                key_type,
                value_type,
                data,
            } => {
                write!(f, "Map<{}, {}>({:?})", key_type, value_type, data)
            }
        }
    }
}

impl<O: PineOutput> PartialEq for Value<O> {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Value::Int(a), Value::Int(b)) => a == b,
            // int and float compare by value, so `1 == 1.0`.
            (Value::Int(a), Value::Number(b)) | (Value::Number(b), Value::Int(a)) => {
                (*a as f64 - b).abs() < f64::EPSILON
            }
            (Value::Number(a), Value::Number(b)) => (a - b).abs() < f64::EPSILON,
            (Value::String(a), Value::String(b)) => a == b,
            (Value::Bool(a), Value::Bool(b)) => a == b,
            (Value::Na, Value::Na) => true,
            // Arrays compare by reference (Rc pointer equality)
            (Value::Array(a), Value::Array(b)) => Rc::ptr_eq(a, b),
            // Series compare by ID and current value
            (Value::Series(a), Value::Series(b)) => a.id == b.id && *a.current == *b.current,
            (Value::Object { fields: a, .. }, Value::Object { fields: b, .. }) => Rc::ptr_eq(a, b),
            // Functions never equal (can't compare closures or function pointers)
            (Value::Function { .. }, Value::Function { .. }) => false,
            (Value::BuiltinFunction(_), Value::BuiltinFunction(_)) => false,
            // Types compare by name
            (Value::Type { name: a, .. }, Value::Type { name: b, .. }) => a == b,
            // Enums compare by enum name and field name (ensuring type safety)
            (
                Value::Enum {
                    enum_name: a_enum,
                    field_name: a_field,
                    ..
                },
                Value::Enum {
                    enum_name: b_enum,
                    field_name: b_field,
                    ..
                },
            ) => a_enum == b_enum && a_field == b_field,
            // Colors compare by all components
            (Value::Color(c1), Value::Color(c2)) => c1 == c2,
            // Matrices compare by reference (Rc pointer equality)
            (Value::Matrix { data: a, .. }, Value::Matrix { data: b, .. }) => Rc::ptr_eq(a, b),
            // Maps compare by reference (Rc pointer equality)
            (Value::Map { data: a, .. }, Value::Map { data: b, .. }) => Rc::ptr_eq(a, b),
            _ => false,
        }
    }
}

/// Evaluated function argument
#[derive(Debug, Clone)]
pub enum EvaluatedArg<O: PineOutput = DefaultPineOutput> {
    Positional(Value<O>),
    Named { name: String, value: Value<O> },
}

/// Container for function call arguments including type parameters
#[derive(Debug, Clone)]
pub struct FunctionCallArgs<O: PineOutput = DefaultPineOutput> {
    pub type_args: Vec<String>,
    pub args: Vec<EvaluatedArg<O>>,
    pub call_id: u32,
}

impl<O: PineOutput> FunctionCallArgs<O> {
    pub fn new(type_args: Vec<String>, args: Vec<EvaluatedArg<O>>) -> Self {
        Self {
            type_args,
            args,
            call_id: 0,
        }
    }

    pub fn without_types(args: Vec<EvaluatedArg<O>>) -> Self {
        Self {
            type_args: vec![],
            args,
            call_id: 0,
        }
    }

    pub fn with_call_id(mut self, call_id: u32) -> Self {
        self.call_id = call_id;
        self
    }
}

/// Type signature for builtin functions (can be function pointers or closures)
pub type BuiltinFn<O> =
    Rc<dyn Fn(&mut Interpreter<O>, FunctionCallArgs<O>) -> Result<Value<O>, RuntimeError>>;

/// A callable builtin together with the arguments it accepts, so semantic
/// analysis can reject a bad call without running it. Both come from the same
/// `#[derive(BuiltinFunction)]`, so they cannot drift apart.
#[derive(Clone)]
pub struct Builtin<O: PineOutput> {
    pub call: BuiltinFn<O>,
    // Shared for the life of the process: signatures are invariant, so they are
    // built once (per builtin) rather than reallocated on every compile/call.
    pub signature: &'static BuiltinSignature,
}

impl<O: PineOutput> Builtin<O> {
    /// A builtin whose arguments are not described, so nothing is checked.
    /// For the few callables written by hand rather than derived.
    pub fn untyped(call: BuiltinFn<O>) -> Self {
        Self {
            call,
            signature: BuiltinSignature::empty(),
        }
    }
}

impl<O: PineOutput> Value<O> {
    /// The value a collection stores or compares when handed this: a bar
    /// series such as `close` contributes the number it holds right now, any
    /// other value is itself.
    pub fn current(&self) -> Value<O> {
        match self {
            Value::Series(series) => (*series.current).clone(),
            other => other.clone(),
        }
    }

    /// Extract as f64. Na → NaN (propagates via IEEE 754). Type mismatch → Err.
    /// For external callers (builtins, adapters). Internal operator code uses `to_number`.
    pub fn as_number(&self) -> Result<f64, RuntimeError> {
        self.to_number().map(|opt| opt.unwrap_or(f64::NAN))
    }

    /// Extract as bool. Na → false (Pine v6: booleans are never na). Type mismatch → Err.
    /// For external callers. Internal conditional code uses `truthy_for_condition`.
    pub fn as_bool(&self) -> Result<bool, RuntimeError> {
        Ok(self.to_bool()?.unwrap_or(false))
    }

    /// This value as a [`Num`], preserving whether it is an int or a float, so
    /// callers can apply Pine's overload rule. `None` for `na` and for anything
    /// non-numeric.
    pub fn as_num(&self) -> Option<Num> {
        match self {
            Value::Int(n) => Some(Num::Int(*n)),
            Value::Number(n) => Some(Num::Float(*n)),
            Value::Bool(b) => Some(Num::Int(if *b { 1 } else { 0 })),
            Value::Series(series) => series.current.as_num(),
            _ => None,
        }
    }

    /// The integer this value carries, if it is int-typed.
    fn as_int(&self) -> Option<i64> {
        match self.as_num() {
            Some(Num::Int(n)) => Some(n),
            _ => None,
        }
    }

    /// Returns Ok(None) when self is Na so callers can propagate na correctly.
    /// Returns Err for genuine type mismatches (e.g. passing a string to arithmetic).
    pub fn to_number(&self) -> Result<Option<f64>, RuntimeError> {
        match self {
            Value::Int(n) => Ok(Some(*n as f64)),
            Value::Number(n) => Ok(Some(*n)),
            Value::Bool(b) => Ok(Some(if *b { 1.0 } else { 0.0 })),
            Value::Series(series) => series.current.to_number(),
            Value::Na => Ok(None),
            _ => Err(RuntimeError::TypeError(format!(
                "Expected number, got {:?}",
                self
            ))),
        }
    }

    /// Returns Ok(None) when self is Na. Returns Err for type mismatches.
    pub fn to_bool(&self) -> Result<Option<bool>, RuntimeError> {
        match self {
            Value::Bool(b) => Ok(Some(*b)),
            Value::Int(n) => Ok(Some(*n != 0)),
            // NaN must not become true: `n != 0.0` is true for NaN in IEEE 754.
            Value::Number(n) => Ok(Some(*n != 0.0 && !n.is_nan())),
            Value::Na => Ok(None),
            _ => Err(RuntimeError::TypeError(format!(
                "Expected bool, got {:?}",
                self
            ))),
        }
    }

    /// For conditional boundaries only (if, while, ternary).
    /// Pine v6: na in a condition takes the false/else branch.
    pub fn truthy_for_condition(&self) -> Result<bool, RuntimeError> {
        Ok(self.to_bool()?.unwrap_or(false))
    }

    pub fn as_string(&self) -> Result<String, RuntimeError> {
        match self {
            Value::String(s) => Ok(s.clone()),
            Value::Int(n) => Ok(n.to_string()),
            Value::Number(n) => Ok(n.to_string()),
            Value::Bool(b) => Ok(b.to_string()),
            Value::Na => Ok("na".to_string()),
            _ => Err(RuntimeError::TypeError(format!(
                "Cannot convert {:?} to string",
                self
            ))),
        }
    }

    pub fn as_array(&self) -> Result<&Rc<RefCell<Vec<Value<O>>>>, RuntimeError> {
        match self {
            Value::Array(arr) => Ok(arr),
            _ => Err(RuntimeError::TypeError(format!(
                "Expected array, got {:?}",
                self
            ))),
        }
    }

    pub fn as_color(&self) -> Result<Color, RuntimeError> {
        match self {
            Value::Color(color) => Ok(color.clone()),
            _ => Err(RuntimeError::TypeError(format!(
                "Expected color, got {:?}",
                self
            ))),
        }
    }
}

/// Method definition stored in the interpreter
#[derive(Clone)]
struct MethodDef {
    type_name: String, // The type this method belongs to (from first param's type annotation)
    params: Rc<[pine_ast::MethodParam]>,
    body: Rc<[Stmt]>,
}

/// One history-carrying subscript site — `expr[n]` where `expr` is not a plain
/// variable (a call, arithmetic, …). Mirrors a binding's history, keyed by the
/// `Expr::Index` node's site id, so `(expr)[n]` matches `v = expr; v[n]`.
struct SeriesSite<O: PineOutput> {
    /// Past bars, newest first; entry 0 is the previous bar.
    history: SeriesBuffer<Value<O>>,
    /// This bar's value, once the site has been evaluated on it.
    current: Option<Value<O>>,
    /// `bar_seq` when `current` was recorded, so history rolls once per bar.
    bar: u64,
}

impl<O: PineOutput> SeriesSite<O> {
    fn new() -> Self {
        Self {
            history: SeriesBuffer::default(),
            current: None,
            bar: 0,
        }
    }
}

/// The interpreter executes a program with a given bar
pub struct Interpreter<O: PineOutput> {
    /// The global scope: builtins, host-set series and top-level user variables.
    variables: FastMap<String, Variable<O>>,
    /// One frame per user function/method call in flight, innermost last. A
    /// lookup walks these top-down before falling back to `variables`; a write
    /// inside a call lands in the top frame, so every binding a call makes — of
    /// any kind — vanishes when its frame is popped, with nothing tracking them.
    frames: Vec<FastMap<String, Variable<O>>>,
    /// User-defined types, kept separate from `variables` so a UDT and a
    /// function/variable may share a name (Pine's type and value namespaces are
    /// distinct). `Type.new` / `Type.copy` resolve here.
    user_types: HashMap<String, Value<O>>,
    /// Method registry (method_name -> Vec<MethodDef>) - can have multiple methods with same name for different types
    methods: FastMap<String, Vec<MethodDef>>,
    /// Library loader for importing external libraries
    pub library_loader: Option<Box<dyn LibraryLoader>>,
    /// Exported items from this module (for library mode)
    exports: HashMap<String, Value<O>>,
    /// Namespaces produced by `import`, keyed by library path. A library's
    /// exports are a pure function of its source (exported functions run in the
    /// caller's interpreter, so they cannot capture library top-level state), so
    /// an import is executed once and reused on every later bar instead of being
    /// re-loaded, re-parsed and re-executed per bar. Also stops the per-bar
    /// method merge below from growing `methods` unboundedly.
    imported: HashMap<String, ObjectFields<O>>,
    /// Output storage for plots, labels, logs, etc.
    pub output: O,
    /// Every binding's past values, newest first: entry 0 is the previous bar.
    /// The one place series state grows; each slot is bounded by
    /// [`MAX_LOOKBACK`]. A [`Variable::history`] indexes into it, and
    /// [`Self::commit_bar`] appends to it once per bar.
    histories: Vec<SeriesBuffer<Value<O>>>,
    /// The value-carrying objects (`time`, `dayofweek`, …) the script looks
    /// back on, found by scanning the program for `name[n]` before its first
    /// bar (and on a first subscript at run time, for code the scan cannot
    /// see). Only these have their bar value computed and committed.
    lazy_tracked: Vec<String>,
    /// Whether the program has been scanned for the names it subscripts.
    scanned: bool,
    /// History for subscripted non-variable series expressions (`ta.sma(..)[1]`,
    /// `(high+low)[1]`), keyed by the `Expr::Index` node's site id — the same
    /// site-keyed pattern as `function_local_state`.
    expr_history: FastMap<u32, SeriesSite<O>>,
    /// Persistent locals of user-defined functions — parameters included, so
    /// `s[1]` inside a body is last bar's argument — keyed by the call site's
    /// id on its call path (see [`Self::site_id`]). Keying by call site, not by
    /// function name, means two calls to the same function keep independent
    /// state, mirroring TradingView (e.g. `o[1]` inside a function returns the
    /// previous bar's value of that call site's local `o`). A site of 0 (a call
    /// with no stable identity) is not persisted.
    function_local_state: FastMap<u32, FastMap<String, Variable<O>>>,
    /// `var`/`varip` declarations whose initializer already ran, keyed by
    /// (call-site id, name). Pine `var` initializes only the FIRST time
    /// execution reaches the declaration (once ever, not per bar/iteration).
    /// The call-site id (0 at top level) scopes it per call site, so the same
    /// function-local `var` at two call sites initializes independently.
    /// Tracked separately from `variables` so a `var` declaration can shadow a
    /// pre-existing host-injected variable (e.g. `var close = 10`).
    var_decls_initialized: FastSet<(u32, String)>,
    /// Site id of the user-function call currently executing (0 at top level).
    /// Scopes `var` init-once tracking and nested call sites to the call path.
    current_scope: u32,
    /// Interned ids for call-site nodes reached inside a user function, keyed
    /// by (enclosing scope, node id). See [`Self::site_id`].
    site_ids: FastMap<(u32, u32), u32>,
    /// Counts bars executed. Stateful builtins compare against it to advance
    /// their state at most once per bar, however often their call site runs.
    bar_seq: u64,
    /// The simulated broker a `strategy` script trades against. `None` for an
    /// `indicator`. The `strategy.*` order builtins reach it through `ctx`.
    pub broker: Option<Box<dyn pine_broker::Broker>>,
    /// Builds [`broker`](Self::broker) the first bar a `strategy` runs.
    pub broker_factory: Option<Box<dyn pine_broker::BrokerFactory>>,
    /// The feed `request.security` draws other symbols/timeframes from.
    pub request_provider: Option<Rc<dyn pine_core::DataProvider>>,
    pub chart_period: Option<i64>,
    /// The chart timeframe, for the account a `strategy()` declaration sets up.
    pub timeframe: pine_core::Timeframe,
    /// The current bar's opening time (UNIX ms), the raw datum every date name
    /// (`time`, `year`, …) derives its bare value from. Set by the host each bar.
    pub current_time: Option<i64>,
    /// The bar being executed, for the per-bar hooks. Set by the host each bar.
    pub current_bar: Option<pine_core::Bar>,
    /// Run before a bar's statements (once its series are set), and after them.
    pub per_bar_advances: Vec<PerBarAdvance<O>>,
    pub per_bar_post_advances: Vec<PerBarAdvance<O>>,
    /// Host-supplied `input.*` overrides, keyed by the input's title.
    pub inputs: HashMap<String, pine_core::InputValue>,
    /// Work bounds for untrusted scripts. See [`ExecutionLimits`].
    pub limits: ExecutionLimits,
    /// The script's declared `//@version`, for semantics that changed between
    /// versions: `and`/`or` short-circuit from v6 on and evaluate both
    /// operands before that.
    pub version: PineVersion,
    /// Loop iterations run so far on the current bar.
    loop_iterations: u64,
    /// When the current bar started, for the time limit.
    bar_started: Option<std::time::Instant>,
    /// Line id behind each `hline` call, by its order on the bar.
    hline_ids: Vec<usize>,
    /// How many `hline` calls the current bar has made.
    hline_seq: usize,
}

/// The builtin namespace whose functions back a value's method syntax, e.g.
/// `arr.push(v)` dispatches to `array.push(arr, v)`.
fn builtin_namespace<O: PineOutput>(value: &Value<O>) -> Option<&'static str> {
    match value {
        Value::Array(_) => Some("array"),
        Value::Matrix { .. } => Some("matrix"),
        Value::Map { .. } => Some("map"),
        _ => None,
    }
}

/// Pine `na` is float NaN. NaN can also reach `==`/`!=` wrapped as a
/// `Value::Number(NaN)` (ta.* functions return `Number(NaN)` for all-NaN
/// windows) rather than `Value::Na` — both forms make the comparison yield na.
fn is_na_operand<O: PineOutput>(v: &Value<O>) -> bool {
    matches!(v, Value::Na) || matches!(v, Value::Number(n) if n.is_nan())
}

impl<O: PineOutput> Interpreter<O> {
    pub fn new() -> Self {
        Self {
            variables: FastMap::default(),
            frames: Vec::new(),
            user_types: HashMap::new(),
            methods: FastMap::default(),
            library_loader: None,
            exports: HashMap::new(),
            imported: HashMap::new(),
            output: O::default(),
            histories: Vec::new(),
            lazy_tracked: Vec::new(),
            scanned: false,
            expr_history: FastMap::default(),
            function_local_state: FastMap::default(),
            var_decls_initialized: FastSet::default(),
            current_scope: 0,
            site_ids: FastMap::default(),
            bar_seq: 0,
            broker: None,
            broker_factory: Some(Box::new(pine_broker::DefaultBrokerFactory)),
            request_provider: None,
            chart_period: None,
            timeframe: pine_core::Timeframe::default(),
            current_time: None,
            current_bar: None,
            per_bar_advances: Vec::new(),
            per_bar_post_advances: Vec::new(),
            inputs: HashMap::new(),
            limits: ExecutionLimits::default(),
            version: PineVersion::LATEST,
            loop_iterations: 0,
            bar_started: None,
            hline_ids: Vec::new(),
            hline_seq: 0,
        }
    }

    /// Fail if the cancel flag is set or the current bar is over its time
    /// budget.
    fn check_cancel_and_deadline(&self) -> Result<(), RuntimeError> {
        if let Some(cancel) = &self.limits.cancel {
            if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                return Err(RuntimeError::Cancelled);
            }
        }
        if let (Some(max), Some(started)) = (self.limits.max_bar_duration, self.bar_started) {
            if started.elapsed() > max {
                return Err(RuntimeError::TimeLimitExceeded(max.as_millis()));
            }
        }
        Ok(())
    }

    /// Count one loop iteration against the bar's budget.
    #[inline]
    fn tick_loop(&mut self) -> Result<(), RuntimeError> {
        self.loop_iterations += 1;
        if let Some(max) = self.limits.max_loop_iterations_per_bar {
            if self.loop_iterations > max {
                return Err(RuntimeError::LoopLimitExceeded(max));
            }
        }
        if self
            .loop_iterations
            .is_multiple_of(ExecutionLimits::CHECK_INTERVAL)
        {
            self.check_cancel_and_deadline()?;
        }
        Ok(())
    }

    /// The id an `hline` call should reuse. `hline` is a declaration, not a
    /// per-bar drawing: the Nth `hline` executed on a bar is the same line as
    /// the Nth on every other bar, so it must not add a new line each bar.
    pub fn next_hline_slot(&mut self) -> (usize, Option<usize>) {
        let slot = self.hline_seq;
        self.hline_seq += 1;
        (slot, self.hline_ids.get(slot).copied())
    }

    /// Record the line id created for `hline` slot `slot`.
    pub fn set_hline_id(&mut self, slot: usize, id: usize) {
        if slot >= self.hline_ids.len() {
            self.hline_ids.resize(slot + 1, usize::MAX);
        }
        self.hline_ids[slot] = id;
    }

    /// A host-supplied `input.*` override for `title`, if any. An empty title
    /// (an untitled input) is never overridable.
    pub fn input(&self, title: &str) -> Option<&pine_core::InputValue> {
        if title.is_empty() {
            None
        } else {
            self.inputs.get(title)
        }
    }

    /// How many bars have been executed. A stateful builtin advances its state
    /// when this differs from the value it last saw.
    pub fn bar_seq(&self) -> u64 {
        self.bar_seq
    }

    /// Set the library loader
    pub fn set_library_loader(&mut self, library_loader: Box<dyn LibraryLoader>) {
        self.library_loader = Some(library_loader);
    }

    /// A copy of every defined variable's value, so a secondary interpreter
    /// (`request.security`) can start from the same namespaces and builtins
    /// without re-registering them.
    pub fn snapshot(&self) -> HashMap<String, Value<O>> {
        self.variables
            .iter()
            .chain(self.frames.iter().flatten())
            .map(|(name, var)| (name.clone(), var.value.clone()))
            .collect()
    }

    /// Get the exported items from this interpreter (for library mode)
    pub fn exports(&self) -> &HashMap<String, Value<O>> {
        &self.exports
    }

    /// Execute a program with a single bar
    pub fn execute(&mut self, program: &Program) -> Result<O, RuntimeError> {
        // Clear output from previous iteration
        self.output.clear();
        // A new bar: stateful builtins may advance their state again.
        self.bar_seq += 1;
        self.loop_iterations = 0;
        self.hline_seq = 0;
        if self.limits.max_bar_duration.is_some() {
            self.bar_started = Some(std::time::Instant::now());
        }
        self.check_cancel_and_deadline()?;

        if !self.scanned {
            self.scanned = true;
            let mut names = SubscriptedNames(FastSet::default());
            names.visit_program(program);
            for name in names.0 {
                self.track_lazy(name);
            }
        }

        for advance in self.per_bar_advances.clone() {
            advance(self);
        }

        for stmt in &program.statements {
            self.execute_stmt(stmt)?;
        }

        for advance in self.per_bar_post_advances.clone() {
            advance(self);
        }

        self.commit_bar();

        // Return a clone of the output
        Ok(self.output.clone())
    }

    /// Roll the bar's final value of every history-carrying binding into its
    /// history: the tracked globals and every persisted function frame. Runs
    /// once at the end of each bar, so `name[1]` is what `name` held when the
    /// previous bar finished, however many times it was assigned on it.
    ///
    /// A value-carrying object (`time`, `dayofweek`, …) computes its value on
    /// use, so for the ones the script looks back on the bar value is computed
    /// here and committed, giving them the same lookback as any series.
    fn commit_bar(&mut self) {
        for i in 0..self.lazy_tracked.len() {
            let compute = match self.variables.get(&self.lazy_tracked[i]) {
                Some(Variable {
                    value:
                        Value::Object {
                            value: Some(compute),
                            ..
                        },
                    ..
                }) => compute.clone(),
                _ => continue,
            };
            let value = compute(self).unwrap_or(Value::Na);
            if let Some(var) = self.variables.get_mut(&self.lazy_tracked[i]) {
                push_history(&mut self.histories, var, value);
            }
        }
        // A linear pass over every global, builtin namespaces included, is
        // cheaper than looking up only the committable names: measured at
        // ~0.4 µs/bar less than a tracked-name list on the `simple` bench.
        for var in self
            .variables
            .values_mut()
            .filter(|var| carries_history(var))
        {
            commit_binding(&mut self.histories, var);
        }
        for frame in self.function_local_state.values_mut() {
            for var in frame.values_mut().filter(|var| carries_history(var)) {
                commit_binding(&mut self.histories, var);
            }
        }
    }

    /// Have the commit record the bar value of `name`, if it is a
    /// value-carrying object, so `name[n]` can read it.
    fn track_lazy(&mut self, name: String) {
        let is_lazy = matches!(
            self.variables.get(&name),
            Some(Variable {
                value: Value::Object { value: Some(_), .. },
                ..
            })
        );
        if is_lazy && !self.lazy_tracked.contains(&name) {
            self.lazy_tracked.push(name);
        }
    }

    /// What `var` held `n` bars ago (`n >= 1`), or na when its history is not
    /// that deep.
    fn lookback(&self, var: &Variable<O>, n: usize) -> Value<O> {
        var.history
            .and_then(|id| self.histories[id as usize].get(n - 1).cloned())
            .unwrap_or(Value::Na)
    }

    /// Resolve `name` lexically: the executing function's own frame, then the
    /// global scope. Pine has no closures, so the frames of the functions that
    /// called the current one are never visible to it.
    fn var(&self, name: &str) -> Option<&Variable<O>> {
        self.frames
            .last()
            .and_then(|frame| frame.get(name))
            .or_else(|| self.variables.get(name))
    }

    /// Bind `name` in the current scope: the innermost call frame, or the
    /// global scope when no call is in flight.
    fn bind(&mut self, name: String, var: Variable<O>) {
        let scope = match self.frames.last_mut() {
            Some(frame) => frame,
            None => &mut self.variables,
        };
        rebind(scope, name, var);
    }

    /// The identity of call-site node `id` on the current call path. At top
    /// level it is the node id itself. Inside a user function the same node is
    /// reached once per call site of that function, so each (scope, node) pair
    /// is interned to its own id and keeps its own state. Node id 0 (no stable
    /// identity) stays 0.
    fn site_id(&mut self, id: u32) -> u32 {
        if id == 0 || self.current_scope == 0 {
            return id;
        }
        let key = (self.current_scope, id);
        if let Some(&site) = self.site_ids.get(&key) {
            return site;
        }
        let site = NESTED_SITE_BASE + self.site_ids.len() as u32;
        self.site_ids.insert(key, site);
        site
    }

    pub fn get_variable(&self, name: &str) -> Option<&Value<O>> {
        self.var(name).map(|var| &var.value)
    }

    /// What `name` held `n` bars ago (`n >= 1`), as `name[n]` would read it:
    /// `None` when the name is unbound or its history is not that deep.
    pub fn variable_lookback(&self, name: &str, n: usize) -> Option<Value<O>> {
        let var = self.var(name)?;
        match self.lookback(var, n) {
            Value::Na => None,
            value => Some(value),
        }
    }

    /// Whether `name` is a declared user-defined type.
    pub fn is_user_type(&self, name: &str) -> bool {
        self.user_types.contains_key(name)
    }

    /// The `member` field of a builtin namespace object (e.g. `array`'s `push`).
    fn namespace_member(&self, namespace: &str, member: &str) -> Option<Value<O>> {
        match self.var(namespace).map(|var| &var.value) {
            Some(Value::Object { fields, .. }) => fields.borrow().get(member).cloned(),
            _ => None,
        }
    }

    /// Set a variable value (useful for loading objects and test setup)
    pub fn set_variable(&mut self, name: &str, value: Value<O>) {
        self.bind(name.to_string(), Variable::new(value, false, false));
    }

    /// Set a built-in series to its value for a new bar. Its outgoing value
    /// stays reachable as `name[1]` like any variable's: the end-of-bar commit
    /// records it, so `close[1]` is na until a second bar has run.
    pub fn advance_series(&mut self, name: &str, value: Value<O>) {
        self.set_variable(name, value);
    }

    /// Set a field on a namespace object (e.g. `strategy.position_size`),
    /// leaving the object's other fields untouched. A no-op if `object` is not
    /// a registered namespace object.
    pub fn set_object_field(&mut self, object: &str, field: &str, value: Value<O>) {
        if let Some(Variable {
            value: Value::Object { fields, .. },
            ..
        }) = self.var(object)
        {
            fields.borrow_mut().insert(field.to_string(), value);
        }
    }

    /// Set a const variable (cannot be reassigned)
    pub fn set_const_variable(&mut self, name: &str, value: Value<O>) {
        self.bind(name.to_string(), Variable::new(value, true, false));
    }

    /// Register every entry as a const variable — used to load the builtin
    /// namespaces and any host-supplied globals before a run.
    pub fn set_const_variables(&mut self, variables: HashMap<String, Value<O>>) {
        for (name, value) in variables {
            self.set_const_variable(&name, value);
        }
    }

    /// Helper to evaluate arguments and validate positional-before-named rule
    /// Evaluate a call's arguments. A parameter marked lazy in `signature`
    /// receives its argument unevaluated, as a captured [`Value::Expr`].
    fn evaluate_arguments(
        &mut self,
        args: &[Argument],
        signature: Option<&BuiltinSignature>,
    ) -> Result<Vec<EvaluatedArg<O>>, RuntimeError> {
        let mut evaluated_args = Vec::new();
        let mut seen_named = false;
        let mut positional_index = 0;

        for arg in args {
            match arg {
                Argument::Positional(expr) => {
                    if seen_named {
                        return Err(RuntimeError::TypeError(
                            "Positional arguments cannot follow named arguments".to_string(),
                        ));
                    }
                    let lazy = signature.is_some_and(|s| s.positional_is_lazy(positional_index));
                    let value = self.eval_or_capture(expr, lazy)?;
                    evaluated_args.push(EvaluatedArg::Positional(value));
                    positional_index += 1;
                }
                Argument::Named { name, value: expr } => {
                    seen_named = true;
                    let lazy = signature.is_some_and(|s| s.named_is_lazy(name));
                    let value = self.eval_or_capture(expr, lazy)?;
                    evaluated_args.push(EvaluatedArg::Named {
                        name: name.clone(),
                        value,
                    });
                }
            }
        }

        Ok(evaluated_args)
    }

    /// Evaluate `expr`, or capture it unevaluated as a [`Value::Expr`] when the
    /// parameter it binds to is lazy.
    fn eval_or_capture(&mut self, expr: &Expr, lazy: bool) -> Result<Value<O>, RuntimeError> {
        if lazy {
            Ok(Value::Expr(Rc::new(expr.clone())))
        } else {
            self.eval_expr(expr)
        }
    }

    fn execute_stmt(&mut self, stmt: &Stmt) -> Result<Option<Value<O>>, RuntimeError> {
        match stmt {
            Stmt::VarDecl {
                name,
                type_qualifier,
                type_annotation: _,
                initializer,
                // varip's intrabar-update behavior is not yet implemented; it
                // persists across bars exactly like var (is_persistent()).
                var_kind,
                ..
            } => {
                let is_var_persistent = var_kind.is_persistent();
                // Pine `var`/`varip` semantics: the initializer runs only the
                // FIRST time execution reaches this declaration (once ever).
                // Scoped by the current call site (0 at top level) so the same
                // function-local `var` at two call sites initializes
                // independently. Tracked separately from `variables` so a `var`
                // declaration can shadow a pre-existing host-injected builtin.
                if is_var_persistent
                    && !self
                        .var_decls_initialized
                        .insert((self.current_scope, name.clone()))
                {
                    return Ok(None);
                }
                let value = if let Some(init_expr) = initializer {
                    self.eval_expr(init_expr)?
                } else {
                    Value::Na
                };
                let is_const = matches!(type_qualifier, Some(pine_ast::TypeQualifier::Const));
                self.bind(
                    name.clone(),
                    Variable::new(value, is_const, is_var_persistent),
                );
                Ok(None)
            }

            Stmt::Assignment { target, value } => {
                let val = self.eval_expr(value)?;
                match target {
                    Expr::Variable { name, .. } => {
                        // Preserve the existing variable's flags (const, persistent).
                        let is_var_persistent = match self
                            .var(name)
                            .map(|var| (var.is_const, var.is_var_persistent))
                        {
                            Some((true, _)) => {
                                return Err(RuntimeError::ConstReassignment(name.clone()))
                            }
                            Some((false, is_var_persistent)) => is_var_persistent,
                            None => false,
                        };
                        self.bind(name.clone(), Variable::new(val, false, is_var_persistent));
                        Ok(None)
                    }
                    Expr::MemberAccess { object, member, .. } => {
                        // Check if we're trying to modify a member of a const variable
                        if let Expr::Variable { name: var_name, .. } = object.as_ref() {
                            if let Some(var) = self.var(var_name) {
                                if var.is_const {
                                    return Err(RuntimeError::ConstReassignment(format!(
                                        "{}.{}",
                                        var_name, member
                                    )));
                                }
                            }
                        }

                        // Get the object
                        let obj_value = self.eval_expr(object)?;

                        if let Value::Object { fields, .. } = obj_value {
                            let mut obj = fields.borrow_mut();
                            obj.insert(member.clone(), val.current());
                            Ok(None)
                        } else {
                            Err(RuntimeError::TypeError(
                                "Cannot assign to member of non-object value".to_string(),
                            ))
                        }
                    }
                    _ => Err(RuntimeError::TypeError(
                        "Invalid assignment target".to_string(),
                    )),
                }
            }

            Stmt::TupleAssignment { names, value, .. } => {
                let val = self.eval_expr(value)?;
                if let Value::Array(arr_ref) = val {
                    let arr = arr_ref.borrow();
                    for (i, name) in names.iter().enumerate() {
                        let element_val = arr.get(i).cloned().unwrap_or(Value::Na);
                        self.bind(name.clone(), Variable::new(element_val, false, false));
                    }
                    Ok(None)
                } else {
                    Err(RuntimeError::TypeError(
                        "Expected array for tuple destructuring".to_string(),
                    ))
                }
            }

            // An expression statement's value is a function body's result when it comes last.
            Stmt::Expression(expr) => Ok(Some(self.eval_expr(expr)?)),

            Stmt::If {
                condition,
                then_branch,
                else_if_branches,
                else_branch,
            } => {
                // The branch that ran gives the statement's value (`na` when none ran), so an
                // `if` ending a function body is its result, as in Pine.
                let cond_value = self.eval_expr(condition)?;
                let branch = if cond_value.truthy_for_condition()? {
                    Some(then_branch)
                } else {
                    let mut matched = None;
                    for (else_if_cond, else_if_body) in else_if_branches {
                        if self.eval_expr(else_if_cond)?.truthy_for_condition()? {
                            matched = Some(else_if_body);
                            break;
                        }
                    }
                    matched.or(else_branch.as_ref())
                };
                let mut value = Value::Na;
                for stmt in branch.map(Vec::as_slice).unwrap_or_default() {
                    if let Some(v) = self.execute_stmt(stmt)? {
                        value = v;
                    }
                }
                Ok(Some(value))
            }

            Stmt::For {
                var_name,
                from,
                to,
                step,
                body,
                ..
            } => {
                let from_val = self.eval_expr(from)?.as_number()?;
                let to_val = self.eval_expr(to)?.as_number()?;

                // `by <step>` is a positive magnitude (default 1); the direction
                // comes from `from` vs `to`, so `for i = 3 to 0` counts down.
                let step_val = match step {
                    Some(expr) => self.eval_expr(expr)?.as_number()?.abs(),
                    None => 1.0,
                };
                if step_val == 0.0 {
                    return Err(RuntimeError::InvalidForLoop(from_val, to_val));
                }
                let down = from_val > to_val;

                let mut i = from_val as i64;
                let end = to_val as i64;
                let step = step_val as i64;

                while if down { i >= end } else { i <= end } {
                    self.bind(var_name.clone(), Variable::new(Value::Int(i), false, false));

                    let control = self.execute_loop_body(body)?;
                    if control == LoopControl::Break {
                        break;
                    }

                    if down {
                        i -= step;
                    } else {
                        i += step;
                    }
                }

                Ok(None)
            }

            Stmt::ForIn {
                index_var,
                item_var,
                collection,
                body,
                ..
            } => {
                let collection_value = self.eval_expr(collection)?;
                let arr = collection_value.as_array()?;
                let arr_borrowed = arr.borrow();

                for (index, item) in arr_borrowed.iter().enumerate() {
                    // Set index variable if tuple form
                    if let Some(idx_var) = index_var {
                        self.bind(
                            idx_var.clone(),
                            Variable::new(Value::Int(index as i64), false, false),
                        );
                    }

                    // Set item variable
                    self.bind(item_var.clone(), Variable::new(item.clone(), false, false));

                    let control = self.execute_loop_body(body)?;
                    if control == LoopControl::Break {
                        break;
                    }
                }

                Ok(None)
            }

            Stmt::While { condition, body } => {
                loop {
                    let cond_value = self.eval_expr(condition)?;
                    if !cond_value.truthy_for_condition()? {
                        break;
                    }

                    let control = self.execute_loop_body(body)?;
                    if control == LoopControl::Break {
                        break;
                    }
                }
                Ok(None)
            }

            Stmt::Break { .. } => Err(RuntimeError::BreakOutsideLoop),
            Stmt::Continue { .. } => Err(RuntimeError::ContinueOutsideLoop),

            Stmt::TypeDecl {
                name,
                fields,
                export,
                ..
            } => {
                // Create a Type value and store it as a variable
                let type_value = Value::Type {
                    name: name.clone(),
                    fields: fields.clone(),
                };
                self.user_types.insert(name.clone(), type_value.clone());
                self.bind(
                    name.clone(),
                    Variable::new(type_value.clone(), false, false),
                );

                // If exported, also store in exports
                if *export {
                    self.exports.insert(name.clone(), type_value);
                }
                Ok(None)
            }

            Stmt::EnumDecl {
                name,
                fields,
                export,
                ..
            } => {
                // Create an Object that contains all enum members as fields
                let mut enum_fields = HashMap::new();

                for field in fields {
                    let title = field.title.clone().unwrap_or_else(|| field.name.clone());
                    let enum_value = Value::Enum {
                        enum_name: name.clone(),
                        field_name: field.name.clone(),
                        title,
                    };
                    enum_fields.insert(field.name.clone(), enum_value);
                }

                let enum_object = Value::Object {
                    type_name: name.clone(),
                    fields: Rc::new(RefCell::new(enum_fields)),
                    call: None,
                    value: None,
                };
                self.bind(
                    name.clone(),
                    Variable::new(enum_object.clone(), false, false),
                );

                // If exported, also store in exports
                if *export {
                    self.exports.insert(name.clone(), enum_object);
                }
                Ok(None)
            }

            Stmt::Export { item } => {
                // Mark the item for export
                match item {
                    pine_ast::ExportItem::Type(type_name) => {
                        // Export the type - it should already be in variables
                        if let Some(var) = self.var(type_name) {
                            self.exports.insert(type_name.clone(), var.value.clone());
                        }
                    }
                    pine_ast::ExportItem::Function(func_name) => {
                        // Export the function - it should already be in variables
                        if let Some(var) = self.var(func_name) {
                            self.exports.insert(func_name.clone(), var.value.clone());
                        }
                    }
                }
                Ok(None)
            }

            Stmt::Import { path, alias, .. } => {
                // A library's exports and methods are a pure function of its
                // source, so the whole load/parse/execute is done once per path
                // and reused; on a later bar the import is a hash lookup.
                let fields = if let Some(cached) = self.imported.get(path) {
                    Rc::clone(cached)
                } else {
                    let source = match &self.library_loader {
                        Some(loader) => loader.load_library(path),
                        None => {
                            return Err(RuntimeError::LibraryError(
                                "Cannot import library: no library loader configured".to_string(),
                            ))
                        }
                    }
                    .map_err(|e| {
                        RuntimeError::LibraryError(format!(
                            "Failed to load library '{}': {}",
                            path, e
                        ))
                    })?;

                    let library_program =
                        pine_parser::Parser::parse_source(&source).map_err(|e| {
                            RuntimeError::LibraryError(format!(
                                "Failed to parse library '{}': {}",
                                path, e
                            ))
                        })?;

                    // Seed the library with the same built-in namespaces/globals
                    // (e.g. `library`, `math`) so its declaration and body resolve.
                    let mut library_interp = Interpreter::new();
                    library_interp.version = PineVersion::detect(&source)
                        .ok()
                        .flatten()
                        .unwrap_or(PineVersion::LATEST);
                    for (name, value) in self.snapshot() {
                        library_interp.set_variable(&name, value);
                    }
                    library_interp.execute(&library_program)?;

                    // Merge the library's method definitions once (not per bar,
                    // which would grow `methods` without bound).
                    for (method_name, method_defs) in &library_interp.methods {
                        for method_def in method_defs {
                            self.methods
                                .entry(method_name.clone())
                                .or_default()
                                .push(method_def.clone());
                        }
                    }

                    let fields = Rc::new(RefCell::new(library_interp.exports().clone()));
                    self.imported.insert(path.clone(), Rc::clone(&fields));
                    fields
                };

                let namespace: Value<O> = Value::Object {
                    type_name: alias.clone(),
                    fields,
                    call: None,
                    value: None,
                };
                self.bind(alias.clone(), Variable::new(namespace, false, false));
                Ok(None)
            }

            Stmt::MethodDecl {
                name,
                params,
                body,
                export,
                ..
            } => {
                // Extract the type name from the first parameter's type annotation
                let type_name = if let Some(first_param) = params.first() {
                    first_param.type_annotation.clone().ok_or_else(|| {
                        RuntimeError::TypeError(
                            "Method's first parameter must have a type annotation".to_string(),
                        )
                    })?
                } else {
                    return Err(RuntimeError::TypeError(
                        "Method must have at least one parameter (this)".to_string(),
                    ));
                };

                // Store the method definition
                let method_def = MethodDef {
                    type_name,
                    params: params.clone().into(),
                    body: body.clone().into(),
                };

                self.methods
                    .entry(name.clone())
                    .or_default()
                    .push(method_def);

                // If exported, store the method in exports
                // Methods are exported as part of their type, so we may need to handle this differently
                // For now, just mark it as exported (this might need more work)
                if *export {
                    // TODO: Handle method exports properly
                }

                Ok(None)
            }

            Stmt::FunctionDecl {
                name,
                params,
                body,
                export,
                ..
            } => {
                // Create a function value
                let func_value = Value::Function {
                    params: params.clone().into(),
                    body: body.clone().into(),
                };
                self.bind(
                    name.clone(),
                    Variable::new(func_value.clone(), false, false),
                );

                // If exported, also store in exports
                if *export {
                    self.exports.insert(name.clone(), func_value);
                }

                Ok(None)
            }
        }
    }

    /// Execute loop body, handling break/continue
    fn execute_loop_body(&mut self, body: &[Stmt]) -> Result<LoopControl, RuntimeError> {
        self.tick_loop()?;
        for stmt in body {
            match stmt {
                Stmt::Break { .. } => return Ok(LoopControl::Break),
                Stmt::Continue { .. } => return Ok(LoopControl::Continue),
                Stmt::If {
                    condition,
                    then_branch,
                    else_if_branches,
                    else_branch,
                } => {
                    let cond_value = self.eval_expr(condition)?;
                    let branch = if cond_value.truthy_for_condition()? {
                        then_branch
                    } else {
                        // Try each else if branch
                        let mut matched_branch = None;
                        for (else_if_cond, else_if_body) in else_if_branches {
                            let else_if_value = self.eval_expr(else_if_cond)?;
                            if else_if_value.truthy_for_condition()? {
                                matched_branch = Some(else_if_body);
                                break;
                            }
                        }

                        if let Some(branch) = matched_branch {
                            branch
                        } else if let Some(else_stmts) = else_branch {
                            else_stmts
                        } else {
                            continue;
                        }
                    };

                    let control = self.execute_loop_body(branch)?;
                    if control != LoopControl::None {
                        return Ok(control);
                    }
                }
                Stmt::For { .. } | Stmt::ForIn { .. } | Stmt::While { .. } => {
                    // Nested loops handle their own break/continue
                    self.execute_stmt(stmt)?;
                }
                _ => {
                    self.execute_stmt(stmt)?;
                }
            }
        }
        Ok(LoopControl::None)
    }

    /// Bare use unwraps a value-carrying object to its value; `.member` and
    /// `(...)` positions use [`eval_expr_raw`] to keep the object.
    fn eval_expr(&mut self, expr: &Expr) -> Result<Value<O>, RuntimeError> {
        let value = self.eval_expr_raw(expr)?;
        if let Value::Object {
            value: Some(compute),
            ..
        } = &value
        {
            let compute = compute.clone();
            return compute(self);
        }
        Ok(value)
    }

    fn eval_expr_raw(&mut self, expr: &Expr) -> Result<Value<O>, RuntimeError> {
        match expr {
            Expr::Literal(lit) => Ok(self.eval_literal(lit)),

            Expr::Variable { name, .. } => self
                .var(name)
                .map(|var| var.value.clone())
                .ok_or_else(|| RuntimeError::UndefinedVariable(name.clone())),

            Expr::Binary {
                left, op, right, ..
            } => {
                let left_val = self.eval_expr(left)?;
                // Since v6 Pine `and`/`or` are lazy: when the left operand
                // alone decides the result (false-and / true-or), the right
                // operand is NOT evaluated — side effects inside it (e.g.
                // stateful ta.* calls) must not run. v5 and older evaluate both
                // operands on every bar. The three-valued na results are the
                // same either way: false absorbs na in `and`, true absorbs na
                // in `or`, and an na left operand still requires the right
                // operand's value.
                if self.version >= PineVersion::V6 && matches!(op, BinOp::And | BinOp::Or) {
                    match (op, left_val.to_bool()?) {
                        (BinOp::And, Some(false)) => return Ok(Value::Bool(false)),
                        (BinOp::Or, Some(true)) => return Ok(Value::Bool(true)),
                        _ => {}
                    }
                }
                let right_val = self.eval_expr(right)?;
                self.eval_binary_op(&left_val, op, &right_val)
            }

            Expr::Unary { op, expr } => {
                let val = self.eval_expr(expr)?;
                self.eval_unary_op(op, &val)
            }

            Expr::Ternary {
                condition,
                then_expr,
                else_expr,
            } => {
                let cond_val = self.eval_expr(condition)?;
                if cond_val.truthy_for_condition()? {
                    self.eval_expr(then_expr)
                } else {
                    self.eval_expr(else_expr)
                }
            }

            Expr::IfExpr {
                condition,
                then_expr,
                else_if_branches,
                else_expr,
            } => {
                let cond_val = self.eval_expr(condition)?;
                if cond_val.truthy_for_condition()? {
                    self.eval_expr(then_expr)
                } else {
                    // Try each else if branch
                    for (else_if_cond, else_if_expr) in else_if_branches {
                        let else_if_val = self.eval_expr(else_if_cond)?;
                        if else_if_val.truthy_for_condition()? {
                            return self.eval_expr(else_if_expr);
                        }
                    }
                    // No else if matched, evaluate else branch or return na
                    if let Some(expr) = else_expr {
                        self.eval_expr(expr)
                    } else {
                        Ok(Value::Na)
                    }
                }
            }

            Expr::Array(elements) => {
                let values: Result<Vec<_>, _> =
                    elements.iter().map(|e| self.eval_expr(e)).collect();
                Ok(Value::Array(Rc::new(RefCell::new(values?))))
            }

            Expr::Index { expr, index, id } => {
                let index_num = self.eval_expr(index)?.as_number()?;
                if index_num < 0.0 {
                    return Err(RuntimeError::TypeError(format!(
                        "a history-reference offset cannot be negative, got {index_num}"
                    )));
                }
                let index_val = index_num as usize;

                // A named variable reads its committed history: `name[1]` is
                // what it held when the previous bar finished, na while the
                // history is not that deep (warm-up). Collections index by
                // element and a builtin-owned series carries its own lookback,
                // so both take the shared path below.
                if index_val > 0 {
                    if let Expr::Variable { name: var_name, .. } = expr.as_ref() {
                        if let Some(var) = self.var(var_name) {
                            let own_lookback = match &var.value {
                                Value::Array(_) => true,
                                Value::Series(series) => series.history.is_some(),
                                _ => false,
                            };
                            if !own_lookback {
                                let value = self.lookback(var, index_val);
                                // A value-carrying object the program scan did
                                // not see subscripted (e.g. inside a library
                                // function) is committed from this bar on.
                                if var.history.is_none() {
                                    self.track_lazy(var_name.clone());
                                }
                                return Ok(value);
                            }
                        }
                    }
                }

                let val = self.eval_expr(expr)?;

                // A builtin-owned series (e.g. `ta.obv`) carries its own lookback,
                // advanced every bar, so `[n]` is robust regardless of where it is
                // read.
                if let Value::Series(series) = &val {
                    if let Some(history) = &series.history {
                        if index_val == 0 {
                            return Ok((*series.current).clone());
                        }
                        let h = history.borrow();
                        return Ok(match h.get(index_val - 1) {
                            Some(x) if !x.is_nan() => Value::Number(*x),
                            _ => Value::Na,
                        });
                    }
                }

                // Array element access — decided by the value, not the id.
                if let Value::Array(arr_ref) = &val {
                    let arr = arr_ref.borrow();
                    return arr
                        .get(index_val)
                        .cloned()
                        .ok_or(RuntimeError::IndexOutOfBounds(index_val));
                }

                // Series subscript on a non-variable expression (a call,
                // arithmetic, a fell-through Series). A per-site history buffer
                // keyed by the node's id makes `(expr)[n]` match `v = expr; v[n]`,
                // and a warm-up `na` yields `na` instead of erroring.
                let current = match val {
                    Value::Series(series) => (*series.current).clone(),
                    other => other,
                };
                if index_val == 0 {
                    return Ok(current);
                }
                let seq = self.bar_seq;
                let key = self.site_id(*id);
                let site = self.expr_history.entry(key).or_insert_with(SeriesSite::new);
                if site.bar != seq {
                    // A new bar: last bar's value rolls into history. Bounded to
                    // MAX_LOOKBACK, exactly like a binding's history, so memory
                    // stays flat over a long run.
                    if let Some(previous) = site.current.take() {
                        site.history.push(previous, MAX_LOOKBACK);
                    }
                    site.bar = seq;
                }
                site.current = Some(current);
                Ok(site
                    .history
                    .get(index_val - 1)
                    .cloned()
                    .unwrap_or(Value::Na))
            }

            Expr::Switch { value, cases } => {
                let switch_val = self.eval_expr(value)?;

                for (pattern, result) in cases {
                    // Check if pattern matches
                    let pattern_val = self.eval_expr(pattern)?;

                    // Special case: default pattern (true literal)
                    if pattern_val == Value::Bool(true)
                        && matches!(pattern, Expr::Literal(Literal::Bool(true)))
                    {
                        return self.eval_expr(result);
                    }

                    // Check equality
                    if self.values_equal(&switch_val, &pattern_val)? {
                        return self.eval_expr(result);
                    }
                }

                // No match found
                Ok(Value::Na)
            }

            Expr::Call {
                callee,
                type_args,
                args,
                id,
                ..
            } => {
                // The call's identity on the current call path, which keys
                // every piece of state this call site owns.
                let site = self.site_id(*id);

                // Check if this is a method call (object.method())
                if let Expr::MemberAccess { object, member, .. } = callee.as_ref() {
                    // Try to find a method with this name
                    if self.methods.contains_key(member) {
                        // Evaluate the object (this will be the first parameter)
                        let obj_value = self.eval_expr_raw(object)?;

                        // Find the method that matches the object's type. Only
                        // that one definition is cloned, and its AST is shared.
                        let obj_type = self.get_object_type_name(&obj_value)?;
                        let method_def = self
                            .methods
                            .get(member)
                            .and_then(|defs| defs.iter().find(|m| m.type_name == obj_type))
                            .cloned();

                        if let Some(method_def) = method_def {
                            // Evaluate the other arguments
                            let mut evaluated_args: Vec<EvaluatedArg<O>> =
                                vec![EvaluatedArg::Positional(obj_value)];
                            evaluated_args.extend(self.evaluate_arguments(args, None)?);

                            // Call the method (treating it like a function),
                            // threading the call site id so method-local state
                            // persists per call site.
                            return self.call_method(
                                &method_def.params,
                                &method_def.body,
                                evaluated_args,
                                site,
                            );
                        }
                    }
                }

                // Builtin method syntax: a collection receiver `x.m(args)` is
                // sugar for `namespace.m(x, args)` — the same builtins in
                // function form, with the receiver passed first. (Skip `Call`
                // receivers so a side-effecting `f().m()` is not evaluated twice.)
                if let Expr::MemberAccess { object, member, .. } = callee.as_ref() {
                    if !matches!(object.as_ref(), Expr::Call { .. }) {
                        let receiver = self.eval_expr_raw(object)?;
                        if let Some(namespace) = builtin_namespace(&receiver) {
                            if let Some(Value::BuiltinFunction(builtin_fn)) =
                                self.namespace_member(namespace, member)
                            {
                                let mut evaluated_args = vec![EvaluatedArg::Positional(receiver)];
                                evaluated_args.extend(self.evaluate_arguments(args, None)?);
                                let call_args =
                                    FunctionCallArgs::new(type_args.clone(), evaluated_args)
                                        .with_call_id(site);
                                return (builtin_fn.call)(self, call_args);
                            }
                        }
                    }
                }

                // Not a method call, proceed with regular function call.
                // Resolve the callee first so a builtin's lazy parameters can
                // capture their arguments unevaluated.
                let callee_value = self.eval_expr_raw(callee)?;
                let signature = match &callee_value {
                    Value::BuiltinFunction(builtin) => Some(builtin.signature),
                    _ => None,
                };
                let evaluated_args = self.evaluate_arguments(args, signature)?;

                // Call the function based on its type
                match callee_value {
                    Value::Function { params, body } => {
                        // Thread the call site's lexical id so function-local
                        // state persists per call site, not per function name.
                        self.call_user_function(&params, &body, args, evaluated_args, site)
                    }
                    Value::BuiltinFunction(builtin_fn) => {
                        // Pass type_args from the parsed call expression, and the
                        // call site's id for per-call-site builtin state.
                        let call_args = FunctionCallArgs::new(type_args.clone(), evaluated_args)
                            .with_call_id(site);
                        (builtin_fn.call)(self, call_args)
                    }
                    // A callable namespace object, like `input(...)` alongside
                    // `input.int(...)`. Objects without a `call` are not callable.
                    Value::Object {
                        call: Some(builtin),
                        ..
                    } => {
                        let call_args = FunctionCallArgs::new(type_args.clone(), evaluated_args)
                            .with_call_id(site);
                        (builtin.call)(self, call_args)
                    }
                    // Pine's `na` is a keyword that doubles as a function: na(x) → is x na?
                    Value::Na => {
                        let is_na = matches!(
                            evaluated_args.first(),
                            Some(EvaluatedArg::Positional(Value::Na)) | None
                        );
                        Ok(Value::Bool(is_na))
                    }
                    _ => Err(RuntimeError::TypeError(
                        "Attempted to call a non-function value".to_string(),
                    )),
                }
            }

            Expr::MemberAccess { object, member, .. } => {
                // `Type.new` / `Type.copy` resolve via the type namespace, so a
                // type may share its name with a shadowing function/variable.
                let obj_value = match object.as_ref() {
                    Expr::Variable { name, .. }
                        if (member == "new" || member == "copy")
                            && self.user_types.contains_key(name) =>
                    {
                        self.user_types[name].clone()
                    }
                    _ => self.eval_expr_raw(object)?,
                };
                match obj_value {
                    Value::Object { fields, .. } => {
                        let obj = fields.borrow();
                        obj.get(member).cloned().ok_or_else(|| {
                            RuntimeError::TypeError(format!("Object has no member '{}'", member))
                        })
                    }
                    Value::Type { name, fields } => {
                        // Types have 'new' and 'copy' methods
                        if member == "new" {
                            // Return a constructor function
                            Ok(Value::BuiltinFunction(Builtin::untyped(
                                Self::create_constructor(name, fields),
                            )))
                        } else if member == "copy" {
                            // Return a copy function
                            Ok(Value::BuiltinFunction(Builtin::untyped(
                                Self::create_copy_function(),
                            )))
                        } else {
                            Err(RuntimeError::TypeError(format!(
                                "Type '{}' has no member '{}' (only 'new' and 'copy' are supported)",
                                name, member
                            )))
                        }
                    }
                    _ => Err(RuntimeError::TypeError(format!(
                        "Cannot access member '{}' on non-object value",
                        member
                    ))),
                }
            }

            Expr::Function { params, body } => {
                // params is already Vec<FunctionParam> from the AST
                Ok(Value::Function {
                    params: params.clone().into(),
                    body: body.clone().into(),
                })
            }
        }
    }

    fn eval_literal(&self, lit: &Literal) -> Value<O> {
        match lit {
            Literal::Int(n) => Value::Int(*n),
            Literal::Number(n) => Value::Number(*n),
            Literal::String(s) => Value::String(s.clone()),
            Literal::Bool(b) => Value::Bool(*b),
            Literal::Na => Value::Na,
            Literal::HexColor(hex) => {
                hex_color(hex).map_or_else(|| Value::String(hex.clone()), Value::Color)
            }
        }
    }

    fn eval_binary_op(
        &self,
        left: &Value<O>,
        op: &BinOp,
        right: &Value<O>,
    ) -> Result<Value<O>, RuntimeError> {
        match op {
            BinOp::Add => {
                // String concatenation or numeric addition
                if matches!(left, Value::String(_)) || matches!(right, Value::String(_)) {
                    let (a, b) = (left.as_string()?, right.as_string()?);
                    check_string_len(a.len() + b.len())?;
                    Ok(Value::String(format!("{a}{b}")))
                } else {
                    numeric_op(left, right, |a, b| Some(a + b))
                }
            }

            BinOp::Sub => numeric_op(left, right, |a, b| Some(a - b)),

            BinOp::Mul => numeric_op(left, right, |a, b| Some(a * b)),

            // Pine semantics: a zero divisor yields `na`, not an error. Two ints
            // divide as ints (`15 / 2 == 7`); any float operand divides as float.
            BinOp::Div => numeric_op(left, right, Num::checked_div),

            BinOp::Mod => numeric_op(left, right, Num::checked_rem),

            // Pine semantics: a comparison with an `na` operand yields `na`
            // (including `na == na` — testing for na requires the na() function).
            // `is_na_operand` also treats a `Value::Number(NaN)` as na (a
            // computed NaN such as math.sqrt(-1.0), or a ta.* window that
            // returns `Number(NaN)` rather than `Value::Na`). Eq/NotEq must not
            // leak a structural bool through values_equal, otherwise e.g.
            // `dayofweek != dayofweek[1]` evaluates true on the first bar.
            BinOp::Eq => {
                if is_na_operand(left) || is_na_operand(right) {
                    return Ok(Value::Na);
                }
                Ok(Value::Bool(self.values_equal(left, right)?))
            }

            BinOp::NotEq => {
                if is_na_operand(left) || is_na_operand(right) {
                    return Ok(Value::Na);
                }
                Ok(Value::Bool(!self.values_equal(left, right)?))
            }

            // Relational arms need the same guard: to_number() maps `Value::Na`
            // to None (caught by the match) but passes `Number(NaN)` through as
            // Some(NaN), where a raw float comparison yields false — a
            // structural bool that e.g. `not` then flips to true, instead of
            // the `na` TradingView produces.
            BinOp::Less => {
                if is_na_operand(left) || is_na_operand(right) {
                    return Ok(Value::Na);
                }
                match (left.to_number()?, right.to_number()?) {
                    (Some(l), Some(r)) => Ok(Value::Bool(l < r && !close_enough(l, r))),
                    _ => Ok(Value::Na),
                }
            }

            BinOp::Greater => {
                if is_na_operand(left) || is_na_operand(right) {
                    return Ok(Value::Na);
                }
                match (left.to_number()?, right.to_number()?) {
                    (Some(l), Some(r)) => Ok(Value::Bool(l > r && !close_enough(l, r))),
                    _ => Ok(Value::Na),
                }
            }

            BinOp::LessEq => {
                if is_na_operand(left) || is_na_operand(right) {
                    return Ok(Value::Na);
                }
                match (left.to_number()?, right.to_number()?) {
                    (Some(l), Some(r)) => Ok(Value::Bool(l <= r || close_enough(l, r))),
                    _ => Ok(Value::Na),
                }
            }

            BinOp::GreaterEq => {
                if is_na_operand(left) || is_na_operand(right) {
                    return Ok(Value::Na);
                }
                match (left.to_number()?, right.to_number()?) {
                    (Some(l), Some(r)) => Ok(Value::Bool(l >= r || close_enough(l, r))),
                    _ => Ok(Value::Na),
                }
            }

            // Three-valued logic: false absorbs na; true and na → na.
            BinOp::And => match (left.to_bool()?, right.to_bool()?) {
                (Some(false), _) | (_, Some(false)) => Ok(Value::Bool(false)),
                (Some(true), Some(true)) => Ok(Value::Bool(true)),
                _ => Ok(Value::Na),
            },

            // Three-valued logic: true absorbs na; false or na → na.
            BinOp::Or => match (left.to_bool()?, right.to_bool()?) {
                (Some(true), _) | (_, Some(true)) => Ok(Value::Bool(true)),
                (Some(false), Some(false)) => Ok(Value::Bool(false)),
                _ => Ok(Value::Na),
            },
        }
    }

    fn eval_unary_op(&self, op: &UnOp, val: &Value<O>) -> Result<Value<O>, RuntimeError> {
        match op {
            // Negating an int stays an int.
            UnOp::Neg => match val.as_int() {
                Some(n) => Ok(Value::Int(-n)),
                None => match val.to_number()? {
                    Some(n) => Ok(Value::Number(-n)),
                    None => Ok(Value::Na),
                },
            },
            UnOp::Not => match val.to_bool()? {
                Some(b) => Ok(Value::Bool(!b)),
                None => Ok(Value::Na),
            },
        }
    }

    fn values_equal(&self, left: &Value<O>, right: &Value<O>) -> Result<bool, RuntimeError> {
        // A series compares as its current value, exactly as it does in
        // arithmetic — otherwise `close == 0` is false however close moves.
        if let Value::Series(series) = left {
            return self.values_equal(&series.current, right);
        }
        if let Value::Series(series) = right {
            return self.values_equal(left, &series.current);
        }
        match (left, right) {
            (Value::Int(l), Value::Int(r)) => Ok(l == r),
            // int and float compare by value, so `1 == 1.0`.
            (Value::Int(l), Value::Number(r)) | (Value::Number(r), Value::Int(l)) => {
                Ok(close_enough(*l as f64, *r))
            }
            (Value::Number(l), Value::Number(r)) => Ok(close_enough(*l, *r)),
            (Value::String(l), Value::String(r)) => Ok(l == r),
            (Value::Bool(l), Value::Bool(r)) => Ok(l == r),
            (Value::Na, Value::Na) => Ok(true),
            (
                Value::Enum {
                    enum_name: a_enum,
                    field_name: a_field,
                    ..
                },
                Value::Enum {
                    enum_name: b_enum,
                    field_name: b_field,
                    ..
                },
            ) => Ok(a_enum == b_enum && a_field == b_field),
            _ => Ok(false),
        }
    }

    /// Check if an expression evaluates to a const value
    fn is_const_expr(&self, expr: &Expr) -> bool {
        match expr {
            // Literals are always const
            Expr::Literal(_) => true,
            // Variable is const if it's stored as const
            Expr::Variable { name, .. } => self.var(name).map(|var| var.is_const).unwrap_or(false),
            // Member access is const if the base object is const
            Expr::MemberAccess { object, .. } => self.is_const_expr(object),
            // All other expressions are not const
            _ => false,
        }
    }

    fn call_user_function(
        &mut self,
        params: &[pine_ast::FunctionParam],
        body: &[Stmt],
        arg_exprs: &[Argument],
        args: Vec<EvaluatedArg<O>>,
        site: u32,
    ) -> Result<Value<O>, RuntimeError> {
        // Match arguments to parameters: positional ones in order, then named ones by name.
        let mut slots: Vec<Option<(Value<O>, Option<&Expr>)>> = vec![None; params.len()];
        let mut next_positional = 0;
        for (i, arg) in args.into_iter().enumerate() {
            let (slot, value, expr) = match arg {
                EvaluatedArg::Positional(value) => {
                    let slot = next_positional;
                    next_positional += 1;
                    let expr = match arg_exprs.get(i) {
                        Some(Argument::Positional(expr)) => Some(expr),
                        _ => None,
                    };
                    (slot, value, expr)
                }
                EvaluatedArg::Named { name, value } => {
                    let slot = params.iter().position(|p| p.name == name).ok_or_else(|| {
                        RuntimeError::TypeError(format!("Unknown argument '{name}'"))
                    })?;
                    let expr = match arg_exprs.get(i) {
                        Some(Argument::Named { value, .. }) => Some(value),
                        _ => None,
                    };
                    (slot, value, expr)
                }
            };
            if slot >= params.len() {
                return Err(RuntimeError::TypeError(format!(
                    "Expected at most {} arguments, got more",
                    params.len()
                )));
            }
            if slots[slot].is_some() {
                return Err(RuntimeError::TypeError(format!(
                    "Argument '{}' given more than once",
                    params[slot].name
                )));
            }
            slots[slot] = Some((value, expr));
        }

        // Validate const parameters receive const arguments
        for (param, slot) in params.iter().zip(&slots) {
            if matches!(param.type_qualifier, Some(pine_ast::TypeQualifier::Const)) {
                if let Some((_, Some(arg_expr))) = slot {
                    if !self.is_const_expr(arg_expr) {
                        return Err(RuntimeError::TypeError(format!(
                            "Parameter '{}' requires a const argument, but received a non-const value",
                            param.name
                        )));
                    }
                }
            }
        }

        // Bind each parameter to its argument, falling back to the declared
        // default (evaluated in the caller's scope) when one was omitted.
        let mut param_bindings: Vec<(String, Variable<O>)> = Vec::with_capacity(params.len());
        for (param, slot) in params.iter().zip(slots) {
            let value = match slot {
                Some((value, _)) => value,
                None => {
                    let default = param.default_value.as_ref().ok_or_else(|| {
                        RuntimeError::TypeError(format!(
                            "Missing argument for parameter '{}'",
                            param.name
                        ))
                    })?;
                    self.eval_expr(default)?
                }
            };
            let is_const = matches!(param.type_qualifier, Some(pine_ast::TypeQualifier::Const));
            param_bindings.push((param.name.clone(), Variable::new(value, is_const, false)));
        }

        self.run_call_site_body(site, param_bindings, body)
    }

    /// Run a user function or method body as a stateful call site: push a frame
    /// holding this call site's persisted locals with the parameters bound,
    /// execute the body under the site's id (scoping `var` init-once and nested
    /// call sites), then pop the frame and persist it. Parameters are rebound
    /// on every call but keep their binding, so `s[1]` inside the body is the
    /// previous bar's argument. Keying state by call site — not by callable
    /// name — keeps two call sites of the same function/method independent,
    /// matching TradingView. A site of 0 (no stable identity) is not persisted.
    fn run_call_site_body(
        &mut self,
        site: u32,
        param_bindings: Vec<(String, Variable<O>)>,
        body: &[Stmt],
    ) -> Result<Value<O>, RuntimeError> {
        let mut frame = if site != 0 {
            self.function_local_state.remove(&site).unwrap_or_default()
        } else {
            FastMap::default()
        };
        for (name, var) in param_bindings {
            rebind(&mut frame, name, var);
        }
        self.frames.push(frame);

        // Restored afterwards to support nested/recursive calls. The frame is
        // popped even on error, so a host that keeps going after a failed bar
        // does not run on inside a stale scope.
        let prev_scope = self.current_scope;
        self.current_scope = site;
        let result = self.run_body(body);
        self.current_scope = prev_scope;

        let frame = self.frames.pop().expect("call frame pushed above");
        if site != 0 {
            self.function_local_state.insert(site, frame);
        }
        result
    }

    /// Execute a body's statements; an explicit return, else the last
    /// expression, is the value.
    fn run_body(&mut self, body: &[Stmt]) -> Result<Value<O>, RuntimeError> {
        let mut result: Value<O> = Value::Na;
        for stmt in body {
            // Each statement runs once; expression and `if` statements give their value.
            if let Some(value) = self.execute_stmt(stmt)? {
                result = value;
            }
        }
        Ok(result)
    }

    /// Get the type name for an object value
    fn get_object_type_name(&self, value: &Value<O>) -> Result<String, RuntimeError> {
        match value {
            Value::Object { type_name, .. } => Ok(type_name.clone()),
            _ => Err(RuntimeError::TypeError(
                "Cannot determine type of non-object value".to_string(),
            )),
        }
    }

    /// Call a method (similar to call_user_function but handles MethodParam with defaults)
    fn call_method(
        &mut self,
        params: &[MethodParam],
        body: &[Stmt],
        args: Vec<EvaluatedArg<O>>,
        site: u32,
    ) -> Result<Value<O>, RuntimeError> {
        // Resolve parameter bindings (positional, named, and defaults), then run
        // the body as a stateful call site. Defaults are evaluated in the caller
        // scope, before entering the method's scope.
        let mut positional_idx = 0;
        let mut param_bindings: Vec<(String, Variable<O>)> = Vec::with_capacity(params.len());

        for param in params {
            let param_value = if positional_idx < args.len() {
                match &args[positional_idx] {
                    EvaluatedArg::Positional(value) => {
                        positional_idx += 1;
                        value.clone()
                    }
                    EvaluatedArg::Named { name, value } => {
                        if name == &param.name {
                            positional_idx += 1;
                            value.clone()
                        } else if let Some(default_expr) = &param.default_value {
                            self.eval_expr(default_expr)?
                        } else {
                            Value::Na
                        }
                    }
                }
            } else if let Some(default_expr) = &param.default_value {
                self.eval_expr(default_expr)?
            } else {
                Value::Na
            };

            param_bindings.push((param.name.clone(), Variable::new(param_value, false, false)));
        }

        self.run_call_site_body(site, param_bindings, body)
    }

    /// Create a constructor function for a user-defined type
    fn create_constructor(type_name: String, fields: Vec<TypeField>) -> BuiltinFn<O> {
        Rc::new(
            move |interp: &mut Interpreter<O>, call_args: FunctionCallArgs<O>| {
                let mut instance_fields = HashMap::new();

                // Match arguments to fields
                let mut positional_idx = 0;

                for arg in &call_args.args {
                    match arg {
                        EvaluatedArg::Positional(value) => {
                            // Assign to field by position
                            if positional_idx < fields.len() {
                                let field = &fields[positional_idx];
                                instance_fields.insert(field.name.clone(), value.current());
                                positional_idx += 1;
                            } else {
                                return Err(RuntimeError::TypeError(format!(
                                    "Too many arguments for type '{}' (expected {} fields)",
                                    type_name,
                                    fields.len()
                                )));
                            }
                        }
                        EvaluatedArg::Named { name, value } => {
                            // Find field by name
                            if let Some(field) = fields.iter().find(|f| f.name == *name) {
                                instance_fields.insert(field.name.clone(), value.current());
                            } else {
                                return Err(RuntimeError::TypeError(format!(
                                    "Type '{}' has no field '{}'",
                                    type_name, name
                                )));
                            }
                        }
                    }
                }

                // Fill in defaults for missing fields
                for field in &fields {
                    if !instance_fields.contains_key(&field.name) {
                        if let Some(default_expr) = &field.default_value {
                            let default_val = interp.eval_expr(default_expr)?;
                            instance_fields.insert(field.name.clone(), default_val);
                        } else {
                            // Field has no default and wasn't provided
                            instance_fields.insert(field.name.clone(), Value::Na);
                        }
                    }
                }

                Ok(Value::Object {
                    type_name: type_name.clone(),
                    fields: Rc::new(RefCell::new(instance_fields)),
                    call: None,
                    value: None,
                })
            },
        )
    }

    /// Creates a copy function for types that takes an object and returns a shallow copy
    fn create_copy_function() -> BuiltinFn<O> {
        Rc::new(
            |_interp: &mut Interpreter<O>, call_args: FunctionCallArgs<O>| {
                // Expect exactly one positional argument (the object to copy)
                if call_args.args.len() != 1 {
                    return Err(RuntimeError::TypeError(
                        "copy() expects exactly one argument".to_string(),
                    ));
                }

                match &call_args.args[0] {
                    EvaluatedArg::Positional(value) => {
                        if let Value::Object {
                            type_name,
                            fields,
                            call,
                            value: value_fn,
                        } = value
                        {
                            // Create a shallow copy of the object's fields
                            let obj = fields.borrow();
                            let copied_fields = obj.clone();
                            Ok(Value::Object {
                                type_name: type_name.clone(),
                                fields: Rc::new(RefCell::new(copied_fields)),
                                call: call.clone(),
                                value: value_fn.clone(),
                            })
                        } else {
                            Err(RuntimeError::TypeError(
                                "copy() expects an object argument".to_string(),
                            ))
                        }
                    }
                    EvaluatedArg::Named { .. } => Err(RuntimeError::TypeError(
                        "copy() does not accept named arguments".to_string(),
                    )),
                }
            },
        )
    }
}

impl<O: PineOutput> Default for Interpreter<O> {
    fn default() -> Self {
        Self::new()
    }
}
