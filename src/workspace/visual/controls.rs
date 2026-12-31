//! Only plain values cross a run boundary. A declaration resolves the value
//! before returning it to Luau, even when a filter has changed its choices.
use super::{script::array_len, title_ok};
use mlua::{Error, Lua, Result, Table, Value};
use serde::Serialize;
use std::{cell::RefCell, collections::HashMap, rc::Rc};

const MAX_CONTROLS: usize = 8;
const MAX_OPTIONS: usize = 50;

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(untagged)]
pub(in crate::workspace) enum Setting {
    Select(String),
    Slider(f64),
    Toggle(bool),
}

pub(in crate::workspace) type Values = HashMap<String, Setting>;

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub(in crate::workspace) enum Kind {
    Select {
        options: Vec<String>,
        default: String,
    },
    Slider {
        min: f64,
        max: f64,
        step: f64,
        default: f64,
    },
    Toggle {
        default: bool,
    },
}

#[derive(Clone, Debug, Serialize)]
pub(in crate::workspace) struct Spec {
    pub id: String,
    pub label: String,
    #[serde(flatten)]
    pub kind: Kind,
    pub value: Setting,
}

impl Kind {
    pub fn initial(&self) -> Setting {
        match self {
            Self::Select { default, .. } => Setting::Select(default.clone()),
            Self::Slider { default, .. } => Setting::Slider(*default),
            Self::Toggle { default } => Setting::Toggle(*default),
        }
    }

    pub fn accepts(&self, value: &Setting) -> bool {
        match (self, value) {
            (Self::Select { options, .. }, Setting::Select(v)) => options.contains(v),
            (Self::Slider { min, max, .. }, Setting::Slider(v)) => (min..=max).contains(&v),
            (Self::Toggle { .. }, Setting::Toggle(_)) => true,
            _ => false,
        }
    }
}

fn text(value: Value, key: &str) -> Result<String> {
    if let Value::String(s) = value
        && s.as_bytes().len() <= 4 * super::MAX_TITLE
        && let Ok(s) = s.to_str()
        && title_ok(&s)
        && !s.contains(['\u{2028}', '\u{2029}'])
    {
        return Ok(s.to_string());
    }
    Err(Error::runtime(format!(
        "Use 1–100 trimmed, single-line characters for control {key}."
    )))
}

fn number(table: &Table, key: &str) -> Result<f64> {
    match table.raw_get(key)? {
        Value::Integer(i) => Ok(i as f64),
        Value::Number(n) if n.is_finite() => Ok(n),
        _ => Err(Error::runtime(format!(
            "Use a finite number for slider {key}."
        ))),
    }
}

fn select(table: &Table) -> Result<Kind> {
    let list: Table = table.raw_get("options")?;
    let count = array_len(&list, 1, MAX_OPTIONS)?;
    let mut options = Vec::with_capacity(count);
    for i in 1..=count {
        let option = text(list.raw_get(i)?, "option")?;
        if options.contains(&option) {
            return Err(Error::runtime("Use distinct select options."));
        }
        options.push(option);
    }
    let default = text(table.raw_get("default")?, "default")?;
    if !options.contains(&default) {
        return Err(Error::runtime("Choose a select default from its options."));
    }
    Ok(Kind::Select { options, default })
}

fn slider(table: &Table) -> Result<Kind> {
    let min = number(table, "min")?;
    let max = number(table, "max")?;
    let step = number(table, "step")?;
    let default = number(table, "default")?;
    if min >= max || step <= 0. || !(min..=max).contains(&default) {
        return Err(Error::runtime(
            "Use min < max, a positive step and a default in the slider range.",
        ));
    }
    Ok(Kind::Slider {
        min,
        max,
        step,
        default,
    })
}

fn toggle(table: &Table) -> Result<Kind> {
    let Value::Boolean(default) = table.raw_get("default")? else {
        return Err(Error::runtime("Use true or false for a toggle default."));
    };
    Ok(Kind::Toggle { default })
}

pub(super) fn install(lua: &Lua, env: &Table, values: Values) -> Result<Rc<RefCell<Vec<Spec>>>> {
    let specs = Rc::new(RefCell::new(Vec::<Spec>::new()));
    let values = Rc::new(values);
    for (name, parse) in [
        ("select_control", select as fn(&Table) -> Result<Kind>),
        ("slider_control", slider),
        ("toggle_control", toggle),
    ] {
        let output = specs.clone();
        let values = values.clone();
        env.raw_set(
            name,
            lua.create_function(move |lua, table: Table| {
                let mut specs = output.borrow_mut();
                if specs.len() >= MAX_CONTROLS {
                    return Err(Error::runtime("Declare at most 8 controls."));
                }
                let id = text(table.raw_get("id")?, "id")?;
                if specs.iter().any(|s| s.id == id) {
                    return Err(Error::runtime("Use a unique id for each control."));
                }
                let label = text(table.raw_get("label")?, "label")?;
                let kind = parse(&table)?;
                let value = values
                    .get(&id)
                    .filter(|v| kind.accepts(v))
                    .cloned()
                    .unwrap_or_else(|| kind.initial());
                let result = match &value {
                    Setting::Select(option) => Value::String(lua.create_string(option)?),
                    Setting::Slider(n) => Value::Number(*n),
                    Setting::Toggle(b) => Value::Boolean(*b),
                };
                specs.push(Spec {
                    id,
                    label,
                    kind,
                    value,
                });
                Ok(result)
            })?,
        )?;
    }
    Ok(specs)
}
