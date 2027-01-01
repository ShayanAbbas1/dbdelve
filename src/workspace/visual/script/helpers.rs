//! Keep large allocations, loops and sorting in the interrupted VM. These
//! native operations accept only bounded strings and fixed-size arguments.
use super::*;
use crate::workspace::{result_chart::points, visual::Format};
use time::Date;

fn date(value: Value) -> Option<Date> {
    let Value::String(s) = value else { return None };
    if !matches!(s.as_bytes().len(), 7 | 10) {
        return None;
    }
    points::date(&s.to_str().ok()?)
}

fn bucket(_: &Lua, (value, unit): (Value, mlua::LuaString)) -> LuaResult<Option<String>> {
    let Some(d) = date(value) else {
        return Ok(None);
    };
    let start = match &*unit.as_bytes() {
        b"day" => d,
        b"week" => {
            let Some(monday) = d.checked_sub(time::Duration::days(
                d.weekday().number_days_from_monday().into(),
            )) else {
                return Ok(None);
            };
            monday
        }
        b"month" => d.replace_day(1).unwrap(),
        b"quarter" => {
            let month = (u8::from(d.month()) - 1) / 3 * 3 + 1;
            Date::from_calendar_date(d.year(), month.try_into().unwrap(), 1).unwrap()
        }
        b"year" => Date::from_ordinal_date(d.year(), 1).unwrap(),
        _ => {
            return Err(Error::runtime(crate::i18n::t(
                "visual.script.helpers.choose_day_week_month_quarter_or_year",
            )));
        }
    };
    Ok(Some(start.to_string()))
}

fn substring(_: &Lua, (text, first, last): (mlua::LuaString, Value, Value)) -> LuaResult<String> {
    if text.as_bytes().len() > 4096 {
        return Err(Error::runtime(crate::i18n::t(
            "visual.script.helpers.substring_accepts_at_most_4_kib",
        )));
    }
    let index = |v: Value| {
        v.as_usize().filter(|i| *i > 0).ok_or_else(|| {
            Error::runtime(crate::i18n::t(
                "visual.script.helpers.use_one_based_character_positions",
            ))
        })
    };
    let first = index(first)? - 1;
    let last = if last.is_nil() { 4096 } else { index(last)? };
    Ok(text
        .to_str()?
        .chars()
        .skip(first)
        .take(last.saturating_sub(first))
        .collect())
}

pub(super) fn install(lua: &Lua, globals: &Table) -> LuaResult<()> {
    for (name, op) in [
        ("floor", f64::floor as fn(f64) -> f64),
        ("ceil", f64::ceil),
        ("round", f64::round),
        ("abs", f64::abs),
        ("sqrt", f64::sqrt),
        ("log", f64::ln),
    ] {
        globals.raw_set(
            name,
            lua.create_function(move |lua, v| {
                Ok(number(lua, v)?.map(op).filter(|n| n.is_finite()))
            })?,
        )?;
    }
    globals.raw_set(
        "display",
        lua.create_function(|lua, (v, style): (Value, Option<mlua::LuaString>)| {
            let format = match style {
                None => Format::Number,
                Some(name) if name.as_bytes().len() <= 8 => serde_json::from_value(Json::String(
                    name.to_str()?.to_string(),
                ))
                .map_err(|_| {
                    Error::runtime(crate::i18n::t(
                        "visual.script.helpers.unknown_number_format",
                    ))
                })?,
                _ => {
                    return Err(Error::runtime(crate::i18n::t(
                        "visual.script.helpers.unknown_number_format",
                    )));
                }
            };
            Ok(number(lua, v)?.map(|n| format.display(n)))
        })?,
    )?;
    globals.raw_set(
        "sort_key",
        lua.create_function(|_, key: Value| match &key {
            Value::String(s) if s.as_bytes().len() <= 256 => Ok(key),
            Value::Integer(_) => Ok(key),
            Value::Number(n) if n.is_finite() => Ok(key),
            _ => Err(Error::runtime(crate::i18n::t(
                "visual.script.helpers.sort_numbers_or_text_keys_of_at",
            ))),
        })?,
    )?;
    globals.raw_set("substring", lua.create_function(substring)?)?;
    globals.raw_set("date_bucket", lua.create_function(bucket)?)?;
    globals.raw_set(
        "parse_date",
        lua.create_function(|lua, v| {
            let Some(d) = date(v) else { return Ok(None) };
            let parts = lua.create_table()?;
            parts.raw_set("year", d.year())?;
            parts.raw_set("month", u8::from(d.month()))?;
            parts.raw_set("day", d.day())?;
            Ok(Some(parts))
        })?,
    )?;
    Ok(())
}
