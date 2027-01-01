//! One short-lived Luau VM per projection. Inputs are control values and
//! the visible part of the already bounded board snapshots. No connection,
//! editor, application state or library is reachable from its environment.

mod helpers;

use super::{MAX_CARDS, MAX_DATASETS, MAX_SOURCE, MAX_TITLE, controls};
use crate::{db, workspace::board_data};
use mlua::{
    Error, Lua, Result as LuaResult, StdLib, Table, Value, VmState,
    chunk::{ChunkMode, Compiler},
};
use serde_json::{Map, Value as Json};
use std::{
    cell::Cell,
    collections::{HashMap, HashSet},
    sync::Arc,
    time::{Duration, Instant},
};

pub(in crate::workspace) struct Input {
    pub data: Arc<db::QueryResult>,
    pub rows: Arc<[usize]>,
}

pub(in crate::workspace) struct Output {
    pub layout: Json,
    pub controls: Vec<controls::Spec>,
    pub invalid_number: bool,
    pub computed: Vec<Arc<db::QueryResult>>,
    // Preserve all indexes, including a placeholder for each failed card.
    pub errors: Vec<(usize, String)>,
}

// Leave space to transform a full 4 MiB snapshot while bounding temporary
// Luau tables and strings. Packed source rows stay outside the VM.
const HEAP: usize = 16 * 1024 * 1024;
// Stop tight loops even on fast machines. Also cap elapsed time for slow
// operations so a queued filter change can run promptly on the worker.
const CHECKS: u32 = 250_000;
const TIME: Duration = Duration::from_millis(250);
const TIMEOUT: &str = "Dashboard execution limit exceeded.";
const TOO_LARGE: &str = "Computed data exceeds 2,000 rows, 512 columns or 4 MiB across cards.";
// Drawing work is bounded independently of input rows. Count each path segment
// and each stroke or label of an axis to bound painting and hit testing.
const MAX_PRIMITIVES: usize = 2_000;
const AXIS_COST: usize = 1 + 5 + 5; // baseline, tick strokes and labels
const TOO_MANY_SHAPES: &str = "Use at most 2,000 drawing primitives across cards. Each axis costs 11 and each path segment costs 1.";

// Series helpers preserve order
// and column names unless they explicitly group or rank.
const HELPERS: &str = r#"
local function card(kind)
    return function(options)
        if options.kind ~= nil and options.kind ~= kind then return false end
        options.kind = kind
        return options
    end
end
local function series(columns, values)
    return {columns = columns, rows = values}
end
local function scale(v, lo, hi, first, last)
    if first == nil then first = 0 end
    if last == nil then last = 100 end
    v, lo, hi, first, last = num(v), num(lo), num(hi), num(first), num(last)
    if not (v and lo and hi and first and last) then return nil end
    if lo == hi then return (first + last) / 2 end
    return first + (last - first) * ((v - lo) / (hi - lo))
end
-- Match the cards' Neumaier sum, including when a term is removed.
local function accumulate(total, correction, n)
    local sum = total + n
    local a = total < 0 and -total or total
    local b = n < 0 and -n or n
    local lost = a >= b and ((total - sum) + n) or ((n - sum) + total)
    return sum, correction + lost
end
local function group_by(input, key, value, op)
    op = op or (value and "sum" or "count")
    if op ~= "sum" and op ~= "count" and op ~= "avg" and op ~= "min" and op ~= "max" then
        return {}
    end
    local native = source_groups[input]
    if native then
        local grouped = native(key, value, op)
        if grouped then return series({"key", "value"}, grouped) end
    end
    -- A nil key can't index a table. Keep SQL NULL distinct from "NULL".
    local groups, counts, out, null, errors = {}, {}, {}, {}, {}
    for i = 1, #input do
        local row = input[i]
        local label = row[key]
        local group = label == nil and null or label
        local at = groups[group]
        if not at then
            at = #out + 1
            groups[group] = at
            out[at] = {label}
            counts[at], errors[at] = 0, 0
        end
        if op == "count" then
            if value == nil or row[value] ~= nil then counts[at] += 1 end
            out[at][2] = counts[at]
        else
            local n = num(row[value])
            if n ~= nil then
                local total = out[at][2]
                if op == "min" then
                    if not total or n < total then out[at][2] = n end
                elseif op == "max" then
                    if not total or n > total then out[at][2] = n end
                else
                    out[at][2], errors[at] = accumulate(total or 0, errors[at], n)
                end
                counts[at] += 1
            end
        end
    end
    if op == "avg" or op == "sum" then
        for i = 1, #out do
            if counts[i] > 0 then
                local sum = out[i][2] + errors[i]
                out[i][2] = op == "avg" and sum / counts[i] or sum
            end
        end
    end
    return series({"key", "value"}, out)
end
local function transform(input, op, window)
    local values, out, total, count, previous = input.rows, {}, 0, 0, nil
    local correction = 0
    if op == "avg" and (not window or window < 1 or window % 1 ~= 0) then return {} end
    for i = 1, #values do
        local n, result = num(values[i][2]), nil
        if op == "change" then
            if n and previous and previous ~= 0 then
                local base = previous < 0 and -previous or previous
                result = (n - previous) / base
            end
            previous = n
        elseif op == "avg" then
            if i > window then
                local old = num(values[i - window][2])
                if old then
                    count -= 1
                    if count == 0 then
                        total, correction = 0, 0
                    else
                        total, correction = accumulate(total, correction, -old)
                    end
                end
            end
            if n then
                total, correction = accumulate(total, correction, n)
                count += 1
            end
            if i >= window and count > 0 then result = (total + correction) / count end
        else
            if n then total, correction = accumulate(total, correction, n) count += 1 end
            if count > 0 then result = total + correction end
        end
        out[i] = {values[i][1], result}
    end
    return series({input.columns[1], input.columns[2]}, out)
end
local function ordered(sorted, key, descending)
    -- Stable merge sort. No library or user-supplied comparison function.
    local width, size, work = 1, #sorted, {}
    while width < size do
        for start = 1, size, 2 * width do
            local middle = start + width
            local stop = middle + width
            if stop > size + 1 then stop = size + 1 end
            local a, b = start, middle
            for target = start, stop - 1 do
                local left = b >= stop
                if not left and a < middle then
                    local x, y = key(sorted[a]), key(sorted[b])
                    left = (descending and x >= y) or (not descending and x <= y)
                end
                if left then
                    work[target] = sorted[a]
                    a += 1
                else
                    work[target] = sorted[b]
                    b += 1
                end
            end
        end
        sorted, work = work, sorted
        width *= 2
    end
    return sorted
end
local function sort(input, column, descending)
    local size = #input
    local copy, keys = {}, {}
    for i = 1, size do
        local item = input[i]
        copy[i] = item
        local value = item
        if column ~= nil then value = item[column] end
        keys[item] = sort_key(value)
    end
    return ordered(copy, function(v) return keys[v] end, descending)
end
local function top_n(input, n)
    if not n or n < 1 or n % 1 ~= 0 then return {} end
    local sorted, labels = {}, {}
    for i = 1, #input.rows do
        local label = input.rows[i][1]
        -- nil and NaN are invalid table keys and can't match the tail name.
        if label ~= nil and label == label then labels[label] = true end
        local value = num(input.rows[i][2])
        if value then sorted[#sorted + 1] = {label, value} end
    end
    local size = #sorted
    sorted = ordered(sorted, function(v) return v[2] end, true)
    if n < size then
        local rest, correction = 0, 0
        for i = n + 1, size do
            rest, correction = accumulate(rest, correction, sorted[i][2])
            sorted[i] = nil
        end
        -- A real category with this name would absorb the tail on aggregation.
        local label, suffix = "Other", 2
        while labels[label] do
            label = "Other (" .. suffix .. ")"
            suffix += 1
        end
        sorted[n + 1] = {label, rest + correction}
    end
    return series({input.columns[1], input.columns[2]}, sorted)
end
return {
    sort = sort, substring = substring, parse_date = parse_date, date_bucket = date_bucket,
    format_number = function(v, style) return display(num(v), style) end,
    floor = floor, ceil = ceil, round = round, abs = abs, sqrt = sqrt, log = log,
    min = function(a, b) return a < b and a or b end,
    max = function(a, b) return a > b and a or b end,
    dashboard = function(options) return options end,
    kpi = card("kpi"), bar = card("bar"), line = card("line"),
    scatter = card("scatter"), map = card("map"),
    area = card("area"), ranking = card("ranking"),
    heatmap = card("heatmap"), data_table = card("table"),
    section = card("section"), text = card("text"), draw = card("draw"),
    axis = card("axis"), scale = scale,
    rows = rows, num = num, series = series, group_by = group_by, top_n = top_n,
    moving_average = function(s, n) return transform(s, "avg", n) end,
    running_total = function(s) return transform(s, "sum") end,
    period_change = function(s) return transform(s, "change") end,
}
"#;

// Group packed source rows without allocating a VM table per input.
// The output stays in first-seen order, including the SQL NULL group.
#[derive(Default)]
struct Group {
    at: usize,
    count: usize,
    value: f64,
    correction: f64,
}

impl Group {
    fn push(&mut self, n: f64, op: &str) {
        match op {
            "min" if self.count > 0 => self.value = self.value.min(n),
            "max" if self.count > 0 => self.value = self.value.max(n),
            "sum" | "avg" => {
                crate::workspace::boards::add_compensated(&mut self.value, &mut self.correction, n)
            }
            _ => self.value = n,
        }
        self.count += 1;
    }

    fn result(&self, op: &str) -> Option<f64> {
        match op {
            "count" => Some(self.count as f64),
            _ if self.count == 0 => None,
            "avg" => Some((self.value + self.correction) / self.count as f64),
            _ => Some(self.value + self.correction),
        }
    }
}

fn amount(text: &str) -> Option<f64> {
    if text.len() > 256 {
        return None;
    }
    crate::workspace::result_chart::amount(text).filter(|v| v.is_finite())
}

fn number(_: &Lua, value: Value) -> LuaResult<Option<f64>> {
    let n = match value {
        Value::Integer(i) => Some(i as f64),
        Value::Number(n) => Some(n),
        // Avoid repeatedly parsing multi-MiB strings in a tight loop.
        Value::String(s) if s.as_bytes().len() <= 256 => s.to_str().ok().and_then(|s| amount(&s)),
        _ => None,
    };
    Ok(n.filter(|v| v.is_finite()))
}

fn check_time(start: Instant) -> LuaResult<()> {
    if start.elapsed() >= TIME {
        return Err(Error::runtime(TIMEOUT));
    }
    Ok(())
}

// Build raw row proxies only when a script requests them. A dashboard
// that reads the last row of a million-row result needs one small table.
// Every cached proxy remains rooted for stable identity through extraction.
type Positions = std::rc::Rc<std::cell::RefCell<HashMap<usize, (usize, usize)>>>;

fn environment(
    lua: &Lua,
    inputs: &[Input],
    start: Instant,
    invalid: std::rc::Rc<Cell<bool>>,
    positions: &Positions,
) -> LuaResult<Table> {
    let mut datasets = Vec::with_capacity(inputs.len());
    let source_groups = lua.create_table()?;
    for (dataset, input) in inputs.iter().enumerate() {
        check_time(start)?;
        let data = input.data.clone();
        let mut names = HashMap::new();
        for (i, col) in data.columns.iter().enumerate() {
            names
                .entry(col.name.clone())
                .and_modify(|index| *index = None)
                .or_insert(Some(i));
        }
        let meta = lua.create_table()?;
        let lookup = positions.clone();
        let width = data.columns.len();
        let column = std::rc::Rc::new(move |key: Value| -> LuaResult<usize> {
            Ok(match key {
                Value::String(s) => match names.get(&*s.to_str()?) {
                    Some(Some(i)) => *i,
                    Some(None) => {
                        return Err(Error::runtime(crate::i18n::t(
                            "visual.script.ambiguous_column_name_use_row_1_or",
                        )));
                    }
                    None => {
                        return Err(Error::runtime(crate::i18n::t(
                            "visual.script.unknown_column_name_in_row",
                        )));
                    }
                },
                _ => key
                    .as_usize()
                    .and_then(|n| n.checked_sub(1))
                    .filter(|&n| n < width)
                    .ok_or_else(|| {
                        Error::runtime(crate::i18n::t(
                            "visual.script.row_columns_use_one_based_indexes",
                        ))
                    })?,
            })
        });
        let group_column = column.clone();
        meta.raw_set("__len", lua.create_function(move |_, ()| Ok(width))?)?;
        meta.raw_set(
            "__index",
            lua.create_function(move |lua, (row, key): (Table, Value)| {
                let col = column(key)?;
                let index = lookup
                    .borrow()
                    .get(&(row.to_pointer() as usize))
                    .map(|&(_, index)| index)
                    .ok_or_else(|| Error::runtime(crate::i18n::t("visual.script.unknown_row")))?;
                data.rows[index]
                    .get(col)
                    .map(|s| lua.create_string(s))
                    .transpose()
            })?,
        )?;
        meta.set_readonly(true);
        let visible = input.rows.len();
        let count = input.data.rows.len();
        let source = positions.clone();
        let make = move |lua: &Lua, index: usize| -> LuaResult<Table> {
            if index >= count {
                return Err(Error::runtime(crate::i18n::t(
                    "visual.script.a_filtered_row_is_outside_the_result",
                )));
            }
            let row = lua.create_table()?;
            row.set_metatable(Some(meta.clone()))?;
            row.set_readonly(true);
            source
                .borrow_mut()
                .insert(row.to_pointer() as usize, (dataset, index));
            Ok(row)
        };
        let rows = if visible <= board_data::LIMIT {
            // Small inputs also serve as literal computed series. Preserve
            // their dense raw keys so extraction never runs user callbacks.
            let rows = lua.create_table_with_capacity(visible, 0)?;
            for (i, &index) in input.rows.iter().enumerate() {
                if i % 256 == 0 {
                    check_time(start)?;
                }
                rows.raw_set(i + 1, make(lua, index)?)?;
            }
            rows
        } else {
            let rows = lua.create_table()?;
            let mt = lua.create_table()?;
            let indices = input.rows.clone();
            let cache = lua.create_table()?;
            mt.raw_set("__len", lua.create_function(move |_, ()| Ok(visible))?)?;
            mt.raw_set(
                "__index",
                lua.create_function(move |lua, (_, key): (Table, Value)| {
                    let Some(i) = key
                        .as_usize()
                        .and_then(|n| n.checked_sub(1))
                        .filter(|&i| i < visible)
                    else {
                        return Ok(None::<Table>);
                    };
                    if let Some(row) = cache.raw_get::<Option<Table>>(i + 1)? {
                        return Ok(Some(row));
                    }
                    check_time(start)?;
                    let row = make(lua, indices[i])?;
                    cache.raw_set(i + 1, row.clone())?;
                    Ok(Some(row))
                })?,
            )?;
            let next = lua.create_function(move |_, (t, i): (Table, usize)| {
                if i >= visible {
                    return Ok((None::<usize>, None::<Table>));
                }
                Ok((Some(i + 1), Some(t.get::<Table>(i + 1)?)))
            })?;
            mt.raw_set(
                "__iter",
                lua.create_function(move |_, t: Table| Ok((next.clone(), t, 0)))?,
            )?;
            mt.set_readonly(true);
            rows.set_metatable(Some(mt))?;
            rows
        };
        rows.set_readonly(true);
        if visible > board_data::LIMIT {
            let data = input.data.clone();
            let indices = input.rows.clone();
            let invalid = invalid.clone();
            source_groups.raw_set(
                rows.clone(),
                lua.create_function(move |lua, (key, value, op): (Value, Value, String)| {
                    let key = group_column(key)?;
                    let value = (!value.is_nil() || op != "count")
                        .then(|| group_column(value))
                        .transpose()?;
                    let mut groups = HashMap::new();
                    for (i, &index) in indices.iter().enumerate() {
                        if i % 128 == 0 {
                            check_time(start)?;
                        }
                        let row = data.rows.get(index).ok_or_else(|| {
                            Error::runtime(crate::i18n::t(
                                "visual.script.a_filtered_row_is_outside_the_result",
                            ))
                        })?;
                        let at = groups.len() + 1;
                        let group = groups.entry(row.get(key)).or_insert_with(|| Group {
                            at,
                            ..Default::default()
                        });
                        // Larger intermediate series (e.g. before top_n) still
                        // use the heap-limited VM. Never grow a native map without bound.
                        if group.at > board_data::LIMIT {
                            return Ok(None);
                        }
                        let cell = value.and_then(|column| row.get(column));
                        if op == "count" {
                            group.count += usize::from(value.is_none() || cell.is_some());
                        } else if let Some(text) = cell {
                            if let Some(n) = amount(text) {
                                group.push(n, &op);
                            } else {
                                invalid.set(true);
                            }
                        }
                    }
                    let out = lua.create_table_with_capacity(groups.len(), 0)?;
                    for (label, group) in groups {
                        check_time(start)?;
                        let row = lua.create_table_with_capacity(2, 0)?;
                        row.raw_set(1, label)?;
                        row.raw_set(2, group.result(&op))?;
                        out.raw_set(group.at, row)?;
                    }
                    Ok(Some(out))
                })?,
            )?;
        }
        datasets.push(rows);
    }
    let globals = lua.create_table()?;
    globals.raw_set("source_groups", source_groups)?;
    globals.raw_set(
        "rows",
        lua.create_function(move |_, id: Value| {
            id.as_usize()
                .and_then(|i| datasets.get(i))
                .cloned()
                .ok_or_else(|| {
                    Error::runtime(crate::i18n::t(
                        "visual.script.choose_a_source_dataset_starting_at_rows",
                    ))
                })
        })?,
    )?;
    globals.raw_set(
        "num",
        lua.create_function(move |lua, value: Value| {
            let missing = value.is_nil();
            let parsed = number(lua, value)?;
            if parsed.is_none() && !missing {
                invalid.set(true);
            }
            Ok(parsed)
        })?,
    )?;
    helpers::install(lua, &globals)?;
    globals.set_readonly(true);
    let env = lua
        .load(HELPERS)
        .set_environment(globals)
        .call::<Table>(())?;
    Ok(env)
}

#[cfg(test)]
pub(super) fn run(source: &str, inputs: &[Input]) -> Result<Output, String> {
    run_with_values(source, inputs, controls::Values::new())
}

pub(super) fn run_with_values(
    source: &str,
    inputs: &[Input],
    values: controls::Values,
) -> Result<Output, String> {
    if source.len() > MAX_SOURCE || source.trim().is_empty() || source.contains('\0') {
        return Err(crate::i18n::t("visual.script.use_a_nonempty_luau_dashboard_of_at").into());
    }
    if !(1..=MAX_DATASETS).contains(&inputs.len()) {
        return Err(crate::i18n::tf(
            "visual.script.choose_1_input_datasets",
            &[("MAX_DATASETS", &MAX_DATASETS)],
        ));
    }
    // Input rows are owned by the local board. Agent receipts are checked
    // before opening. Computed series still have their own sandbox budget.
    if inputs.iter().map(|i| i.data.columns.len()).sum::<usize>() > board_data::MAX_COLUMNS {
        return Err(crate::i18n::t("visual.script.use_up_to_512_columns_across_input").into());
    }
    execute(source, inputs, values)
        .map_err(|e| crate::i18n::tf("visual.script.luau_error", &[("message_e", &(message(&e)))]))
}

fn message(error: &Error) -> String {
    error.to_string().chars().take(240).collect()
}

fn execute(source: &str, inputs: &[Input], values: controls::Values) -> LuaResult<Output> {
    let start = Instant::now();
    let lua = Lua::new_with(StdLib::NONE, Default::default())?;
    lua.set_memory_limit(HEAP)?;
    lua.sandbox(true)?;
    let positions = Positions::default();
    let invalid = std::rc::Rc::new(Cell::new(false));
    let env = environment(&lua, inputs, start, invalid.clone(), &positions)?;
    let controls = controls::install(&lua, &env, values)?;
    env.set_readonly(true);
    let remaining = Cell::new(CHECKS);
    lua.set_interrupt(move |_| {
        let left = remaining
            .get()
            .checked_sub(1)
            .ok_or_else(|| Error::runtime(TIMEOUT))?;
        remaining.set(left);
        check_time(start)?;
        Ok(VmState::Continue)
    });
    let board = lua
        .load(source)
        .set_name("dashboard")
        .set_mode(ChunkMode::Text)
        .set_compiler(Compiler::new().set_optimization_level(0))
        .set_environment(env)
        .call::<Table>(())?;
    lua.remove_interrupt();
    let mut output = extract(board, inputs, &positions.borrow(), start)?;
    output.controls = controls.take();
    output.invalid_number = invalid.get();
    Ok(output)
}

// Read only the known levels. A generic recursive conversion would expand
// cycles and repeated references before a size or shape check could run.
pub(super) fn array_len(list: &Table, min: usize, max: usize) -> LuaResult<usize> {
    // The read-only lazy input has no raw keys. Never let a large input
    // masquerade as an empty computed series. Scripts cannot set metatables.
    let len = list.len()? as usize;
    if !(min..=max).contains(&len) {
        return Err(Error::runtime(crate::i18n::tf(
            "visual.script.include_entries",
            &[("min", &min), ("max", &max)],
        )));
    }
    let mut count = 0;
    for pair in list.pairs::<Value, Value>() {
        let (key, _) = pair?;
        if key.as_usize().is_none_or(|i| !(1..=len).contains(&i)) {
            return Err(Error::runtime(crate::i18n::t(
                "visual.script.use_a_consecutive_list_starting_at_1",
            )));
        }
        count += 1;
    }
    if count != len {
        return Err(Error::runtime(crate::i18n::t(
            "visual.script.an_array_entry_is_missing",
        )));
    }
    Ok(len)
}

enum Object {
    Board,
    Filter,
    Card,
    Shape,
}

fn fields(table: &Table, kind: Object) -> LuaResult<Json> {
    let mut map = Map::new();
    let max = match kind {
        Object::Board => 7,
        Object::Filter => 3,
        Object::Card => 19,
        Object::Shape => 16,
    };
    for (i, pair) in table.pairs::<Value, Value>().enumerate() {
        let (key, value) = pair?;
        let Value::String(key) = key else {
            return Err(Error::runtime(crate::i18n::t(
                "visual.script.expected_a_named_field",
            )));
        };
        if key.as_bytes().len() > 32 || i >= max {
            return Err(Error::runtime(crate::i18n::t(
                "visual.script.unexpected_field",
            )));
        }
        let key = key.to_str()?;
        match (&kind, &*key) {
            (Object::Board, "cards" | "filters")
            | (Object::Card, "data" | "shapes")
            | (Object::Shape, "points") => continue,
            _ => {}
        }
        let size = match (&kind, &*key) {
            (Object::Card, "body") => 2_000,
            (Object::Shape, _) => 200,
            _ => MAX_TITLE,
        };
        let value = match value {
            Value::String(s) if s.as_bytes().len() <= size * 4 => {
                let text = s.to_str()?;
                if text.chars().count() > size {
                    return Err(Error::runtime(crate::i18n::tf(
                        "visual.script.use_at_most_characters_for",
                        &[("size", &(size)), ("key", &(key))],
                    )));
                }
                Json::String(text.to_string())
            }
            Value::Integer(i) => Json::from(i),
            Value::Number(n) if matches!(kind, Object::Shape) && n.is_finite() => Json::from(n),
            Value::Boolean(b) if !matches!(kind, Object::Shape) || key.as_ref() == "fill" => {
                Json::from(b)
            }
            _ => {
                return Err(Error::runtime(crate::i18n::tf(
                    "visual.script.invalid_value_for",
                    &[("key", &(key))],
                )));
            }
        };
        map.insert(key.to_string(), value);
    }
    Ok(Json::Object(map))
}

fn coordinate(value: Value) -> LuaResult<Json> {
    match value {
        Value::Integer(i) => Ok(Json::from(i)),
        Value::Number(n) if n.is_finite() => Ok(Json::from(n)),
        _ => Err(Error::runtime(crate::i18n::t(
            "visual.script.path_coordinates_must_be_finite_numbers",
        ))),
    }
}

fn drawing(list: Table, remaining: &mut usize, start: Instant) -> LuaResult<Json> {
    // Check the primitive budget before allocating any points. Count each
    // appearance independently even if many shapes alias one Luau table.
    let n = array_len(&list, 1, MAX_PRIMITIVES)?;
    if n > *remaining {
        return Err(Error::runtime(TOO_MANY_SHAPES));
    }
    let mut shapes = Vec::with_capacity(n);
    for i in 1..=n {
        check_time(start)?;
        let shape = list.raw_get::<Table>(i)?;
        let mut item = fields(&shape, Object::Shape)?;
        let cost = match item["kind"].as_str() {
            Some("axis") => AXIS_COST,
            Some("diamond") => 4,
            Some("ellipse") => super::drawing::FULL_TURN,
            Some("arc" | "sector") => {
                let angle = |key: &str| item[key].as_f64().unwrap_or(0.) as f32;
                let steps = super::drawing::arc_steps(angle("start"), angle("finish"));
                if item["kind"] == "sector" {
                    if angle("inner") > 0. {
                        2 * steps + 2
                    } else {
                        steps + 2
                    }
                } else {
                    steps
                }
            }
            Some("polygon") => 2,
            Some("path") if item["fill"] == true => 2,
            _ => 1,
        };
        *remaining = remaining
            .checked_sub(cost)
            .ok_or_else(|| Error::runtime(TOO_MANY_SHAPES))?;
        if let Some(points) = shape.raw_get::<Option<Table>>("points")? {
            let len = array_len(&points, 2, MAX_PRIMITIVES + 1)?;
            // The first segment already counted as this shape.
            *remaining = remaining
                .checked_sub(len - 2)
                .ok_or_else(|| Error::runtime(TOO_MANY_SHAPES))?;
            let mut path = Vec::with_capacity(len);
            for index in 1..=len {
                let point = points.raw_get::<Table>(index)?;
                array_len(&point, 2, 2)?;
                path.push(Json::Array(vec![
                    coordinate(point.raw_get(1)?)?,
                    coordinate(point.raw_get(2)?)?,
                ]));
            }
            item["points"] = Json::Array(path);
        }
        shapes.push(item);
    }
    Ok(Json::Array(shapes))
}

fn check_source(index: &Json, input_count: usize) -> LuaResult<()> {
    if !index.is_null() && index.as_u64().is_none_or(|i| i >= input_count as u64) {
        return Err(Error::runtime(crate::i18n::t(
            "visual.script.choose_an_input_dataset_starting_at_0",
        )));
    }
    Ok(())
}

fn extract(
    board: Table,
    inputs: &[Input],
    originals: &HashMap<usize, (usize, usize)>,
    start: Instant,
) -> LuaResult<Output> {
    check_time(start)?;
    let input_count = inputs.len();
    let mut layout = fields(&board, Object::Board)?;
    if let Some(filters) = board.raw_get::<Option<Table>>("filters")? {
        let n = array_len(&filters, 1, MAX_DATASETS)?;
        let mut out = Vec::with_capacity(n);
        for i in 1..=n {
            let item = fields(&filters.raw_get::<Table>(i)?, Object::Filter)?;
            check_source(&item["dataset"], input_count)?;
            out.push(item);
        }
        layout["filters"] = Json::Array(out);
    }
    let cards = board.raw_get::<Table>("cards")?;
    let count = array_len(&cards, 1, MAX_CARDS)?;
    let mut items = Vec::with_capacity(count);
    let mut errors = vec![];
    let mut series = Computed::default();
    let mut remaining = MAX_PRIMITIVES;
    for i in 0..count {
        check_time(start)?;
        let result = (|| {
            let card = cards.raw_get::<Table>(i + 1)?;
            let mut item = fields(&card, Object::Card)?;
            let mut next = remaining;
            match (
                item["kind"] == "draw",
                card.raw_get::<Option<Table>>("shapes")?,
            ) {
                (true, Some(shapes)) => item["shapes"] = drawing(shapes, &mut next, start)?,
                (true, None) => {
                    return Err(Error::runtime(crate::i18n::t(
                        "visual.script.a_draw_card_needs_shapes",
                    )));
                }
                (false, Some(_)) => {
                    return Err(Error::runtime(crate::i18n::t(
                        "visual.script.only_draw_cards_accept_shapes",
                    )));
                }
                (false, None) => {}
            }
            match card.raw_get::<Option<Table>>("data")? {
                Some(_) if !item["dataset"].is_null() => {
                    return Err(Error::runtime(crate::i18n::t(
                        "visual.script.use_either_data_or_dataset_on_a",
                    )));
                }
                Some(data) => {
                    let id = series.add(data, inputs, originals, start)?;
                    item["dataset"] = Json::from(input_count + id);
                }
                None => check_source(&item["dataset"], input_count)?,
            }
            remaining = next;
            Ok(item)
        })();
        match result {
            Ok(item) => items.push(item),
            Err(error) => {
                errors.push((i, message(&error)));
                // Preserve a valid title even if extraction failed before
                // the shared card validator could build its placeholder.
                let title = cards
                    .raw_get::<Table>(i + 1)
                    .ok()
                    .and_then(|card| card.raw_get::<mlua::LuaString>("title").ok())
                    .and_then(|s| {
                        s.to_str()
                            .ok()
                            .filter(|s| super::title_ok(s))
                            .map(|s| s.to_string())
                    });
                items.push(title.map_or(Json::Null, |title| serde_json::json!({"title": title})));
            }
        }
    }
    check_time(start)?;
    layout["cards"] = Json::Array(items);
    Ok(Output {
        controls: Vec::new(),
        invalid_number: false,
        layout,
        computed: series.data,
        errors,
    })
}

// A series table reused by several cards is evaluated and charged once.
// The returned board owns the tables for the entire extraction.
#[derive(Default)]
struct Computed {
    data: Vec<Arc<db::QueryResult>>,
    sizes: Vec<(usize, usize, usize)>,
    seen: HashMap<usize, usize>,
}

impl Computed {
    fn check(&self, rows: usize, width: usize, bytes: usize) -> LuaResult<()> {
        // Computed series can be referenced by many cards. Keep their own
        // combined cap independent of how many raw datasets the board has.
        if rows + self.sizes.iter().map(|s| s.0).sum::<usize>() > board_data::LIMIT {
            return Err(Error::runtime(TOO_LARGE));
        }
        board_data::check_combined(self.sizes.iter().copied().chain([(rows, width, bytes)]))
            .map_err(|_| Error::runtime(TOO_LARGE))
    }

    fn add(
        &mut self,
        data: Table,
        inputs: &[Input],
        originals: &HashMap<usize, (usize, usize)>,
        start: Instant,
    ) -> LuaResult<usize> {
        let key = data.to_pointer() as usize;
        if let Some(&id) = self.seen.get(&key) {
            return Ok(id);
        }
        for pair in data.pairs::<Value, Value>() {
            let (name, _) = pair?;
            if !matches!(name, Value::String(ref key) if matches!(&*key.as_bytes(), b"columns" | b"rows"))
            {
                return Err(Error::runtime(crate::i18n::t(
                    "visual.script.a_series_contains_only_columns_and_rows",
                )));
            }
        }
        let columns = data.raw_get::<Table>("columns")?;
        let rows = data.raw_get::<Table>("rows")?;
        let width = array_len(&columns, 1, board_data::MAX_COLUMNS)?;
        let len = array_len(&rows, 0, board_data::LIMIT)?;
        self.check(len, width, 0)?;
        let used: usize = self.sizes.iter().map(|s| s.2).sum();
        let mut room = board_data::MAX_DATA - used;
        let mut result = db::QueryResult::default();
        let mut names = HashSet::new();
        for i in 1..=width {
            let Value::String(name) = columns.raw_get::<Value>(i)? else {
                return Err(Error::runtime(crate::i18n::t(
                    "visual.script.use_column_names_for_a_computed_series",
                )));
            };
            charge(&mut room, name.as_bytes().len())?;
            let name = name.to_str()?;
            if !super::title_ok(&name) || !names.insert(name.to_string()) {
                return Err(Error::runtime(crate::i18n::t(
                    "visual.script.use_distinct_nonempty_column_names_of_up",
                )));
            }
            result.columns.push(db::Column {
                name: name.to_string(),
                data_type: None,
            });
        }
        let mut builder = db::RowBuilder::default();
        let mut copied = HashMap::<usize, usize>::new();
        for i in 1..=len {
            check_time(start)?;
            let row = rows.raw_get::<Table>(i)?;
            let id = row.to_pointer() as usize;
            // Source proxies already point at packed rows. A repeated row
            // table is also immutable during extraction. Reuse its checked
            // representation without running any Lua, charging every copy.
            if let Some(original) = originals
                .get(&id)
                .map(|&(dataset, row)| &inputs[dataset].data.rows[row])
                .or_else(|| copied.get(&id).map(|&index| &result.rows[index]))
            {
                if original.len() != width {
                    return Err(Error::runtime(crate::i18n::t(
                        "visual.script.use_the_same_width_as_the_source",
                    )));
                }
                charge(&mut room, original.text_len() + 3 * width)?;
                result.rows.push(original.clone());
                continue;
            }
            // A lazy dataset has no raw keys. It is a sequence of
            // rows, never an empty row of NULLs.
            if row.metatable().is_some() {
                return Err(Error::runtime(crate::i18n::t(
                    "visual.script.use_a_single_row_from_this_dataset",
                )));
            }
            // Check every supplied key before filling gaps as NULL. A huge
            // index or string key must never silently disappear or grow a row.
            for pair in row.pairs::<Value, Value>() {
                if pair?.0.as_usize().is_none_or(|i| !(1..=width).contains(&i)) {
                    return Err(Error::runtime(crate::i18n::t(
                        "visual.script.computed_row_indexes_must_match_the_columns",
                    )));
                }
            }
            for column in 1..=width {
                append(&mut builder, row.raw_get(column)?, &mut room)?;
            }
            copied.insert(id, result.rows.len());
            result
                .rows
                .push(builder.finish().map_err(|_| Error::runtime(TOO_LARGE))?);
        }
        // Confirm serialized size, including escaping, before committing any
        // budget. A rejected card leaves valid siblings' allowance intact.
        let (bounded, bytes) =
            board_data::bounded_with_size(&result).map_err(|_| Error::runtime(TOO_LARGE))?;
        self.check(len, width, bytes)?;
        let id = self.data.len();
        self.sizes.push((len, width, bytes));
        self.data.push(bounded);
        self.seen.insert(key, id);
        Ok(id)
    }
}

fn charge(room: &mut usize, n: usize) -> LuaResult<()> {
    *room = room
        .checked_sub(n)
        .ok_or_else(|| Error::runtime(TOO_LARGE))?;
    Ok(())
}

fn append(builder: &mut db::RowBuilder, value: Value, room: &mut usize) -> LuaResult<()> {
    let number;
    let string;
    let cell = match &value {
        Value::Nil => None,
        Value::String(s) => {
            // Charge before conversion or copying. Thousands of aliases of
            // one large string cannot multiply the VM heap on the host.
            charge(room, s.as_bytes().len() + 3)?;
            string = s.to_str()?;
            builder.push(Some(&string));
            return Ok(());
        }
        Value::Integer(i) => {
            number = i.to_string();
            Some(number.as_str())
        }
        Value::Number(n) if n.is_finite() => {
            number = n.to_string();
            Some(number.as_str())
        }
        Value::Boolean(true) => Some("true"),
        Value::Boolean(false) => Some("false"),
        _ => {
            return Err(Error::runtime(crate::i18n::t(
                "visual.script.expected_a_string_finite_number_boolean_or",
            )));
        }
    };
    charge(room, cell.map_or(5, |s| s.len() + 3))?;
    builder.push(cell);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sales() -> Input {
        Input {
            data: Arc::new(db::result(
                &["region", "sales"],
                &[
                    &[Some("A"), Some("20")],
                    &[Some("B"), Some("-8")],
                    &[Some("A"), Some("10")],
                    &[Some("C"), None],
                ],
            )),
            rows: Arc::from([2, 3, 0]),
        }
    }

    fn values(result: &db::QueryResult, column: usize) -> Vec<Option<&str>> {
        result.rows.iter().map(|r| r.get(column)).collect()
    }

    #[test]
    fn bounded_helpers_work_on_raw_dates_labels_and_numbers() {
        let source = r#"
            local date = parse_date("2024-02-29")
            if date.year ~= 2024 or date.month ~= 2 or date.day ~= 29
                or parse_date("2023-02-29") or parse_date("2024-02-29junk")
                or date_bucket("2025-01-01","week") ~= "2024-12-30"
                or date_bucket("2025-05-11","day") ~= "2025-05-11"
                or date_bucket("2025-05-11","month") ~= "2025-05-01"
                or date_bucket("2025-05-11","quarter") ~= "2025-04-01"
                or date_bucket("2025-05-11","year") ~= "2025-01-01"
                or substring("A東京B",2,3) ~= "東京"
                or format_number(10/3) ~= "3.33" or format_number(1290,"usd") ~= "$1,290.00"
                or format_number(0.25,"percent") ~= "25%"
                or abs(-4) ~= 4 or round(-1.5) ~= -2 or floor(-0.1) ~= -1
                or ceil(0.1) ~= 1 or min(4,3) ~= 3 or max(4,3) ~= 4
                or sqrt(9) ~= 3 or sqrt(-1) or log(1) ~= 0 or log(0) then return nil end
            local data = {{2,"A"}, {1,"B"}, {2,"C"}}
            local sorted = sort(data,1,true)
            if sorted[2][2] ~= "C" or sorted[3][2] ~= "B" or data[2][2] ~= "B"
                or sort({2,4,1})[1] ~= 1 then return nil end
            return dashboard { title="Orders", cards={kpi {title="Orders",aggregate="count"}} }
        "#;
        assert!(run(source, &[sales()]).is_ok());
        for bad in [
            "substring(s,1)",
            "sort({s,s})",
            "sort({1,'one'})",
            "sort({1},function() end)",
            "date_bucket('2020-01-01','decade')",
        ] {
            let source = format!("local s='x' for i=1,14 do s=s..s end local x={bad}\n{source}");
            assert!(run(&source, &[sales()]).is_err(), "{bad}");
        }
    }

    #[test]
    fn only_visible_rows_are_exposed_in_projection_order() {
        let source = r#"
            local input = rows(0)
            if #input ~= 3 or input[4] ~= nil or input[2].sales ~= nil then return nil end
            local out = {}
            for i, r in input do
                if r[1] ~= r.region or r[2] ~= r.sales then return nil end
                out[i] = {r[1], num(r.sales), r.sales ~= nil}
            end
            return dashboard { title="Sales", cards={
                bar {title="By region", data=series({"label","sum","valid"}, out), x="label", y="sum"},
                data_table {title="Rows", data={columns={"region","value"}, rows=input}}
            }}
        "#;
        let answer = run(source, &[sales()]).unwrap();
        assert!(answer.errors.is_empty(), "{:?}", answer.errors);
        assert_eq!(answer.layout["cards"][0]["dataset"], 1);
        assert_eq!(answer.layout["cards"][1]["dataset"], 2);
        assert!(answer.layout["cards"][0].get("data").is_none());
        assert_eq!(
            values(&answer.computed[0], 1),
            [Some("10"), None, Some("20")]
        );
        assert_eq!(
            values(&answer.computed[0], 2),
            [Some("true"), Some("false"), Some("true")]
        );
        assert_eq!(
            values(&answer.computed[1], 0),
            [Some("A"), Some("C"), Some("A")]
        );
    }

    #[test]
    fn group_by_sums_one_hundred_thousand_approved_rows() {
        let mut data = db::result(
            &["region", "amount"],
            &[&[Some("West"), Some("2")], &[Some("East"), Some("3")]],
        );
        data.rows = data.rows.iter().cycle().take(100_000).cloned().collect();
        data.bytes = data.rows.iter().map(db::Row::text_len).sum();
        let input = Input {
            rows: (0..data.rows.len()).collect::<Vec<_>>().into(),
            data: Arc::new(data),
        };
        let output = run(
            r#"return dashboard {title="Groups", cards={
            data_table{title="Sum",data=group_by(rows(0),"region","amount","sum")}
        }}"#,
            &[input],
        )
        .unwrap();
        assert_eq!(values(&output.computed[0], 0), [Some("West"), Some("East")]);
        assert_eq!(
            values(&output.computed[0], 1),
            [Some("100000"), Some("150000")]
        );
    }

    #[test]
    fn native_groups_match_luau_for_nulls_invalid_numbers_and_filtered_order() {
        let data = Arc::new(db::result(
            &["region", "amount"],
            &[
                &[None, Some("6")],
                &[Some("NULL"), None],
                &[None, Some("2")],
                &[Some("NULL"), Some("bad")],
            ],
        ));
        let input = Input {
            data,
            rows: [1, 2, 3, 0].repeat(501).into(),
        };
        let out = run(
            r#"local r = rows(0)
            return dashboard{title="Groups",cards={
                data_table{title="Count",data=group_by(r,1,2,"count")},
                data_table{title="Rows",data=group_by(r,1)},
                data_table{title="Mean",data=group_by(r,1,2,"avg")},
                data_table{title="Min",data=group_by(r,1,2,"min")},
                data_table{title="Max",data=group_by(r,1,2,"max")}
            }}"#,
            &[input],
        )
        .unwrap();
        assert!(out.invalid_number);
        assert_eq!(values(&out.computed[0], 0), [Some("NULL"), None]);
        assert_eq!(values(&out.computed[0], 1), [Some("501"), Some("1002")]);
        assert_eq!(values(&out.computed[1], 1), [Some("1002"), Some("1002")]);
        assert_eq!(values(&out.computed[2], 1), [None, Some("4")]);
        assert_eq!(values(&out.computed[3], 1), [None, Some("2")]);
        assert_eq!(values(&out.computed[4], 1), [None, Some("6")]);
    }

    #[test]
    fn large_inputs_support_random_access_and_iteration_without_eager_vm_allocation() {
        let mut input = sales();
        let mut indices = vec![0; 1_000_005];
        indices[1_000_004] = 1;
        input.rows = indices.into();
        let script = r#"
            local source=rows(0)
            if #source ~= 1000005 or source[0] ~= nil or source[1000006] ~= nil then return nil end
            local last=source[#source]
            if last.sales ~= "-8" or last[1] ~= "B" or last ~= source[#source] then return nil end
            local out={}
            for i,row in source do
                if i==3 then break end
                out[i]=row
            end
            out[3]=last
            return dashboard{title="Large",cards={
                data_table{title="First and last",data=series({"key","value"},out)},
                data_table{title="Oversized series",data={columns={"a","b"},rows=source}},
                data_table{title="Nested source",data=series({"value"},{source})}
            }}
        "#;
        let output = run(script, std::slice::from_ref(&input)).unwrap();
        assert_eq!(
            values(&output.computed[0], 1),
            [Some("20"), Some("20"), Some("-8")]
        );
        assert_eq!(output.errors.len(), 2);
        assert_eq!(output.errors[0].0, 1);
        assert_eq!(output.errors[1].0, 2);
        for stmt in [
            "rows(0)[1]={}",
            "rows(0)[1][1]='bad'",
            "rows(0)[1].unknown='bad'",
        ] {
            assert!(run(&format!("{stmt}\n{script}"), std::slice::from_ref(&input)).is_err());
        }
    }

    #[test]
    fn mutating_rows_or_using_unknown_or_ambiguous_names_fails_closed() {
        for stmt in [
            "rows(0)[1][1]='changed'",
            "rows(0)[1].region='changed'",
            "rows(0)[1]=nil",
            "rows(0)[4]={}",
            "local x=rows(1)",
            "local x=rows(0)[1][0]",
            "local x=rows(0)[1].Region",
            "rows=nil",
            "local x=('x'):rep(2)",
        ] {
            let source =
                format!("{stmt}\nreturn {{title='Rows',cards={{data_table{{title='Test'}}}}}}");
            assert!(run(&source, &[sales()]).is_err(), "{stmt}");
        }
        let mut input = sales();
        Arc::get_mut(&mut input.data).unwrap().columns[1].name = "region".into();
        let source =
            "local x=rows(0)[1].region return {title='Rows',cards={data_table{title='Test'}}}";
        assert!(run(source, std::slice::from_ref(&input)).is_err());
        assert!(run(&source.replace(".region", "[1]"), &[input]).is_ok());
    }

    #[test]
    fn totals_recover_small_contributions_in_groups_running_totals_and_other() {
        let output = run(
            r#"
            local rows = {{"A",1e16},{"A",1},{"A",-1e16}}
            local s = series({"k","v"},rows)
            local tail = series({"k","v"},{{"big",2e16},{"x",1e16},{"y",1},{"z",-1e16}})
            local tenths = {}
            for i = 1,10 do tenths[i] = {"A",0.1} end
            return dashboard {title="Sums", cards={
                data_table {title="Sum", data=group_by(rows,1,2)},
                data_table {title="Running", data=running_total(s)},
                data_table {title="Other", data=top_n(tail,1)},
                data_table {title="Tenths", data=group_by(tenths,1,2)}
            }}
        "#,
            &[sales()],
        )
        .unwrap();
        assert!(output.errors.is_empty());
        for table in &output.computed {
            assert_eq!(table.rows.last().unwrap().get(1), Some("1"));
        }
    }

    #[test]
    fn change_uses_the_magnitude_of_the_previous_value() {
        let output = run(
            r#"local s = series({"k","v"},{{1,-10},{2,-5},{3,-10},{4,0},{5,5}})
            return {title="Change", cards={data_table{title="Delta", data=period_change(s)}}}"#,
            &[sales()],
        )
        .unwrap();
        assert_eq!(
            values(&output.computed[0], 1),
            [None, Some("0.5"), Some("-1"), Some("1"), None]
        );
    }

    #[test]
    fn groups_keep_all_null_keys_and_count_only_non_null_column_values() {
        let output = run(
            r#"local input={{"a",1},{"a",nil},{"a",nil},{"b",nil},{"c",false}}
            return {title="Nullable", cards={
                data_table{title="Count", data=group_by(input,1,2,"count")},
                data_table{title="All", data=group_by(input,1)},
                data_table{title="Total", data=group_by(input,1,2,"sum")}
            }}"#,
            &[sales()],
        )
        .unwrap();
        assert_eq!(
            values(&output.computed[0], 1),
            [Some("1"), Some("0"), Some("1")]
        );
        assert_eq!(
            values(&output.computed[1], 1),
            [Some("3"), Some("1"), Some("1")]
        );
        assert_eq!(values(&output.computed[2], 1), [Some("1"), None, None]);
    }

    #[test]
    fn moving_average_waits_for_a_full_window_of_rows() {
        let output = run(
            r#"local s=series({"k","v"},{{1,6},{2,9},{3,3},{4,nil}})
            return {title="Mean", cards={data_table{title="Mean",data=moving_average(s,3)}}}"#,
            &[sales()],
        )
        .unwrap();
        assert_eq!(
            values(&output.computed[0], 1),
            [None, None, Some("6"), Some("6")]
        );
    }

    #[test]
    fn helpers_preserve_time_order_and_aggregate_filtered_values() {
        let source = r#"
            if num("NaN") or num("inf") or num(false) or num(1/0) or num(nil) then return nil end
            local s = series({"month","amount"}, {{"a",10},{"b",20},{"c",0},{"d",20},{"e",5}})
            local grouped = group_by(rows(1), "region", "sales", "avg")
            return dashboard {title="Computed", cards={
                data_table {title="Mean", data=moving_average(s,2)},
                data_table {title="Total", data=running_total(s)},
                data_table {title="Change", data=period_change(s)},
                data_table {title="Top", data=top_n(s,2)},
                data_table {title="Regions", data=grouped},
                data_table {title="Counts", data=group_by(rows(1),1)},
                bar {title="Same", x="key", y="value", data=grouped}
            }}
        "#;
        let answer = run(source, &[sales(), sales()]).unwrap();
        assert!(answer.errors.is_empty(), "{:?}", answer.errors);
        let data = &answer.computed;
        assert_eq!(data.len(), 6);
        assert_eq!(answer.layout["cards"][6]["dataset"], 6);
        assert_eq!(
            values(&data[0], 1),
            [None, Some("15"), Some("10"), Some("10"), Some("12.5")]
        );
        assert_eq!(
            values(&data[1], 1),
            [Some("10"), Some("30"), Some("30"), Some("50"), Some("55")]
        );
        assert_eq!(
            values(&data[2], 1),
            [None, Some("1"), Some("-1"), None, Some("-0.75")]
        );
        assert_eq!(values(&data[3], 0), [Some("b"), Some("d"), Some("Other")]);
        assert_eq!(values(&data[3], 1), [Some("20"), Some("20"), Some("15")]);
        assert_eq!(values(&data[4], 1), [Some("15"), None]);
        assert_eq!(values(&data[5], 1), [Some("2"), Some("1")]);
    }

    #[test]
    fn moving_average_keeps_small_values_when_large_ones_leave_the_window() {
        let source = r#"local s = series({"day","sales"}, {
            {"a",1e16},{"b",1},{"c",2},{"d",nil},{"e",nil},{"f",-3}
        })
        return dashboard {title="Sales", cards={
            data_table {title="Current", data=moving_average(s, 1)},
            data_table {title="Two days", data=moving_average(s, 2)}
        }}"#;
        let result = run(source, &[sales()]).unwrap();
        assert!(result.errors.is_empty());
        let data = &result.computed;
        assert_eq!(
            values(&data[0], 1)[1..],
            [Some("1"), Some("2"), None, None, Some("-3")]
        );
        assert_eq!(
            values(&data[1], 1)[2..],
            [Some("1.5"), Some("2"), None, Some("-3")]
        );
    }

    #[test]
    fn grouping_preserves_null_keys_and_skips_underflowed_measures() {
        let input = Input {
            data: Arc::new(db::result(
                &["region", "sales"],
                &[
                    &[None, Some("6")],
                    &[Some("NULL"), Some("0e-400")],
                    &[None, Some("-1e-400")],
                    &[None, None],
                ],
            )),
            rows: Arc::from([0, 1, 2, 3]),
        };
        let source = r#"return dashboard {title="Sales", cards={
            data_table {title="Rows", data=group_by(rows(0), "region")},
            data_table {title="Mean", data=group_by(rows(0), "region", "sales", "avg")}
        }}"#;
        let result = run(source, &[input]).unwrap();
        assert!(result.errors.is_empty());
        let data = &result.computed;
        assert_eq!(values(&data[0], 0), [None, Some("NULL")]);
        assert_eq!(values(&data[0], 1), [Some("3"), Some("1")]);
        assert_eq!(values(&data[1], 0), [None, Some("NULL")]);
        assert_eq!(values(&data[1], 1), [Some("6"), Some("0")]);
    }

    #[test]
    fn top_n_keeps_the_remainder_distinct_from_real_categories() {
        let source = r#"local s = series({"region","sales"}, {
            {"Other",10},{"East",3},{"Other (2)",1},{nil,2}
        })
        return dashboard {title="Sales", cards={
            data_table {title="Top", data=top_n(s, 1)}
        }}"#;
        let result = run(source, &[sales()]).unwrap();
        assert!(result.errors.is_empty());
        let data = &result.computed[0];
        assert_eq!(values(data, 0), [Some("Other"), Some("Other (3)")]);
        assert_eq!(values(data, 1), [Some("10"), Some("6")]);
    }

    #[test]
    fn malformed_cards_do_not_hide_siblings_or_retarget_their_data() {
        let source = r#"
            local data = series({"key","value"},{{"A", 2}})
            local cyclic = {} cyclic[1] = cyclic
            return dashboard {title="Tests",cards={
                line {title="Valid", x=0,y=1,data=data},
                data_table {title="Forged",dataset=1},
                data_table {title="Both",dataset=0,data=data},
                data_table {title="Duplicate",data=series({"a","a"},{})},
                data_table {title="Cycle",data=series({"a"},cyclic)},
                data_table {title="Huge",data=series({"a"},{{[1000000]=1}})},
                data_table {title="Not finite",data=series({"a"},{{0/0}})},
                text {title="Safe",body="A note",span=6,height=180},
                bar {title="Valid",data=data,x="key",y="value",stacked=true,limit=3}
            }}
        "#;
        let output = run(source, &[sales()]).unwrap();
        assert_eq!(output.computed.len(), 1);
        let cards = output.layout["cards"].as_array().unwrap();
        assert_eq!(cards.len(), 9);
        assert_eq!(
            output.errors.iter().map(|e| e.0).collect::<Vec<_>>(),
            [1, 2, 3, 4, 5, 6]
        );
        assert_eq!(cards[1]["title"], "Forged");
        assert!(
            cards[1..=6]
                .iter()
                .all(|card| card.get("dataset").is_none())
        );
        assert_eq!(cards[7]["body"], "A note");
        assert_eq!(cards[8]["dataset"], 1);
        assert_eq!(cards[8]["stacked"], true);
    }

    #[test]
    fn drawing_helpers_scale_visible_values_and_preserve_shape_fields() {
        let source = r#"
            local input = rows(0)
            local x = scale(input[1].sales, 0, 40)
            local y = scale(input[3].sales, 0, 40, 90, 10)
            return dashboard {title="Overview", cards={
                section {title="Sales"},
                draw {title="Trend", span=12, height=200, shapes={
                    axis {x=0,y=100,x2=100,y2=100,start=0,finish=40},
                    {kind="path",points={{x,y},{scale(5,5,5), 70.5}},tone="warning"},
                    {kind="circle",x=12.5,y=y,r=1.5,tooltip="Sale",filter="region",value=input[1].region}
                }}
            }}
        "#;
        let output = run(source, &[sales()]).unwrap();
        assert!(output.errors.is_empty(), "{:?}", output.errors);
        let cards = &output.layout["cards"];
        assert_eq!(cards[0]["kind"], "section");
        assert_eq!(cards[1]["span"], 12);
        assert_eq!(cards[1]["height"], 200);
        let shapes = &cards[1]["shapes"];
        assert_eq!(shapes[0]["kind"], "axis");
        assert_eq!(
            shapes[1]["points"],
            serde_json::json!([[25, 50], [50, 70.5]])
        );
        assert_eq!(shapes[1]["tone"], "warning");
        assert_eq!(shapes[2]["value"], "A");
        assert_eq!(shapes[2]["r"], 1.5);
        let bound = super::super::evaluate(source, &[sales()]).unwrap();
        assert!(
            bound.errors.iter().all(Option::is_none),
            "{:?}",
            bound.errors
        );
        let shapes = bound.spec.cards[1].shapes.as_ref().unwrap();
        assert_eq!(shapes[2].filter, Some((0, 2)));
    }

    #[test]
    fn drawings_and_notes_use_bounded_flat_fields_and_recover_per_card() {
        let source = r#"
            local label, note = "", ""
            for i=1,200 do label ..= "🌍" end
            for i=1,10 do note ..= label end
            local cyclic = {} cyclic[1] = cyclic
            return dashboard {title="Boundaries", cards={
                draw {title="Missing"},
                draw {title="Empty", shapes={}},
                text {title="Wrong kind", shapes={{kind="circle"}}},
                draw {title="Long", shapes={{kind="text",label=label.."!"}}},
                draw {title="Cycle", shapes=cyclic},
                draw {title="Boolean", shapes={{kind="circle",r=false}}},
                draw {title="Not finite", shapes={{kind="circle",x=1/0}}},
                draw {title="Missing point", shapes={{kind="path",points={{0,1},[3]={1,2}}}}},
                draw {title="Bad pair", shapes={{kind="path",points={{0,1},{1,"2"}}}}},
                draw {title="Wide", shapes={{a=1,b=1,c=1,d=1,e=1,f=1,g=1,h=1,i=1,j=1,k=1,l=1,m=1,n=1,o=1,p=1,q=1}}},
                text {title="Long note", body=note.."!"},
                draw {title="Valid", shapes={{kind="text",label=label,x=0,y=0}}},
                text {title="Note", body=note}
            }}
        "#;
        let output = run(source, &[sales()]).unwrap();
        assert_eq!(output.errors.len(), 11, "{:?}", output.errors);
        let cards = output.layout["cards"].as_array().unwrap();
        assert!(cards[..11].iter().all(|card| card.get("shapes").is_none()));
        assert_eq!(cards[11]["shapes"][0]["label"], "🌍".repeat(200));
        assert_eq!(cards[12]["body"], "🌍".repeat(2_000));
    }

    #[test]
    fn path_segments_share_one_board_budget_and_rejected_cards_do_not_consume_it() {
        let source = r#"
            local points = {}
            for i=1,1001 do points[i] = {i % 100, i % 20} end
            local path = {kind="path",points=points}
            return dashboard {title="Boundaries", cards={
                draw {title="Too many", shapes={path,path,path}},
                draw {title="First", shapes={path}},
                draw {title="Second", shapes={path}},
                draw {title="Extra", shapes={{kind="circle",x=1,y=1,r=1}}},
                text {title="Last", body="End"}
            }}
        "#;
        let output = run(source, &[sales()]).unwrap();
        assert_eq!(
            output.errors.iter().map(|e| e.0).collect::<Vec<_>>(),
            [0, 3]
        );
        assert!(output.errors.iter().all(|e| e.1.contains(TOO_MANY_SHAPES)));
        assert_eq!(output.layout["cards"][4]["body"], "End");
    }

    #[test]
    fn generated_curve_edges_count_against_the_same_budget_as_paths() {
        let source = r#"
            local marks = {}
            for i=1,13 do marks[i] = {kind="sector",x=50,y=50,r=40,inner=20,start=0,finish=360} end
            local oval = {kind="ellipse",x=40,y=40,rx=30,ry=20}
            return dashboard {title="Shapes", cards={
                draw {title="Rings", shapes=marks},
                draw {title="Too many", shapes={oval,oval}},
                draw {title="Still fits", shapes={oval}},
            }}
        "#;
        let output = run(source, &[sales()]).unwrap();
        assert_eq!(output.errors.len(), 1);
        assert_eq!(output.errors[0].0, 1);
        assert!(output.errors[0].1.contains(TOO_MANY_SHAPES));
    }

    #[test]
    fn each_axis_charges_its_baseline_ticks_and_labels() {
        let source = r#"
            local ticks = axis {x=0,y=90,x2=100,y2=90,start=0,finish=10}
            local axes = {}
            for i=1,181 do axes[i] = ticks end
            local nine = {}
            for i=1,9 do nine[i] = {kind="circle",x=i,y=5,r=1} end
            return dashboard {title="Axes", cards={
                draw {title="1991 marks", shapes=axes},
                draw {title="Too many axes", shapes={ticks}},
                draw {title="Exactly 2000", shapes=nine},
                draw {title="One too many", shapes={nine[1]}}
            }}
        "#;
        let output = run(source, &[sales()]).unwrap();
        assert_eq!(
            output.errors.iter().map(|e| e.0).collect::<Vec<_>>(),
            [1, 3]
        );
        assert!(output.errors.iter().all(|e| e.1.contains(TOO_MANY_SHAPES)));
    }

    #[test]
    fn computed_limits_cover_the_combined_rows_and_aliased_strings() {
        let source = r#"
            local a = {}
            for i=1,1001 do a[i] = {i} end
            local large = "x"
            for i=1,19 do large = large .. large end
            local b = {}
            for i=1,9 do b[i] = {large} end
            return dashboard {title="Bounded",cards={
                data_table {title="First",data=series({"n"},a)},
                data_table {title="Combined",data=series({"n"},a)},
                data_table {title="Aliases",data=series({"a"},b)},
                data_table {title="Last",data=series({"n"},{{42}})}
            }}
        "#;
        let output = run(source, &[sales()]).unwrap();
        assert_eq!(
            output.errors.iter().map(|e| e.0).collect::<Vec<_>>(),
            [1, 2]
        );
        assert_eq!(output.computed.len(), 2);
        assert_eq!(values(&output.computed[1], 0), [Some("42")]);
    }

    #[test]
    #[ignore = "local timing comparison, run with --ignored --nocapture"]
    fn benchmark_dashboard_input_sizes() {
        let data = Arc::new(db::result(
            &["region", "amount"],
            &vec![&[Some("Europe"), Some("100")][..]; 2000],
        ));
        for datasets in [1, 2, 4, 8] {
            let inputs = (0..datasets)
                .map(|_| Input {
                    data: data.clone(),
                    rows: (0..2000).collect(),
                })
                .collect::<Vec<_>>();
            let source = format!(
                r#"local total=0
                for d=0,{} do
                    for _,row in rows(d) do total+=num(row.amount) end
                end
                return dashboard {{title="Orders",cards={{kpi {{title="Rows",aggregate="count"}}}}}}"#,
                datasets - 1
            );
            let start = Instant::now();
            let outcome = run(&source, &inputs);
            println!(
                "{datasets} x 2000 rows including numeric reads in {:?}, error {:?}",
                start.elapsed(),
                outcome.err()
            );
        }
    }

    #[test]
    fn shared_series_count_once_and_distinct_empty_series_still_charge_their_columns() {
        let source = r#"
            local headers = {}
            for i=1,512 do headers[i] = "c"..i end
            local data = series(headers, {})
            return dashboard {title="Widths", cards={
                data_table {title="First",data=data},
                data_table {title="Other view",data=data},
                data_table {title="One too many",data=series({"extra"},{})}
            }}
        "#;
        let output = run(source, &[sales()]).unwrap();
        assert_eq!(output.computed.len(), 1);
        assert_eq!(output.computed[0].columns.len(), 512);
        assert_eq!(output.errors.len(), 1);
        assert_eq!(output.errors[0].0, 2);
        assert!(output.errors[0].1.contains(TOO_LARGE));
    }
}
