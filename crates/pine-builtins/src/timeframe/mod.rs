use crate::time::datetime_at;
use chrono::Datelike;
use pine_builtin_macro::BuiltinFunction;
use pine_core::{PineOutput, Timeframe, TimeframeUnit};
use pine_interpreter::{Interpreter, RuntimeError, Value};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

/// timeframe.in_seconds(timeframe) - The length of a timeframe in seconds
/// (defaults to the chart timeframe when the string is empty).
#[derive(BuiltinFunction)]
#[builtin(name = "timeframe.in_seconds")]
struct TimeframeInSeconds {
    #[arg(default = "")]
    timeframe: String,
}

impl TimeframeInSeconds {
    fn execute<O: PineOutput>(&self, ctx: &mut Interpreter<O>) -> Result<Value<O>, RuntimeError> {
        let millis = if self.timeframe.is_empty() {
            ctx.chart_period
        } else {
            self.timeframe
                .parse::<Timeframe>()
                .ok()
                .and_then(|tf| tf.to_millis())
        };
        Ok(millis.map_or(Value::Na, |ms| Value::Int(ms / 1000)))
    }
}

/// timeframe.from_seconds(seconds) - The timeframe string for a number of
/// seconds.
#[derive(BuiltinFunction)]
#[builtin(name = "timeframe.from_seconds")]
struct TimeframeFromSeconds {
    seconds: f64,
}

impl TimeframeFromSeconds {
    fn execute<O: PineOutput>(&self, _ctx: &mut Interpreter<O>) -> Result<Value<O>, RuntimeError> {
        let millis = (self.seconds * 1000.0) as i64;
        Ok(Timeframe::from_millis(millis).map_or(Value::Na, |tf| Value::String(tf.period())))
    }
}

/// timeframe.change(timeframe) - True on the first bar of each new period of the
/// given timeframe.
///
/// Days, weeks and months follow the calendar in the exchange timezone: a week
/// starts on Monday and a month on the 1st. Seconds and minutes have a fixed
/// length and are counted from the epoch.
#[derive(BuiltinFunction)]
#[builtin(name = "timeframe.change", stateful)]
struct TimeframeChange {
    timeframe: String,
    #[state]
    prev_period: Option<i64>,
}

impl TimeframeChange {
    fn execute<O: PineOutput>(
        &mut self,
        ctx: &mut Interpreter<O>,
    ) -> Result<Value<O>, RuntimeError> {
        let tf: Timeframe = self.timeframe.parse().map_err(|_| {
            RuntimeError::TypeError(format!("invalid timeframe {:?}", self.timeframe))
        })?;
        let Some(time) = ctx.current_time else {
            return Ok(Value::Bool(false));
        };
        let period = period_index(time, &exchange_timezone(ctx), &tf).unwrap_or(time);
        let changed = self.prev_period != Some(period);
        self.prev_period = Some(period);
        Ok(Value::Bool(changed))
    }
}

/// The running script's `syminfo.timezone`, or UTC when there is none.
fn exchange_timezone<O: PineOutput>(ctx: &Interpreter<O>) -> String {
    let Some(Value::Object { fields, .. }) = ctx.get_variable("syminfo") else {
        return String::new();
    };
    match fields.borrow().get("timezone") {
        Some(Value::String(tz)) => tz.clone(),
        _ => String::new(),
    }
}

/// Which period of `tf` the instant `ms` (UNIX ms) falls in: an index that
/// changes exactly when a new period starts. `None` for ticks, which have no
/// period.
fn period_index(ms: i64, tz: &str, tf: &Timeframe) -> Option<i64> {
    let units = match tf.unit {
        TimeframeUnit::Ticks => return None,
        TimeframeUnit::Seconds | TimeframeUnit::Minutes => {
            return Some(ms.div_euclid(tf.to_millis()?));
        }
        TimeframeUnit::Daily => i64::from(datetime_at(ms as f64, tz)?.num_days_from_ce()),
        // Day 1 of the proleptic Gregorian calendar is a Monday, so whole weeks
        // counted from it all start on Monday.
        TimeframeUnit::Weekly => {
            i64::from(datetime_at(ms as f64, tz)?.num_days_from_ce() - 1).div_euclid(7)
        }
        TimeframeUnit::Monthly => {
            let local = datetime_at(ms as f64, tz)?;
            i64::from(local.year()) * 12 + i64::from(local.month0())
        }
    };
    Some(units.div_euclid(i64::from(tf.multiplier)))
}

/// Build the `timeframe` namespace object from the host-supplied timeframe.
///
/// Exposes the data members `timeframe.period` / `timeframe.multiplier` and the
/// `timeframe.is*` classification flags, all derived from the period string. The
/// `timeframe.*` functions (`in_seconds`, `change`, ...) are not registered yet.
pub fn register<O: PineOutput>(tf: Timeframe) -> Value<O> {
    let mut members: HashMap<String, Value<O>> = HashMap::new();

    members.insert("period".to_string(), Value::String(tf.period()));
    members.insert("main_period".to_string(), Value::String(tf.period()));
    members.insert(
        "in_seconds".to_string(),
        TimeframeInSeconds::builtin_value::<O>(),
    );
    members.insert(
        "from_seconds".to_string(),
        TimeframeFromSeconds::builtin_value::<O>(),
    );
    members.insert("change".to_string(), TimeframeChange::builtin_value::<O>());
    members.insert(
        "multiplier".to_string(),
        Value::Number(tf.multiplier as f64),
    );
    members.insert("isseconds".to_string(), Value::Bool(tf.is_seconds()));
    members.insert("isminutes".to_string(), Value::Bool(tf.is_minutes()));
    members.insert("isintraday".to_string(), Value::Bool(tf.is_intraday()));
    members.insert("isdaily".to_string(), Value::Bool(tf.is_daily()));
    members.insert("isweekly".to_string(), Value::Bool(tf.is_weekly()));
    members.insert("ismonthly".to_string(), Value::Bool(tf.is_monthly()));
    members.insert("isdwm".to_string(), Value::Bool(tf.is_dwm()));
    members.insert("isticks".to_string(), Value::Bool(tf.is_ticks()));

    Value::Object {
        type_name: "timeframe".to_string(),
        fields: Rc::new(RefCell::new(members)),
        call: None,
        value: None,
    }
}
