return dashboard {
  title = "Sales performance", filter = 4, range = 0,
  cards = {
    kpi {title="Gross revenue", y=1, aggregate="sum", format="usd"},
    kpi {title="Orders", y=2, aggregate="sum"},
    kpi {title="Revenue per order", aggregate="ratio", y=1, denominator=2, format="usd"},
    area {title="Monthly revenue", x=0, y=1, aggregate="sum"},
    ranking {title="Revenue by region", x=4, y=1, aggregate="sum", format="usd"},
    heatmap {title="Revenue by region and month", x=0, group=4, y=1, aggregate="sum", format="compact", wide=true},
    data_table {title="Source rows", wide=true}
  }
}
