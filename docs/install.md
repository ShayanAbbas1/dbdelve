# Installing DBDelve

## macOS

Apple Silicon, macOS 12 or later — that's what it's built and tested on. Intel
and older macOS aren't blocked by anything in the code, they're just untested.

Both casks require Homebrew 6.0.13 or later. Check with `brew --version`.
Older versions can report `undefined method 'run'` while reading the cask,
even with `brew info`. Run `brew update` before retrying the install.

```sh
brew install --cask ShayanAbbas1/dbdelve/dbdelve
```

DBDelve is signed ad-hoc: there's no Developer ID behind it and nothing is
notarized, so Gatekeeper declines to open it while the download's quarantine
flag is set. The cask clears that flag as it installs.

After that it updates itself: when a release is out, the titlebar says so, and
**Update and restart** in its menu downloads it, checks its signature, replaces
the app and opens the new one. That needs the app to live somewhere you can
write to, such as `/Applications` on an administrator account; one run from the
`.dmg`, or from a folder you can't write to, links to the release instead.

Your connections and query history are kept outside the app and survive updates.
macOS will ask once more for the saved passwords in your Keychain after each
update, because each release carries a different ad-hoc signature. I'll
pay for a Developer ID if enough people end up using this, which removes all of
the above.

Without Homebrew, one line installs the latest release into `/Applications`
(or `~/Applications` when that isn't yours to write to):

```sh
curl -fsSL https://raw.githubusercontent.com/ShayanAbbas1/dbdelve/main/install.sh | sh
```

Nothing it downloads is quarantined, so the app just opens. If `minisign` is
installed it also checks the release's signature, and installs nothing that
fails the check.

Or take the `.dmg` from [the latest release][releases] and drag DBDelve to
Applications. A browser quarantines what it downloads and nothing clears that
for you this way, so do it once before opening the app:

```sh
xattr -dr com.apple.quarantine /Applications/DBDelve.app
```

From then on it updates itself the same way.

To build it yourself instead, `DBDELVE_CHANNEL=release dev/bundle.sh` produces
`target/DBDelve.app` with the release build, icon and signature. Drag that to
Applications; the quarantine step doesn't apply here.

## Linux

One line installs the latest release for your architecture under `~/.local`,
with no root:

```sh
curl -fsSL https://raw.githubusercontent.com/ShayanAbbas1/dbdelve/main/install.sh | sh
```

It downloads the tarball described below and runs the `install.sh` inside it.
If `minisign` is installed it also checks the release's signature, and installs
nothing that fails the check. It needs `curl`, `tar` and `bash`. An install made
this way updates itself, see [Updating](#updating).

Or install from the AUR:

```sh
yay -S dbdelve-bin
```

It's maintained by
[@0PandaDEV](https://github.com/0PandaDEV), not by this project. Thanks for
packaging it!

A tarball or an AppImage, x86_64 or aarch64, built on Ubuntu 22.04 — that is
the oldest glibc either will run against, so anything at least that new is
fine. X11 and Wayland both work, and you need a Vulkan or OpenGL driver, a
Secret Service keyring (gnome-keyring or KWallet) for saved passwords, and
xdg-desktop-portal for the export dialog.

Take `dbdelve-<version>-linux-<arch>.tar.gz` from [the latest release][releases]
and run the `install.sh` inside it:

```sh
tar xzf dbdelve-*-linux-*.tar.gz
cd dbdelve-*-linux-*/
./install.sh
```

Everything goes under `~/.local`, so no root: the binary to `~/.local/bin`, the
icons and the desktop entry where your desktop looks for them, which is what
puts DBDelve in the app menu. Make sure `~/.local/bin` is on your PATH —
`install.sh` says so if it isn't. The installed app updates itself, and
running the next release's `install.sh` over it works too;
`./install.sh --uninstall` reverses it and leaves your connections and query
history alone.

Or take `dbdelve-<version>-<arch>.AppImage` from the same release, which is one
file that runs where it lands:

```sh
chmod +x dbdelve-*.AppImage
./dbdelve-*.AppImage
```

It carries the libraries that are safe to carry and takes the graphics drivers
from your machine, so it runs on distributions either side of the one it was
built on. Running any AppImage needs FUSE 2, which Ubuntu 22.04 and later no
longer install — `sudo apt install libfuse2`, or `libfuse2t64` on 24.04 and
later, is usually the only thing missing. Failing that,
`./dbdelve-*.AppImage --appimage-extract` unpacks it and `squashfs-root/AppRun`
runs it with no FUSE at all.

What it does not do is put DBDelve in the app menu: an AppImage on its own is
just a file you run, so there is no desktop entry and no icon until you
integrate it — Gear Lever and AppImageLauncher both do that, or you copy the
entry out by hand. The tarball does it for you, which is still the reason to
prefer it. An AppImage in a folder you can write to updates itself in place,
see [Updating](#updating).

One unpacked with `--appimage-extract` does not: to update it, download the
next release and unpack that. Nor does one started with
`--appimage-extract-and-run`, since its restart would need the FUSE it ran
without; `APPIMAGE_EXTRACT_AND_RUN=1` in the environment does the same job
and does update, because the restart keeps it.

To build it yourself instead, on Debian or Ubuntu the build needs:

```sh
sudo apt install build-essential pkg-config cmake libfontconfig-dev \
  libxkbcommon-dev libxkbcommon-x11-dev libwayland-dev libdbus-1-dev
cargo build --release
```

The binary lands at `target/release/dbdelve` and runs from anywhere;
`dev/package-linux.sh` wraps that same build into the tarball above and
`dev/package-appimage.sh` into the AppImage. Connections and query history go
to `$XDG_DATA_HOME/dbdelve`, or `~/.local/share/dbdelve`.

## Windows

x86_64, from [the latest release][releases]. The installer is the
recommended way. It asks whether to put DBDelve in AppData (just for you, no
administrator) or Program Files (all users). Connections and query history
stay in `%APPDATA%\dbdelve` either way, and uninstall leaves them there.

```text
dbdelve-<version>-windows-x86_64-setup.exe
```

The installer is unsigned, so SmartScreen will warn on the first run: More
info, then Run anyway. A Start Menu shortcut is created; a desktop one is
offered and off by default.

Failing that, the zip is the portable build: unzip it and run `dbdelve.exe`.
Nothing is installed.

To build it yourself instead, the build needs the MSVC toolchain and the
Windows SDK, which is what compiles the bundled SQLite and GPUI's shaders:

```sh
cargo build --release
```

The binary is `target\release\dbdelve.exe`. `dev/package-windows.ps1` wraps
that same build into the zip above, and into the installer if [Inno Setup][]
is on the machine (`choco install innosetup`). Passwords go in Credential
Manager. The window draws its own title bar, buttons included. Chords are
the same as macOS with Ctrl in place of Cmd.

## Nix

The repo is a flake for x86_64 and aarch64 Linux and Apple Silicon macOS. It
builds DBDelve and the ODBC bridge from source, so the first install compiles
the whole app.

Try it without installing:

```sh
nix run github:ShayanAbbas1/dbdelve
```

Install it into your profile:

```sh
nix profile install github:ShayanAbbas1/dbdelve
```

That follows `main`. To stay on a release, name its tag:
`github:ShayanAbbas1/dbdelve/v0.8.0`.

On NixOS or nix-darwin, add the flake as an input and use its overlay:

```nix
{
  inputs.dbdelve.url = "github:ShayanAbbas1/dbdelve";

  # in a NixOS or nix-darwin module:
  nixpkgs.overlays = [ inputs.dbdelve.overlays.default ];
  environment.systemPackages = [ pkgs.dbdelve ];
}
```

Or skip the overlay and use
`inputs.dbdelve.packages.${pkgs.stdenv.hostPlatform.system}.default`. On macOS
the package holds `DBDelve.app`, and nix-darwin links it into
`/Applications/Nix Apps`.

A Nix install doesn't update itself. Update it with Nix:
`nix profile upgrade dbdelve`, or `nix flake update dbdelve` and a rebuild.

`nix develop` opens a shell with the pinned Rust toolchain and the libraries
the build needs.

## Database drivers

If a database shows **Install** beside it in the connection picker, choose it
to download the driver without leaving the list. If it doesn't, you can connect
right away. You can also install drivers from the welcome screen or
**Settings → Drivers**, which lists what your copy of DBDelve includes. The
first installation needs access to GitHub Releases.
DBDelve downloads the signed metadata for your platform, verifies the executable
and checks that it starts before making it available. No restart is needed.

GitHub retains the latest 14 nightly releases. If your nightly is older,
update it before installing or repairing a driver. Installed drivers keep
working offline.

### Keeping existing connections on upgrade

**Update and restart** updates DBDelve and your installed native drivers
together, including drivers you have installed without saving a connection.
If a saved connection uses a driver that moves out of the app, DBDelve
prepares it for you too. The updater verifies the required drivers before
replacing the app. If that step fails, the current version stays in place
and you can retry.

Older versions and external installers can skip this check. In that case
DBDelve prepares drivers in the background on first launch. Open the
upgraded app while online before traveling. A driver that was only inside
the previous app needs its first download before you can connect.
Your profiles and passwords stay in place. Driver downloads never send
your connection details to GitHub.

Once installed, a driver works offline. If setup fails you can retry from
the saved connection or **Settings → Drivers**. Under **Manage**, you can
repair a damaged installation or remove a driver after disconnecting.
Removing a driver keeps your saved connections. Open sessions keep their
current driver until you reconnect.

Source builds with Cargo's default features include all native drivers.
Use `cargo build --release --no-default-features --features desktop` for the release selection.
The Nix build keeps the native drivers linked so Nix manages their updates.

## Other databases through ODBC

Databases DBDelve doesn't support natively, such as IBM Db2, connect through the ODBC
bridge that ships with DBDelve. You install your database's own ODBC driver;
DBDelve doesn't bundle any.

- **Linux** needs the unixODBC package, which provides `libodbc.so.2`:
  `sudo apt install unixodbc`. The tarball and the AppImage both use it.
- **macOS** carries its own unixODBC, which reads `/etc/odbcinst.ini` and not
  Homebrew's configuration. Put the driver's absolute path in the connection
  string, `DRIVER=/absolute/path/to/lib.dylib`, instead of a driver name. An app
  opened from Finder doesn't get your shell's environment variables either, so
  `ODBCSYSINI` and the like have no effect.
- A driver downloaded with a browser may be quarantined, and macOS then refuses
  to load it: `xattr -dr com.apple.quarantine <driver directory>`.
- **Windows** uses the system ODBC manager. That path is untested.

## Nightly

DBDelve Nightly is built from `main` every day that it changes. It has what
has been merged since the last release, before that release is cut. It is a
separate app: its own name and icon, its own connections, settings and saved
passwords, and its own logs. It installs beside DBDelve and never replaces it.
It updates itself to newer nightlies only, never to a release.

macOS, with [Homebrew 6.0.13 or later](#macos):

```sh
brew install --cask shayanabbas1/dbdelve/dbdelve@nightly
```

macOS or Linux, without it:

```sh
curl -fsSL https://raw.githubusercontent.com/ShayanAbbas1/dbdelve/main/install.sh | sh -s -- --nightly
```

Or take its files from the newest pre-release on [the releases page][all-releases]:

| | DBDelve | DBDelve Nightly |
|---|---|---|
| macOS | `DBDelve-<version>.dmg` | `DBDelve-Nightly-<version>.dmg` |
| Linux tarball | `dbdelve-<version>-linux-<arch>.tar.gz` | `dbdelve-nightly-<version>-linux-<arch>.tar.gz` |
| Linux AppImage | `dbdelve-<version>-<arch>.AppImage` | `dbdelve-nightly-<version>-<arch>.AppImage` |
| Windows installer | `dbdelve-<version>-windows-x86_64-setup.exe` | `dbdelve-nightly-<version>-windows-x86_64-setup.exe` |
| Windows zip | `dbdelve-<version>-windows-x86_64.zip` | `dbdelve-nightly-<version>-windows-x86_64.zip` |

It installs as `DBDelve Nightly.app` on macOS, as `~/.local/bin/dbdelve-nightly`
on Linux, and as **DBDelve Nightly** in its own folder on Windows. Its data is
in a `dbdelve-nightly` folder next to DBDelve's `dbdelve` one. DBDelve Nightly
can import DBDelve's connections, saved passwords, queries and settings. It
copies them and never writes to DBDelve's data.

## Charts and dashboards

Run a query or open a table preview, then select **Chart** beside **Table**.
Choose **Bar**, **Line**, **Area** or **Scatter**. Pick a label column for X and a numeric
column for Y. Scatter needs two numeric columns. These plots use the first
256 valid points from up to 2,000 fetched rows in result order. **Row count**
counts the first 256 distinct X values across up to 2,000 fetched rows.
The count beside the title tells you how much of the result it used.
Row counts skip category labels larger than 4 KiB.
For totals across a whole table, group and order the data in your query first.

**Save snapshot** stores the plotted labels and values in a local JSON file
under the connection's query directory. These files can contain sensitive data.
The chart icon in the titlebar reopens the dashboard. You can collect snapshots
from different queries on the same connection, up to 24 per target. Removing
the connection also removes its snapshots. Opening a dashboard never
replays SQL. Run a query again and save a new snapshot to capture new data.

**New board** builds a dashboard from one result. Filter a category to update
all cards together or drill into a chart and inspect the matching records.
**Edit** lets you change the layout or measures using the
[JSON and Luau grammar](visualizations.md). Change the title to save a separate board.
Open **Dashboard → Interactive boards** to find your saved boards.

A board can keep all rows fetched by the grid. For linked boards, choose a
preset, **Custom…** or **No limit** before refreshing. Save to remember the
choice. No limit keeps all rows returned by each query and can use substantial
memory and disk space. Aggregate in SQL when possible. Agent previews start
at 2,000 rows and require approval for more, up to 100,000 and 4 MiB combined.
Boards support 36 cards, eight datasets and 512 columns in total. Each target
holds up to 24 boards. Local snapshots can contain sensitive rows and SQL.
Review the source before saving it or keep a data-only copy. For eligible
reads, **Refresh** asks before running the original query on a separate
connection. Check the new data and save again to keep it. A board never
runs SQL because a script or an agent supplied a visualization.

## Agent conversations

Enable **Settings → AI Features**. Open or hide the agent panel from the
titlebar or with **Cmd+I** on macOS and **Ctrl+I** elsewhere. To change
the shortcut, look for **Toggle Agent Panel** in Settings. Drag the left
edge of the panel to resize it. Choose an agent at the top of the panel.

### Use an installed agent

Open the panel to find Codex, Claude Code, OpenCode, Antigravity, Cursor and GitHub Copilot.
The picker shows which tools are installed. If you're signed in to Codex
or Claude Code, DBDelve selects your tool and shows the account email when
available. When both are signed in, Codex is the default. Otherwise DBDelve
looks for OpenCode, Antigravity, Cursor and GitHub Copilot before considering a separate
connector. You can choose a different agent before sending. The panel
remembers your choice in this workspace, including when you start a new
chat.

DBDelve asks the installed Codex CLI for its account status with
`account/read` over its local app server. For Claude Code it runs
`claude auth status --json`. OpenCode, Antigravity, Cursor and GitHub Copilot support the
Agent Client Protocol (ACP) directly. The picker checks whether those
commands are installed and leaves account selection to the CLI.
Checking for agents never sends your draft, downloads software or grants
database access. DBDelve doesn't read your credentials or store account
details on disk. Sign-in and billing stay with your tool. Your provider’s
terms, usage limits and account settings apply. Confirm that your account
allows this use before sending.

If an agent is missing, choose **Installation guide** to open its official
instructions. If Codex or Claude Code reports you're signed out, choose
**Sign in** to let your installed CLI open the browser. Complete sign-in
there. DBDelve waits up to five minutes, then checks the account again.
If the browser doesn't open or requests a code, choose **Cancel**. You can
always run your tool’s sign-in command in a terminal and choose **Check
again**. Never paste a code or token into the chat.

Use the refresh button beside the account to check for changes before
sending. If Codex or Claude Code reports an API key, the panel requires a
separate **Use API key billing** confirmation before you can send. Other
tools may use credentials already configured in their CLI. Your provider's
configuration and plan determine charges even when an account is shown.

### Provider commands

Use a current version of the CLI. The native integrations were tested with
Codex 0.180.0 and Claude Code 2.1.358. DBDelve checks absolute directories on
its `PATH` and common desktop install locations, including Homebrew on
macOS and `~/.local/bin`, Volta and nvm on macOS and Linux. On Windows it
looks for native executables and known package entry points. It never
runs a shell to load aliases or execute a `.cmd` file.

| Agent | Installation guide | Interface DBDelve uses | Sign in from a terminal |
| --- | --- | --- | --- |
| Codex | [Codex CLI](https://developers.openai.com/codex/cli/) | `codex app-server` | `codex login` |
| Claude Code | [Claude Code](https://code.claude.com/docs/en/setup) | `claude` in streaming mode | `claude auth login` |
| OpenCode | [OpenCode CLI](https://opencode.ai/docs/) | `opencode acp` | `opencode auth login` |
| Antigravity | [Antigravity CLI](https://antigravity.google/docs/cli/overview) | `agy acp --process-per-session` | `agy acp --login` |
| Cursor | [Cursor CLI](https://cursor.com/docs/cli/installation) | `cursor-agent --trust acp` | `cursor-agent login` |
| GitHub Copilot | [GitHub Copilot CLI](https://docs.github.com/en/copilot/how-tos/copilot-cli/install-copilot-cli) | `copilot --acp` | `copilot login` |

If the Codex or Claude Code CLI is absent, DBDelve can also use an
existing `codex-acp` or `claude-agent-acp` connector. The picker shows
**Connector installed** in this case. The label **ACP connector · Billing
unverified** reminds you to check that connector’s credentials and charges.
DBDelve never installs a connector. It only runs a login command when you
choose **Sign in**.

### Custom ACP provider

Choose **Custom ACP** in the agent picker before the first message. Use a
trusted local program that speaks Agent Client Protocol v1 over stdio.
It runs with your operating system account’s permissions and may use its own
tools and credentials. Complete any required sign-in outside DBDelve.

1. Enter a display name and the full executable path. On Windows, choose
   an `.exe`. For scripts, choose the interpreter and pass the script path
   as an argument.
2. Optionally enter one argument per line. A line with spaces stays one
   argument. DBDelve skips empty lines and passes arguments literally.
   Leave out shell quotes and variable substitutions.
3. Optionally enter environment variables, one `NAME=value` per line.
   DBDelve reserves `PATH` and names beginning with `DBDELVE_`. Arguments and
   values are visible in the form. Keep secrets in the agent’s own settings.
4. **Test connection** runs the program and gives it 15 seconds to initialize
   and open an empty session. DBDelve sends no prompt, attachment or database
   tools during the test.
5. **Use agent** selects the configuration and clears prior attachments and
   database access. Sending a message starts the agent. To attach objects with
   `@`, choose a database again. Database tools require the agent to support
   MCP servers over stdio through ACP.

Each workspace remembers one custom configuration in memory. Return to
**Custom ACP** to edit it, starting a new chat first if needed. Closing the
workspace or turning off AI features clears the launch settings. Completed
chat history can retain the provider name.

### Start a conversation

The conversation starts with your first message and continues across
turns. Your harness controls sign-in, model availability, usage limits and
billing. Check which credentials and tools it uses before sending data.
Prompts, attachments and tool results can reach its provider.

- Open **Agent setup and privacy** with the info icon to review how the
  selected agent connects. For built-in ACP providers, you can also copy
  the launch command.
- Choose a model at the bottom of the composer before you send. The
  default lets your CLI choose. Codex lists the model names and IDs it
  reports. Claude Code offers Sonnet, Opus and Haiku aliases. After the
  conversation starts, the composer shows the resolved version when the
  provider reports it. Hover over a model to see the full ID.
  Use **Custom model ID…** to specify an exact version or an ACP model,
  including its provider prefix when needed. An ACP adapter must advertise
  that ID when it creates the session. Choose **New chat** to change models.
  A different agent or account resets the model to its default.
- Choose a starter to draft a dashboard, data exploration or SQL question.
  Suggestions adapt to available tools and attached columns. They only fill
  an empty draft. Edit it, then press **Enter** to send or **Shift+Enter**
  for a new line.
- **No database** is the default. To give this chat database tools,
  open that menu and choose a connection by name. Each entry shows its
  engine and access mode. Choose **Both connections** or **All N connections**
  to include all the listed connections. Sharing another connection later
  won’t add it to the chat. Changing the active tab won’t change the choice.
  Your AI Features permissions still apply, including automatic reads or
  writes where allowed. The provider may also have tools of its own.
- If the list is empty, choose **Manage database access…** to open
  **AI Features**. On macOS and Linux, follow steps 1–3 under
  [Connecting an agent](#connecting-an-agent). Skip external registration.
  Starting a chat never turns on the server or shares a profile. Choose
  **New chat** to change access after sending a message.
- With a database selected, type `@` in the message field. Narrow the
  list with a name like `@orders` or `@sales.orders`. You can also search
  by connection name or routine signature. Use the page arrows to browse
  more matches. Click an object or
  use the arrow keys and **Enter** or **Tab** to attach it. **Escape**
  dismisses the list. Click a chip to remove it. You can attach up to
  ten objects per message.
  The picker searches the selected connections’ loaded schemas, tables,
  views, routines and sequences. Open the connection in the explorer if
  its catalog hasn't loaded. For shared files, only the granted tables
  appear. Attachments identify the connection and object, including the
  signature for a routine. They contain no rows or definitions. The agent
  can inspect the objects through its usual tools. Attaching an object
  leaves the chat’s database permissions unchanged.
- The table icon (**Attach columns**) shares column names and types for one message on a
  visible connection when schema access is allowed. The agent can retain
  these names and types in its conversation context. Try “Plot revenue by
  month as a line chart.” Keep the attached result selected until the reply
  arrives. The app renders a valid chart proposal using local rows. **Edit
  in Chart** lets you change it and save a snapshot.
- Ask for a dashboard to combine several cards. Review the proposed
  [JSON or Luau layout](visualizations.md) before choosing **Open dashboard**.
  New Luau dashboards wait for your click, even with **Auto-approve**.
  With database tools enabled, `render_dashboard` checks Luau syntax or
  validates and opens JSON under the **Open tabs** policy. The agent can
  reuse the last 12 eligible results within the same chat.
- Enable [Live editing](visualizations.md#edit-an-open-dashboard-with-an-agent)
  once in a dashboard tab to let connected agents inspect it and apply
  changes, including revised Luau, without a prompt per edit. Share only
  snapshots whose rows the agents can read. Use **Undo** or **Redo** in
  the tab. Save explicitly to keep the changes.
- In native Codex and Claude Code chats with database tools enabled,
  **Auto-approve** sends DBDelve tool calls straight to your **AI Features**
  policy. DBDelve still asks about calls set to **Ask**, refuses calls set
  to **Deny** and checks the connection mode and SQL restrictions. To review
  every call in the panel first, open **Auto-approve** and choose
  **Ask each time**. You can change this between messages.
- Replies support headings, lists, tables and inline code. Choose **Copy SQL**
  or **Copy code** on a finished example to copy just the snippet. **Copy
  response** keeps the original Markdown. Copying never runs a query or
  changes the editor. To interrupt the agent, use **Stop** where the Send
  button was.
- Review external ACP permission requests in the panel. These remain
  manual. Hiding the panel keeps the conversation running.
  The agent icon highlights when an adapter permission needs your attention.
  Use **Show earlier messages** and **Show newer messages** to page through
  longer chats.
  **Stop agent** ends the session. **New chat** starts a separate conversation
  and lets you switch agents. Each chat with database tools gets a fresh session ID.
  Switching agents keeps your unsent draft. A new chat, switching agents or
  restoring a question clears attached columns and turns database tools off.

### Find or continue a chat

Open **Chat history** (the clock in the Agent panel) to search titles,
questions and replies. A conversation takes its title from the first
completed question. Press Enter to open the first match or Escape to go
back. You can rename a chat, export a Markdown copy or delete it. **Delete
all chats** is available when the search field is empty.

By default, **This window only** keeps completed exchanges in memory.
Closing the window, disconnecting agents or disabling AI clears this
temporary history. Hiding the panel preserves it. To keep conversations
between launches, choose **Keep chats** and confirm **7 days**, **30 days**,
**90 days** or **Until deleted**. This also saves the current window’s
existing chats. Expiration runs when history opens or is used, based on
the last completed reply. Switching back to **This window only** deletes
saved chats after confirmation.

DBDelve stores the questions you typed, agent names and completed reply
text in a local, unencrypted SQLite file. These messages and exported
Markdown can include sensitive database values. Attached columns, tool
events and result snapshots are excluded unless quoted in the text.
Deleting a conversation leaves exported copies and the provider’s own
records alone.

Selecting the active chat returns to its live session with the current
permissions. Switching to another saved chat or reopening one after a
restart preserves your current draft and starts with database tools off.
Choose an agent and approve any required billing again.
To send earlier messages with your next question, check **Include last
…**. DBDelve includes only the most recent complete exchanges that fit
in 64 KiB. Leave it unchecked to send just your new question and any
attachments you choose. Opening a chat sends no messages or SQL.

### If a conversation stops

- **Agent missing or blocked.** Check that the [provider command](#provider-commands)
  names a file you can run. Shell aliases only work in your shell. After
  installing the CLI, choose **Check again** or restart DBDelve.
- **Sign-in or session setup failed.** Check the agent’s account from the
  terminal. Try a new chat with **No database** to isolate MCP
  configuration issues.
- **No response.** Startup has a one-minute limit. During a turn, DBDelve
  allows five minutes to send each message or receive the next complete ACP
  message. Time spent reviewing a permission does not count. Each complete
  message starts a fresh interval. An answer can contain up to 128 KiB of
  text and 128 tool calls.
- **Restore question** starts a new conversation with your last question
  in the composer. Clear any existing draft first. Review the question,
  choose a database and reattach columns if needed, then send it yourself.

## Connecting an agent

On macOS and Linux, an agent such as Claude Code, Codex or Antigravity reaches a
running DBDelve through `dbdelve mcp`, a small process the agent starts and
DBDelve answers over a socket only your user can open. It is registered once,
with one line:

1. In DBDelve, open Settings, **AI Features**, and turn on **AI Features** and
   **MCP server**.
2. Under **Connections agents can reach**, turn on each connection an agent
   may use, and confirm. No connection is visible until you do.
3. Under **What agents may do**, set each kind of call to **Auto**, **Ask** or
   **Deny**. Ask holds the call until you approve it in DBDelve.
4. Under **Connect an agent**, pick your agent and copy its line.
5. Paste the line into a terminal.
6. In the agent, check that `list_connections` names the connections you
   made visible before asking it to query them.

The command palette has the same steps: `Turn agent access on`, `Make <name>
visible to agents…` and `Copy Claude Code registration`.

The line is for the DBDelve that copied it. For the macOS app it is

```sh
claude mcp add --scope user dbdelve -- '/Applications/DBDelve.app/Contents/MacOS/DBDelve' mcp
```

For a Linux package it is the same line with the installed `dbdelve` path in
place of the app's, `~/.local/bin/dbdelve` expanded for the tarball's
`install.sh`. For an AppImage the path is the `.AppImage` file itself, wherever
you keep it. The dev build registers as `dbdelve-dev` and carries
`-e DBDELVE_VARIANT=dev`, so it can sit beside the release one:

```sh
claude mcp add --scope user dbdelve-dev -e DBDELVE_VARIANT=dev -- '/path/to/DBDelve Dev.app/Contents/MacOS/DBDelve Dev' mcp
```

The path has to be absolute and the scope `user`, so that every project sees
the server. Copying a registration line only puts it on the clipboard.
The in-app conversation panel runs its own agent session separately.

Claude Code sees only the connections you show to agents, and on each it has
these tools:

| Tool | What it answers |
| --- | --- |
| `list_connections` | The connections shown to agents: name, engine, access level, current database, and whether it's in front |
| `list_databases` | The databases on a connection's server |
| `list_schemas` | A connection's schemas |
| `list_tables` | A schema's tables and views, with row estimates and sizes, and its functions and procedures |
| `search_schema` | Schemas, tables, views and routines whose names match a query |
| `describe_table` | One or several tables' columns and comments, keys, indexes, the foreign keys pointing at them, and on request their `CREATE` statements |
| `describe_routine` | A function's or procedure's definition |
| `execute_sql` | One statement: a read runs at once; a write the connection's access level allows waits for your approval in DBDelve, with the agent's reason beside it; anything refused (such as `DROP`, `TRUNCATE` or `DELETE`) never runs, approval or not |
| `explain_query` | The plan of one statement |
| `list_tabs` | The tabs you have open on a connection, without their text |
| `read_query_tab` | The SQL in one of your query tabs, once you allow it |
| `open_query_tab` | A new query tab holding SQL for you to read and run |
| `open_table` | A table's rows, its structure, or its schema's diagram, in a new tab |
| `get_theme` | Active theme, appearance and selected light and dark themes |
| `render_dashboard` | A new dashboard tab from this client's recent `execute_sql` results with `preview: true` |
| `list_dashboards` | Tabs shared for live editing on the active connection |
| `inspect_dashboard` | A shared tab's layout, revision, columns, filters, values and card status |
| `update_dashboard` | An in-place edit using the latest revision, optionally appending query results |

See [external dashboard tools](visualizations.md#use-an-external-mcp-client)
for session limits and approval behavior. Restart the MCP client after
updating DBDelve so the shim and the running app use the same protocol.

Reads run on a read-only connection of the agent's own, never on yours. A
statement that changes data, and that the gate admits, waits in DBDelve until
you approve or deny it; one the gate refuses is answered as refused and is
never shown for approval. The approval names the agent, the connection and
its database, and for an `UPDATE` how many rows it matches now.

To see what agents have done, click the MCP mark in the titlebar and choose
**Activity log**. To stop every agent at once, choose **Disconnect agents**
there.

With agent access off, or DBDelve closed, every tool answers that DBDelve is
not running or its agent access is off.

### Build a dashboard from local files

Give an agent the paths and say what you want, for example “Build a revenue
dashboard from ~/exports/2025 and ~/data/shop.duckdb”. This works in DBDelve's
chat and in any MCP client connected to DBDelve (Claude Code, Cursor and
others). You don't need to open the files or create a connection first.

The agent calls `open_files` with the paths. A path can be a file, a folder
(the data files directly in it) or a pattern such as `~/sales/**/*.parquet`,
up to 200 files at a time. DBDelve resolves them and lists every file in one
approval. Choose **Share files** and the agent gets each table with its
columns, all on one read-only connection called **Chat files**, so it can join
across files and open the dashboard without asking again. A dashboard written
as a Luau script still asks first. A folder's `.txt` files are left out;
name those you want. You can also paste paths into DBDelve's chat yourself. A
folder there is attached if it directly holds a CSV, Parquet, spreadsheet or
DuckDB file.

- CSV, TSV, text, JSON, Parquet and spreadsheet files work, and so do DuckDB
  databases (`.duckdb`, `.ddb` or `.db`). Each table in a database becomes a
  table the agent can query. A database another program has open for writing
  can't be read until that program closes it. Add a SQLite database as its own
  connection instead.
- Approved files stay shared after a restart. DBDelve follows the path, not
  the contents: when a nightly export replaces a file, the next query reads
  the new version. Anything that can write to that path therefore decides
  what agents read there. Remove a file under **AI Features → Connections
  agents can reach**.
- If a file is missing or damaged, the others keep working and the agent is
  told which one failed. A missing file comes back once it is at its path
  again, without a new approval.
- DBDelve reads a file only when a query names it. Very large CSV or JSON
  files can hit the 30-second limit. Convert them to Parquet or a DuckDB
  database.
- **Refresh** on the dashboard reads the files again, so tonight's export
  updates yesterday's dashboard. Choose **Save with refresh** to keep that
  after you close it. It works while the files are shared.
- To make follow-up questions faster, DBDelve keeps the rows it just read in
  memory for up to two minutes, for up to 256 MB of files. If a file changes,
  the next query reads it again.

### Share files you already have open

Open a CSV, TSV, text, JSON, Parquet or spreadsheet file from the command
palette or drop it on the window. In **AI Features → Connections agents can
reach**, add **Files** (or the in-memory DuckDB connection DBDelve used).
Review the open files and choose **Make visible**. If the connection was
already visible, use **Share open files…** there. This grants access to the
listed files for agents with access to that connection. Close any private
file tabs before confirming. Later opens stay private until you share again.

Choose the connection in a new chat. Standalone MCP clients use their own
access. The picker disables an unavailable shared connection and
`list_connections` gives the reason. Ask the agent to list tables in
`main`, then use the returned names in ordinary SELECTs or joins. Each
name starts with `file_` and includes a suffix that distinguishes files
with the same name. The agent can build a dashboard from a query preview.
**Refresh** on the dashboard reads the files again.

- Each call reads a fresh copy of the shared files. In-memory tables, views,
  attached databases and query buffers stay private. The normal policies
  still apply. Agent SQL cannot read paths or URLs or write to DuckDB.
- If a file changes, the next read uses the new contents. If it is missing or
  its path now leads elsewhere, only queries on that file fail. Reopening the
  same path gives the same name.
- DBDelve reconnects files on startup. If a drive is temporarily unavailable,
  it tries again on a later launch. Reconnecting preserves your SQL and
  displayed rows without running any queries.
- If several tabs still need verification, choose **Reconnect all…** on a
  disconnected tab or under the Files connection in **AI Features**.
  Review the full paths and click **Reconnect** once. Missing or redirected
  paths stay disconnected. Use **Reconnect file…** to choose a replacement
  or locate an older file with no saved path. Wait for verification to
  finish before quitting.
- Reconnecting files does not give agents access. Choose **Share open files…**
  separately. Select **Keep sharing these files after restart** if you
  want DBDelve to restore access on the next launch. Otherwise
  new grants expire when you quit. Closing a shared tab removes its grant.
  Hiding the connection clears its grants. Already delivered rows and saved
  dashboard snapshots can still contain file data.

Agent integration is available on macOS and Linux.

## Updating

On macOS, Linux and Windows, **Update and restart** in the titlebar's update
menu (or "Update to dbdelve … and restart" in the command palette) does it in
one click. It downloads the release from GitHub, checks its signature against
the key built into the app, replaces the app and opens the new one. On macOS that is
described [above](#macos). Homebrew leaves a self-updating app to update
itself, so `brew upgrade` skips DBDelve unless you add `--greedy`.

On Linux it works for an install at `~/.local/bin/dbdelve`, which is what the
tarball's `install.sh` and the one-liner make, and for a running AppImage whose
folder you can write to. Installs from the AUR or another package manager, a
tarball run from where it was unpacked, a build run from the source tree, and
any dev or variant build don't update themselves; the titlebar links to
[the latest release][releases] instead, and your package manager is the way to
update.

On Windows it works for an install the installer made, and for the unzipped
portable build in a folder you can write to. An install for all users (in
Program Files) asks for administrator rights through the usual Windows prompt;
saying no leaves the update to try again. The portable build is updated in
its folder, which keeps the name of the version you first unzipped. Anything
you put in that folder yourself is left alone, except inside
`plugins\odbc`, which the release replaces whole. Connections and any plugins
you added in `%APPDATA%\dbdelve` are untouched either way. A dev or variant
build, or a `dbdelve.exe` anywhere else, links to [the latest
release][releases] instead: run the next installer over the old install, or
unzip the next zip.

There is no telemetry. The only requests DBDelve makes on its own are to
GitHub, to check for a newer release at startup and every six hours after,
which you can turn off in Settings, and to download the release you asked to
update to.

[releases]: https://github.com/ShayanAbbas1/dbdelve/releases/latest
[all-releases]: https://github.com/ShayanAbbas1/dbdelve/releases
[Inno Setup]: https://jrsoftware.org/isinfo.php
