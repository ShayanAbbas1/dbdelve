-- One row per status with a positive order count.
local data = rows(0)
local tones = { Delivered = "positive", Transit = "accent", Delayed = "warning", Returned = "danger" }
local total = 0
for _, row in data do total += num(row.orders) end

local ring = toggle_control { id = "ring", label = "Ring", default = true }
local angle, marks = -90, {}
for i, row in data do
    local count = num(row.orders)
    local finish = angle + 360 * count / total
    local label = row.status .. " · " .. count
    local tone = tones[row.status] or "accent"
    marks[#marks + 1] = {
        kind = "sector", x = 30, y = 50, r = 42, inner = ring and 24 or 0,
        start = angle, finish = finish, tone = tone, tooltip = label,
        filter = "status", value = row.status,
    }
    marks[#marks + 1] = {
        kind = "diamond", x = 60, y = 12 + i * 13, w = 3, h = 6, tone = tone,
    }
    marks[#marks + 1] = {
        kind = "text", x = 65, y = 12 + i * 13, label = label, tone = tone,
        filter = "status", value = row.status,
    }
    angle = finish
end
if #marks == 0 then marks[1] = {kind = "text", x = 1, y = 40, label = "No orders"} end

return dashboard {
    title = "Order status", filter = "status",
    cards = {
        draw {title = "Share of orders", shapes = marks, span = 8, height = 320},
        kpi {title = "Orders", y = "orders", aggregate = "sum", span = 4},
        data_table {title = "Breakdown", wide = true},
    },
}
