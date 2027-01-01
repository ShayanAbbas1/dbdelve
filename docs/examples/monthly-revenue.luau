-- One row per order with an ISO date, region and amount in USD.
local orders = rows(0)
local monthly = {}
for i, order in orders do
    local month = date_bucket(order.ordered_at, "month")
    if not month then
        return dashboard {title = "Monthly revenue", cards = {
            text {title = "Check order dates", body = "Use YYYY-MM-DD for every order."}
        }}
    end
    monthly[i] = {month, order.region, num(order.amount)}
end
local sales = series({"month", "region", "amount"}, monthly)
return dashboard {
    animate = true,
    title = "Monthly revenue",
    filter = "region",
    cards = {
        kpi {title = "Revenue", aggregate = "sum", y = "amount", format = "usd", span = 4},
        kpi {title = "Orders", aggregate = "count", span = 4},
        kpi {title = "Average order", aggregate = "avg", y = "amount", format = "usd", span = 4},
        line {title = "Revenue by region", data = sales, x = "month", group = "region",
              y = "amount", aggregate = "sum", span = 8, height = 310},
        ranking {title = "Regional totals", x = "region",
                 y = "amount", aggregate = "sum", format = "usd", span = 4},
    },
}
