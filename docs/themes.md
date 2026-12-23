# Themes

DBDelve can import themes from Zed and VS Code, and reads theme files you write
yourself.

## Matching the system

**Match system appearance** is on by default when there is no saved theme
or match preference. DBDelve switches between a light and a dark theme as the
system does. In Settings under Appearance, **Light theme** and **Dark theme**
each list only the themes of their side. Moving through either list previews
each theme, whichever side the system is on.

DBDelve keeps your saved match preference. If your settings only have a
saved theme, DBDelve keeps using that theme until you turn matching on.

Turning it on keeps the theme on screen as the theme for its own side.
While it is on, Select Theme lists the themes of the side the system is on now
and changes that side's theme. Turning it off keeps whichever theme is
showing.

To follow your desktop's accent color, choose **Match system colors** at the
top of the Theme picker. It works on Windows, macOS, and Linux desktops that
share an accent through the XDG Settings portal. The accent colors links,
buttons and selections. Your chosen theme supplies everything else, and its own
accent returns if the desktop stops sharing one. DBDelve can lighten or darken
the accent to keep text readable.

**Match system colors** is off by default and works with **Match system
appearance** on or off. Pick a theme for the side on screen to turn it off.

## Importing

Open the theme picker and choose **Import from Zed…** or **Import from VS
Code…** at the end of the list.

- Zed: its own defaults, the ones in Zed's themes folder
  (`~/.config/zed/themes`, under `$XDG_CONFIG_HOME` on Linux if set, or
  `%APPDATA%\Zed\themes` on Windows) and those of every installed Zed
  extension. Linux also reads the Flathub build's themes and extensions under
  `~/.var/app/dev.zed.Zed/`, after all native themes. Within each installation,
  user themes take precedence over extensions. Themes with a blurred or
  transparent background come out as glass.
- VS Code: the themes VS Code ships with, read from its install, and those of
  every extension in `~/.vscode/extensions`. On Linux, DBDelve also follows
  the `code` launcher on `PATH` to find Homebrew and tarball installs, and
  checks the system-wide and per-user Flatpak installs.

Each is previewed as you move through the list, and Enter imports it: DBDelve
converts it into a theme file of its own and switches to it. The imported
theme's name is prefixed with the app it came from, as in "Zed: One Dark" or
"VS Code: Monokai".

A theme already imported is marked so. Importing it again overwrites the file
that holds it. An import never overwrites a file holding a different theme; it
picks a free filename instead.

## Managing custom themes

Open **Select Theme**. The **Import** section follows the list of themes.

- **Import theme file…** copies a single JSON theme or TOML palette into
  the themes folder. Edit the copy there to change the theme.
- **Link palette file…** follows changes to a TOML file you choose. Pick
  **Full palette** for the background, text and accent, or **Glass accent**
  for DBDelve's glass surfaces with the palette's accent. Then choose the
  file. For example, linking `Forest.toml` offers **Forest** or **Forest Glass**.
  Windows may require permission to create symbolic links.
- **Open themes folder** shows the files in your file manager. Use it for
  JSON files that contain a family of themes, which share a single file.

Choose a unique theme name and file name. DBDelve selects the new theme
after adding it. With **Match system appearance** on, a dark theme takes
effect when the system is dark and a light theme when it is light.

Open **⋯** on a custom theme, right-click its row or press **Shift+Enter**.
The menu opens beside the row. **Esc** closes it and keeps your search.
Pressing **Enter** on the row applies the theme.

- **Rename…** keeps the selection and opacity. For a linked palette, only
  the link in the themes folder changes name. For a local JSON theme, the
  name changes inside the file.
- **Unlink…** keeps the original file.
- **Remove…** permanently deletes the local file, including edits you made
  to it. Both removal actions ask for confirmation. Removing the current
  theme restores the default for its appearance.

## Following a palette file

DBDelve can read a flat TOML palette directly. If your desktop or another
app updates a file like this one, link it once and select it like any other
theme. You do not need an editor, an extension or a script that copies
colours on every change.

```toml
mode = "dark"
background = "#0a120f"
foreground = "#d6e6ce"
accent = "#3bc754"
```

To set a custom name for the link, you can also create it yourself in the
[themes folder](#writing-your-own).
Use a name distinct from your other themes. For example, on Linux, with a
palette at `~/.config/desktop/colors.toml`, run

```sh
themes="${XDG_DATA_HOME:-$HOME/.local/share}/dbdelve/themes"
mkdir -p "$themes"
ln -s "$HOME/.config/desktop/colors.toml" "$themes/Desktop.toml"
```

Replace the source path with the path your desktop updates. Use
`dbdelve-nightly` in place of `dbdelve` for Nightly. Open **Select Theme**
and pick **Desktop**. The name comes from the link, so the choice survives
a change of palette. To follow both light and dark palettes under the same
name, turn off **Match system appearance**.

To keep DBDelve's glass surfaces and use only the accent and selection,
name the link `Desktop.accent.toml` instead. Both names give you **Desktop**,
so use just one. DBDelve adjusts the accent for readability.

Use opaque hex colours for `background`, `foreground` and `accent`. Set
`mode` to `light` or `dark`, or leave it out to infer the appearance from
the foreground and background. The full palette can also supply `magenta`,
`green`, `yellow`, `blue` and `cyan` for SQL highlighting. DBDelve saves the
last valid palette in `themes/.linked` so it can start even when the source
is missing or incomplete. It checks the source in the background and
applies changes when the file is readable again. **⋯ → Unlink…** removes
the link and its cached copy. The source file stays in place.

## Writing your own

Imported themes, and any you write yourself, live in a `themes` folder next
to DBDelve's other data:

- macOS: `~/Library/Application Support/dbdelve/themes`
- Linux: `$XDG_DATA_HOME/dbdelve/themes`, or `~/.local/share/dbdelve/themes`
- Windows: `%APPDATA%\dbdelve\themes`

Alongside TOML palettes, this folder accepts Zed theme files and DBDelve
themes in JSON. This example is DBDelve Dark, so you can save it as `harbor.json` and
change the colours from there:

```json
{
  "name": "Harbor",
  "appearance": "dark",
  "glass": false,
  "colors": {
    "surface": "#191b1c",
    "bg": "#2d2e30",
    "panel": "#232426",
    "overlay": "#393b3d",
    "control": "#414244",
    "text": "#e6e8ea",
    "text_muted": "#afb1b4",
    "text_faint": "#858689",
    "accent": "#4ba3f7",
    "on_accent": "#08090b",
    "cursor": "#59aaf8",
    "danger": "#ff645f",
    "success": "#53be70",
    "syntax_comment": "#97989b",
    "syntax_keyword": "#c4a4fe",
    "syntax_string": "#76cf8a",
    "syntax_number": "#f2b966",
    "syntax_function": "#7cbdff",
    "syntax_type": "#65d0dc",
    "syntax_variable": "#dcdee1",
    "syntax_operator": "#a9abad",
    "element_hover": "#ffffff0d",
    "element_active": "#ffffff17",
    "border": "#ffffff17",
    "border_strong": "#ffffff29",
    "selection": "#449df047",
    "edited": "#ac730052"
  }
}
```

| Field | |
| --- | --- |
| `name` | Required. Shown in the theme picker. A theme named like one DBDelve ships is skipped. |
| `appearance` | `"dark"` or `"light"`. Picks the theme any missing colour comes from: DBDelve Dark or DBDelve Light. Defaults to dark. |
| `glass` | `true` paints the window over the blurred desktop, the way the Glass themes do. Defaults to `false`. |
| `colors` | Every key is optional. Any you leave out comes from DBDelve Dark or Light. |

Colours are written `#RGB`, `#RGBA`, `#RRGGBB` or `#RRGGBBAA`. A value in any
other form is ignored, and that colour falls back to DBDelve's.

| Colour | Where it shows |
| --- | --- |
| `bg` | The brightest plane: the results grid. |
| `panel` | One step behind `bg`: the editor and the active tab. |
| `surface` | Chrome, furthest back: sidebar, titlebar, status bar, table headers. |
| `overlay` | Floating panels such as the palette. |
| `control` | Buttons at rest. |
| `text`, `text_muted`, `text_faint` | Body text, secondary text, and the faintest text, such as hints. |
| `accent` | The highlight colour: focus, links and active items. |
| `on_accent` | Text drawn on the accent. |
| `cursor` | The text cursor. |
| `danger`, `success` | Errors and destructive actions, and success messages. |
| `syntax_*` | SQL highlighting: `comment`, `keyword`, `string`, `number`, `function`, `type`, `variable` and `operator`. |
| `element_hover`, `element_active` | Washes under whatever the pointer is over, and under the active tab or chip. |
| `border`, `border_strong` | Dividers, and outlines that must stand out. |
| `selection` | Selected text and selected grid cells. |
| `edited` | Grid cells changed but not yet applied. |

The colours from `bg` to `syntax_operator` are solid. If you give one an alpha,
it is flattened over `surface`. The last six are washes painted over whatever
sits under them, so give them a low alpha, as above.

DBDelve reloads changes to theme files while it is open, usually within a
second. If an edit makes a theme file invalid, DBDelve keeps its last valid
version until the file can be read again.
