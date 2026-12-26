return dashboard {
  title = "Sales performance", filter = 4,
  cards = {
    kpi {title="Gross revenue", y=1, aggregate="sum", format="usd"},
    kpi {title="Orders", y=2, aggregate="sum"},
    kpi {title="Customers", y=3, aggregate="sum"},
    area {title="Monthly revenue", x=0, y=1, aggregate="sum"},
    ranking {title="Revenue by region", x=4, y=1, aggregate="sum", format="usd"},
    heatmap {title="Regional revenue by month", x=0, group=4, y=1, aggregate="sum", format="compact", wide=true},
    data_table {title="Source rows", wide=true}
  }
}
