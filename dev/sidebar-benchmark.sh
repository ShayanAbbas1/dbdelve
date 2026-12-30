#!/usr/bin/env bash
# Run from any directory. Keep the app's database drivers out of the layout benchmark.
set -eu
cd "$(dirname "$0")/.."
bench=$(mktemp -d)
trap 'rm -rf "$bench"' EXIT
cp Cargo.lock "$bench/"
cat > "$bench/Cargo.toml" <<EOF
[package]
name = "sidebar-bench"
version = "0.1.0"
edition = "2024"

[[bin]]
name = "sidebar-bench"
path = "$PWD/dev/sidebar-benchmark.rs"

[dependencies]
gpui = { package = "gpui-pre", path = "$PWD/vendor/gpui-pre", default-features = false, features = ["test-support"] }

[profile.release]
opt-level = 2
EOF
cargo run --release --manifest-path "$bench/Cargo.toml" --target-dir "${CARGO_TARGET_DIR:-$PWD/target/sidebar-bench}" > "$bench/draws.csv"
if [[ $# -gt 0 ]]; then cp "$bench/draws.csv" "$1"; fi
python3 - "$bench/draws.csv" <<'PY'
import csv
import statistics
import sys
from collections import defaultdict

with open(sys.argv[1]) as source:
    rows = list(csv.DictReader(source))
print("method   draws  median_us  p95_us  median_ms/toggle  tree_widths")
for name in ["instant", "resize", "clip", "slide"]:
    frames = []
    totals = defaultdict(float)
    widths = set()
    for row in rows:
        if row["method"] != name:
            continue
        cost = float(row["draw_us"])
        frames.append(cost)
        totals[row["round"], row["direction"]] += cost
        if float(row["tree_width"]) > 0:
            widths.add(row["tree_width"])
    p95 = statistics.quantiles(frames, n=100)[94]
    print(f"{name:8} {len(frames):5} {statistics.median(frames):10.1f} {p95:7.1f}"
          f" {statistics.median(totals.values()) / 1000:17.3f} {len(widths):12}")
PY
