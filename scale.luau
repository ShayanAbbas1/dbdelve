return dashboard {
  title = "Order value and refunds", filter = 4, range = 0, animate = true,
  cards = {
    heatmap {title="Revenue per order", x=0, group=4, y=1, denominator=2, aggregate="ratio", format="usd", relative=true, wide=true},
    kpi {title="Gross revenue", y=1, aggregate="sum", format="usd"},
    kpi {title="Revenue per order", y=1, denominator=2, aggregate="ratio", format="usd"},
    kpi {title="Refund per item", dataset=1, y=1, denominator=3, aggregate="ratio", format="usd"},
    area {title="Monthly revenue", x=0, y=1, aggregate="sum"},
    ranking {title="Refund per item by region", dataset=1, x=0, y=1, denominator=3, aggregate="ratio", format="usd"},
    data_table {title="Monthly refunds", dataset=1, wide=true}
  }
}
