# AI chat

Use your installed agent to ask about SQL, inspect a shared schema or
[build a dashboard](visualizations.md#ask-an-agent). To connect an agent
outside DBDelve, see the [MCP server guide](mcp.md).

Enable **Settings → AI Features**. Open or hide the agent panel from the
titlebar or with **Cmd+I** on macOS and **Ctrl+I** elsewhere. To change
the shortcut, look for **Toggle Agent Panel** in Settings. Drag the left
edge of the panel to resize it. Choose an agent at the top of the panel.

Chats start with **No database**. Your agent handles sign-in and billing.
Prompts, attachments and tool results may reach its provider.

## Connect a database

On macOS or Linux, [enable database tools](mcp.md#enable-database-tools)
and choose a shared connection from **No database** before sending a
message. Type `@` to refer to a table or view. For a query result, use
**Attach columns** to share column names and types. This requires schema
access. Other tools you allow can also share rows.

With a result containing an order date, region and amount, try asking

> Build a dashboard showing monthly revenue and average order value.
> Let me filter both by region.

Review the proposed layout and choose **Open dashboard**. DBDelve renders
it locally from the fetched rows. See [dashboard proposals and live editing](visualizations.md#ask-an-agent)
for ways to refine it.

## Attach local files

With database tools enabled, use the paperclip or paste a path such as
`~/Downloads/sales.csv` in chat. For unusual names, put `/file` followed by
the path on its own line. You can use CSV, TSV, text, JSON, JSON Lines,
Parquet, Excel and ODS files. Delimited text and JSON may be compressed
with gzip or Zstandard.

Review the resolved paths. Choose **Share this session** for temporary
access or **Share & remember** to keep sharing those paths after a
restart. All connected agents can query the shared files read-only.
File names and rows may leave your device. Remove access in
**Settings → AI Features**.

You can also [share files you already have open](mcp.md#share-files-you-already-have-open)
or [let the agent request files](mcp.md#build-a-dashboard-from-local-files).

## Use an installed agent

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

## Provider commands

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

## Custom ACP provider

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

## Start a conversation

The conversation starts with your first message and continues across
turns. Your agent controls sign-in, model availability, usage limits and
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
  **AI Features** and [enable database tools](mcp.md#enable-database-tools).
  In-app chat needs no external registration.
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

## Find or continue a chat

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

## If a conversation stops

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
