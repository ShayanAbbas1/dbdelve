# Sidebar transitions

DBDelve uses a **fixed-width tree inside a clipping container**. This follows
[Zeron's GPUI pane container](https://github.com/zeronsh/zeron/blob/4d03fa26e94b333b64b9e1bddc85f20d350f83f1/crates/ui/src/shell.rs#L4050-L4106).
The clip changes width over 180 ms. An interrupted toggle starts at the
currently visible fraction. The resizable split only sees settled widths.

## Headless GPUI results

Run `dev/sidebar-benchmark.sh /tmp/sidebar.csv` from the repository root to
print the summary and keep each draw's timing and measured geometry.
The script needs Rust, Bash and Python 3. It builds the vendored GPUI with
test support in a temporary Cargo project using the repository lockfile as
a starting point. No database is required.

| Approach | Draws | Median draw (ms) | p95 draw (ms) | Median total draw time per toggle (ms) | Distinct positive tree widths |
| --- | ---: | ---: | ---: | ---: | ---: |
| Instant | 400 | 1.567 | 1.852 | 1.567 | 1 |
| Resize the tree | 4,400 | 1.599 | 1.915 | 17.586 | 19 |
| Clip the tree | 4,400 | 1.571 | 1.933 | 17.325 | 1 |
| Slide the tree using a negative margin | 4,400 | 1.614 | 1.976 | 17.789 | 1 |

Clipping kept the tree at 280 px and had the lowest median total draw
time among the animations. Summing each round's close and open draws,
clipping took less time than sliding in 155 of 200 rounds and less than
resizing in 149. Resizing had a slightly lower p95 draw time. The timing
differences are small. Stable row geometry is the stronger reason to
choose clipping. Instant toggling costs the least overall and is available
under Settings > Appearance > Window > Use animations.

## What was measured

- Linux x86-64 cloud VM, AMD EPYC 9V74, four CPU quota, Rust 1.99.0,
  optimization level 2. GPUI TestAppContext at 1280 × 800, with 30 tree
  rows and 30 × 10 grid cells represented by styled elements.
- Four warm-up rounds followed by 200 measured rounds, rotating the order.
  Each method closes and opens once per round. Each animation samples the
  production curve at 60 Hz through completion, giving 11 draws per toggle.
  Instant mode draws only the final state.
- The timer covers GPUI's window draw and arena clear. Canvas probes
  record tree width and content position. Every draw checks the position
  against the expected visible width within one logical pixel.
- These timings measure CPU-side work in the layout fixture. Total work is
  spread across the transition. The fixture omits the real workspace,
  text shaping, the resize handle, GPU presentation and OS frame scheduling.
  It cannot establish live frame rate, power consumption or idle CPU use.

## Desktop scenarios

These captures come from a running Linux DBDelve window using an isolated
SQLite database, Xvfb at 1440 × 960 and Mesa software rendering. The local
desktop build used shared DuckDB 2.0.0 with its bundled-only linker reference
omitted. The sidebar and settings sources were the same as in this change.

| Scenario | Observation |
| --- | --- |
| Open in simple mode | The measured left edge of the editor moved through 0, 67, 146, 190, 211, 219 and 221 px relative to the window. See [opening](sidebar/opening.png) and [open](sidebar/open.png). |
| Resize in complex mode, then close and reopen | The editor edge moved from 481 px to 0 and returned to 481 px. Reversing during exit also restored the open width. |
| [Disable animation](sidebar/settings.png) and restart | The saved switch remained off. The edge moved directly between 221 and 0 px on both toggles. |
| Hide with focus in a filter | The GPUI keyboard tests cover instant dismissal and a filter regaining focus during exit. Both subsequently dispatch the focus-sidebar shortcut. |

Pixel positions were sampled from screen captures. Samples can miss frames.
The 180 ms duration is the configured curve length, not a measurement of
end-to-end display latency.

### Idle after toggling

Each column used a fresh app launch on the same SQLite profile in simple mode.
After two seconds to settle, each sample counted DBDelve process CPU ticks
from Linux `/proc` and XDamage window updates for ten seconds. CPU is a
percentage of one core. The SQL editor had focus except in the last row.

| State | On, CPU | Off, CPU | On, updates | Off, updates |
| --- | ---: | ---: | ---: | ---: |
| Before toggling | 17.75% | 17.58% | 20 | 20 |
| Hidden | 16.86% | 17.48% | 20 | 20 |
| Reopened | 15.93% | 17.17% | 21 | 20 |
| After ten rapid toggles | 14.98% | 15.17% | 20 | 21 |
| Sidebar tree focused | 0.90% | 0.70% | 0 | 0 |

Neither run showed a sustained increase in updates after toggling. The
editor's roughly two updates per second are consistent with a blinking caret.
XDamage can coalesce updates. These single samples from a development build
with software rendering do not establish a CPU advantage for either setting.

## Luau filter scenarios

Run the following in SQLite and create a dashboard from the result. Use
the same 1440 × 960 desktop setup as above. Select Jan from All and then
clear the filter. Repeat with **Use animations** off.

```sql
SELECT 'Jan' AS month, 'West' AS region, 10 AS sales
UNION ALL SELECT 'Jan','East',2
UNION ALL SELECT 'Feb','West',2
UNION ALL SELECT 'Feb','East',6

```

```luau
local details = toggle_control{id="details", label="Details", default=true}
return dashboard {
  title = "Sales by region",
  filter = "month",
  animate = true,
  cards = {
    kpi {title=details and "Sales" or "Total", y="sales", aggregate="sum", span=4},
    ranking {title="Regions", x="region", y="sales", aggregate="sum", span=8},
    bar {title="Regional sales", x="region", y="sales", aggregate="sum", span=12},
  }
}
```

Each strip shows successive distinct screen captures from top to bottom.
Measure the first card's top border at screen x = 268 and the East bar's
blue fill in pixels, before downscaling the strips. The bar represents
8/12 of the leading total initially and 2/10 after filtering.

| All → Jan | Card top (px) | East bar width (px) |
| --- | --- | --- |
| [Before](sidebar/filter-before.png) at c40608f | 184, 190, 187, 185, 184, 184 | 181, 181, 96, 63, 54, 54 |
| [After](sidebar/filter-after.png) | 184 throughout | 181, 181, 181, 95, 60, 54 |
| [Off](sidebar/filter-off.png) | 184 throughout | 181, 181, 54 |

The first unchanged values include waiting for Luau. Disabling animation
skips intermediate values once the result is available. Clearing the
filter also kept the card at 184 px. The app logged one SQL statement
across the three changes. These samples measure displacement and show
interpolation. They cannot establish a frame rate on a hardware GPU.

For the wrapped toolbar case, append a fourth card
`data_table {title="Records", span=12}`. In a separate run with motion
off, removing the row-limit control during calculation had moved the
grid up by 40 px. With the [disabled control](sidebar/filter-toolbar.png)
the first white pixel inside the card at x = 580 stayed at y = 225 px
before, during and after calculation. The border was at y = 224 px.
The table kept all four rows until the ranking updated, then showed
both January records. The GPUI control test also holds a script pending
for one draw at a narrower window width.
