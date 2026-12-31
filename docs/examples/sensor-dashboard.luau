-- Each cycle contains one reading per sensor in the SQLite demo.
-- Keep the same axes across all sensors so their traces are comparable.
local show_points = toggle_control { id = "points", label = "Show readings", default = true }
local samples = rows(0)
local sensors = group_by(samples, "sensor", "fault", "sum").rows
local by_sensor = {}
local faults = 0
for _, row in samples do
    local name = row.sensor
    if not by_sensor[name] then by_sensor[name] = {} end
    local readings = by_sensor[name]
    readings[#readings + 1] = row
    faults += num(row.fault)
end

local shapes = {}
local function add(shape)
    shapes[#shapes + 1] = shape
end

-- Leave gaps where the sensor reported no temperature.
local function trace(readings, left, top, width, height, detail)
    local points = {}
    local function flush()
        if #points > 1 then add {kind = "path", points = points} end
        points = {}
    end
    for _, row in readings do
        local temp = num(row.temperature_c)
        if temp then
            local x = scale(row.cycle, 0, 32, left, left + width)
            local y = scale(temp, 16, 36, top + height, top)
            points[#points + 1] = {x, y}
            if detail and show_points then
                add {
                    kind = "circle", x = x, y = y, r = 1.6,
                    tone = num(row.fault) == 1 and "warning" or "positive",
                    tooltip = "Cycle " .. row.cycle .. " · " .. row.temperature_c .. " °C",
                }
            end
        else
            flush()
        end
    end
    flush()
end

local heading = "Temperature by sensor · select a status bar or name to inspect a sensor"
local title = "Sensor health"
if #sensors == 1 then
    title = sensors[1][1]
    heading = title .. " · °C by six-minute cycle"
    add(axis {x = 6, y = 84, x2 = 96, y2 = 84, start = 0, finish = 32})
    add(axis {x = 1, y = 84, x2 = 1, y2 = 4, start = 16, finish = 36})
    trace(by_sensor[title], 6, 4, 90, 80, true)
elseif #sensors == 0 then
    add {kind = "text", x = 1, y = 35, label = "No readings in this selection"}
else
    -- Six columns, four rows. The number next to each name counts faults.
    local top = 0
    for i, sensor in sensors do
        local name, count = sensor[1], sensor[2]
        local left = 1 + ((i - 1) % 6) * 16.5
        local readings = by_sensor[name]
        local tone = count > 0 and "warning" or "positive"
        local tip = name .. " · " .. count .. " of " .. #readings .. " unhealthy"
        add {
            kind = "text", x = left, y = top, label = name .. " · " .. count,
            tone = tone, tooltip = tip, filter = "sensor", value = name,
        }
        add {
            kind = "rect", x = left, y = top + 8, w = 3, h = 13,
            tone = tone, tooltip = tip, filter = "sensor", value = name,
        }
        trace(readings, left + 3.5, top + 7, 11.5, 15, false)
        if i % 6 == 0 then top += 25 end
    end
end

-- Average each cycle first, then smooth the last three nonempty cycles.
local means = group_by(samples, "cycle", "temperature_c", "avg")
local trend = moving_average(series({"cycle", "mean_c"}, means.rows), 3)

return dashboard {
    title = title .. " · " .. faults .. " of " .. #samples .. " unhealthy",
    filter = "sensor",
    animate = true,
    cards = {
        draw {title = heading, span = 12, height = 350, shapes = shapes},
        kpi {title = "Readings", span = 3, aggregate = "count"},
        kpi {
            title = "Unhealthy", span = 3, y = "fault", aggregate = "avg",
            format = "percent", tone = faults > 0 and "warning" or "positive",
        },
        kpi {title = "Mean temperature (°C)", span = 3, y = "temperature_c", aggregate = "avg"},
        kpi {title = "Mean pressure (kPa)", span = 3, y = "pressure_kpa", aggregate = "avg"},
        line {
            title = "Mean temperature (°C) · three-cycle moving average", span = 7,
            data = trend, x = "cycle", y = "mean_c",
        },
        ranking {
            title = "Peak temperature (°C)", span = 5, x = "sensor",
            y = "temperature_c", aggregate = "max", limit = 5,
        },
        data_table {title = "Selected readings", span = 12},
    },
}
