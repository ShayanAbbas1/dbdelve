return dashboard {
  title = "Sales and refunds", filter = 4, range = 0, animate = true,
  cards = {
    kpi {title="Gross revenue", y=1, aggregate="sum", format="usd"},
    kpi {title="Refunds", dataset=1, y=1, aggregate="sum", format="usd"},
    kpi {title="Refund per item", dataset=1, aggregate="ratio", y=1, denominator=3, format="usd"},
    area {title="Monthly revenue", x=0, y=1, aggregate="sum"},
    ranking {title="Refunds by region", dataset=1, x=0, y=1, aggregate="sum", format="usd"},
    heatmap {title="Revenue by region and month", x=0, group=4, y=1, aggregate="sum", format="compact", wide=true},
    data_table {title="Monthly refunds", dataset=1, wide=true}
  }
}
