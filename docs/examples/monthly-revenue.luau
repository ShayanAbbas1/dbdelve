-- SQLite input, one row per order. Use one currency throughout.
-- SELECT ordered_at, date(ordered_at, 'start of month') AS month, region, amount
-- FROM orders ORDER BY ordered_at, region
local orders = rows(0)
local regions = group_by(orders, "region", "amount", "sum")
return dashboard {
    title = "Monthly revenue",
    filter = "region",
    cards = {
        kpi {title = "Revenue", aggregate = "sum", y = "amount", format = "usd", span = 4},
        kpi {title = "Orders", aggregate = "count", span = 4},
        kpi {title = "Average order", aggregate = "avg", y = "amount", format = "usd", span = 4},
        line {title = "Revenue by region", x = "month", group = "region",
              y = "amount", aggregate = "sum", span = 8, height = 310},
        ranking {title = "Regional totals", data = regions, x = "key",
                 y = "value", aggregate = "sum", format = "usd", span = 4},
    },
}
