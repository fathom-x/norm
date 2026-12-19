# CLAUDE.md — Norman

Norman is a fork of [opencode](https://opencode.ai)
(`anomalyco/opencode`, formerly `sst/opencode`) specialized for the
Overpay owallet-marketplace stack: it is to ship preconfigured to spin
up owallet and connect to Overpay's servers by default.

## Repo layout

- **Repo root** — the opencode fork (TypeScript/bun monorepo; see
  `AGENTS.md` for upstream's own conventions, which still apply to this
  code). Upstream's default branch is `dev`; Norman's is `main`.
- **`owallet/`** — the Rust wallet workspace (MCP server, dashboard,
  OAuth AS, `/v1` OpenAI-compatible provider). Forked from
  `fathom-x/overpay`'s `owallet-rs/`. Its own `owallet/CLAUDE.md` is
  the operational guide; cd into `owallet/` for all cargo commands.

## The Norman layer

The fork's own behavior lives in `packages/opencode/src/norm/norm.ts`
plus a handful of surgical hook-ins, kept deliberately tiny so opencode
syncs stay cheap:

- `src/config/config.ts` seeds `Norm.defaults()` — the `overpay`
  provider (owallet's `/v1` OpenAI-compatible endpoint via
  `@ai-sdk/openai-compatible`) and the `owallet` remote MCP server —
  at the *lowest* config precedence; any user/project config wins.
- `src/plugin/norm.ts` (registered in `internalPlugins()`) runs
  `Norm.bootstrap()` before providers load: auto-starts `owallet
  serve` and mints a provider key into opencode's auth store via
  `owallet provider-key create --json`, when it can do so
  non-interactively (binary on PATH, wallet DB exists,
  `OWALLET_PASSWORD` set). It also registers the manual
  paste-an-`owk_`-key auth method for `opencode auth login`, and its
  `config` hook merges the marketplace's live model list
  (`Norm.marketplaceModels()`, `GET /v1/models` with the stored key)
  into the overpay provider so the picker offers more than `default`.
  Where owallet reports them (each `/v1/models` entry's `pricing`,
  `context_length`, `active`), `Norm.modelConfig` turns them into the
  model's `cost` and `limit` — without a context limit opencode never
  auto-compacts — and retired models are left out.
- **What models cost** (`packages/core/src/norm-pricing.ts`): parsing,
  list-price estimates (per-turn minimum charge, cache reads,
  long-context tiers) and owallet's refusal floor for the per-message
  limit. List prices are the priciest provider the seller admits (what
  owallet authorizes against); `typical` (the cheapest provider's) drives
  the "next ≈" estimates, and the picker shows both when they differ
  ("$0.18/$1.44 per M, up to $0.54/$4.32"). The TUI's owallet plugin
  reads `/v1/models` into it; the model picker
  (`tui/src/component/norm-model-price.ts`, two calls in
  `dialog-model.tsx`) shows those prices, or in a conversation "next ≈ $X"
  / "over your $1 limit" per model and a toast on a mid-conversation
  switch; the sidebar shows the next step's estimate.
- **Housekeeping calls** — titles, compaction, summaries:
  - Models: `/compaction-model` and `/title-model`
    (`packages/core/src/norm-agent-models.ts`), stored in Norman's data dir
    and applied by the Norman plugin's `config` hook as `agent.<name>.model`
    (`Norm.applyAgentModels`). Compaction defaults to the conversation's
    own model; titles to the marketplace's cheapest
    (`NormPricing.cheapestForTitles`). The user's own config wins, a model
    the marketplace no longer lists is skipped, and the TUI reloads
    instances after a change so the hook re-runs. The same hook sets
    Norman's title prompt (`Norm.TITLE_PROMPT`).
  - `chat.headers` sends `x-owallet-tools: none` for these agents
    (`Norm.PLAIN_AGENTS`): a plain completion, without owallet's
    server-side tool roster.
  - Titles retry on each of the first `Norm.TITLE_ATTEMPTS` messages while
    the title is the default (`session/prompt.ts`, upstream titles once).
- **owallet errors in history**: owallet streams refusals/failures as reply
  text (`[owallet error] …`), which opencode stores as an ordinary
  assistant reply. `session/message-v2.ts` drops that text from what the
  model sees and puts `Norm.harnessNote` (a `<system-reminder>`) on the
  next user message instead — replayed as the model's own words, models
  disowned it or took it for something the user wrote.
- `src/session/system.ts` appends `Norm.systemPrompt()` to the system
  prompt for overpay-provider models — the inherited opencode prompts
  send capability questions to the opencode docs, but marketplace
  capabilities live in the tools owallet attaches server-side. It also
  tells the model its name: the addendum says "Your name is Norman … an
  opencode fork", and `Norm.renameAgent` swaps the name in the inherited
  prompts' opening "You are OpenCode" line, so upstream's prompt files
  stay untouched.
- **Real spend in the cost display** (three one-spot edits, all beside
  upstream's equivalent Copilot handling — keep them together when a
  sync moves that code). opencode estimates cost as tokens x a list
  price, but the overpay provider has no price list and the marketplace
  *knows* the settled charge, so owallet (>= 0.1.5) reports it as a
  `usage.charged_cents` extension and Norman spends that number instead:
  `src/session/llm.ts` turns on `includeRawChunks` for the provider (the
  AI SDK's standard usage mapping drops the field, so only raw chunks
  carry it), `src/session/llm/ai-sdk.ts` lifts it out of those chunks
  into `providerMetadata.overpay.chargedCents`, and
  `src/session/session.ts`'s `getUsage` prefers it over the token x price
  arithmetic. Without these the sidebar reads `$0.00 spent` for turns
  that spent real money.
  Purchases through the `owallet` MCP server (one-shot listing tools,
  `pay_order`, …) never touch `/v1`, so the Norman plugin covers them
  separately: `tool.execute.before` adds the conversation's remaining
  `/budget` to the tools/call `_meta` as `owallet/spend_limit_usd`
  (beside the `overpay.com/session-id` that `src/session/tools.ts` seeds
  it with), and `tool.execute.after` lifts owallet's
  `_meta["owallet/spent_cents"]` into `metadata.overpay.chargedCents`,
  which `src/session/processor.ts` adds to the turn's cost — on both the
  message (what the sidebar and `/budget` sum) and the step's
  `step-finish` part (what the session total in the footer sums).

- **Compact session layout** (TUI): the session column has no side or
  bottom padding; the input is a plain "> " in the agent's color (no
  shaded panel, padding row or half-block edge); "agent · model ·
  provider" moved from its own row in the input panel into the hints row
  below it (replacing the cwd); user messages are one row; and the sidebar shows
  the working directory (with branch) under the title instead of the
  session id. The home route is laid out as an empty session (no logo,
  tips or home footer; the sidebar shows "New session"), and the cursor
  defaults to a steady block in the muted text color
  (`tui/src/config/index.tsx`), hidden while the new-chat placeholder
  shows. The model picker is the large dialog with a taller list
  (`DialogSelect`'s `tall`), keeps prices in search results, and has no
  "Connect provider" (ctrl+a) action (`component/dialog-model.tsx`);
  in a conversation → toggles its prices between the next message and
  the list price, hinted beside "esc" (`DialogSelect`'s `hint`).
  "Build · model" starts in the column typed text does; while working a
  one-character braille spinner sits two columns left of it (upstream: a
  block sweep that pushed it right). → on an empty prompt toggles the
  sidebar (session route and home). The hints row shows "$spent / $core" — the
  conversation's spend over the wallet's core credits — from one
  `/v1/status` poller the owallet plugin runs for the whole app
  (`component/norm-balance.ts`), re-read when a turn ends. ctrl+c on an empty
  prompt exits only on a second press within 2 s ("ctrl+c again to exit"
  in the hints row; `component/norm-exit.ts`, bound in `app.tsx`, and
  dropped from `app_exit`'s defaults in `config/keybind.ts`).
  Queued messages (sent while a reply is in progress) get "press esc to
  send immediately" once under them, and the hints row says "esc send
  now": one esc, text in the prompt or not, calls Norman's
  `POST /session/:id/send_queued` (`server/routes/instance/httpapi`
  groups + handlers `session.ts`), which cancels the reply and runs the
  loop again so it answers every queued message. The generated SDK has no
  method for it; `tui/src/util/norm-queue.ts` posts through the SDK's
  underlying client.
  Edits: `routes/home.tsx`, `tui/src/component/prompt/index.tsx` (`Meta`),
  `routes/session/index.tsx`, `routes/session/sidebar.tsx`,
  `feature-plugins/sidebar/footer.tsx` — expect conflicts there on syncs.

- **Project tools load with upstream's plugin package** (`Norm.PLUGIN_VERSION`,
  used in `src/config/config.ts` and `src/config/tui.ts`): every `.norman/`
  dir gets `@opencode-ai/plugin` installed so its tools can import it.
  Upstream asks npm for its own release version; Norman's 0.1.x versions were
  never published, so the install failed, the project's tools failed to
  import, and every prompt answered "Unexpected server error" (in this repo
  too: `.norman/tool/` imports the package). The constant is the version of
  `packages/plugin` (`test/norm/norm.test.ts` keeps them equal; bump it on
  each opencode sync). And `src/tool/registry.ts` now skips a project tool
  that fails to load, with a warning in the log, instead of failing the turn.

- **apply_patch for every model** (`src/tool/registry.ts`): upstream
  offers the diff-editing `apply_patch` tool only to GPT models (instead
  of edit/write); Norman offers it to all of them, with edit/write kept
  beside it except on GPT. Test in `test/tool/registry.test.ts`.

- **owallet errors stay short** (`Norm.compactOwalletError`, called on
  text deltas in `src/session/processor.ts` and in `Norm.harnessNote`):
  owallet streams an upstream failure as reply text with the response
  body attached, and a firewall in front of Overpay answers with a whole
  web page (a 403 put 221 KB of HTML into a chat, then into every later
  request). An HTML body becomes one sentence naming the status and the
  page's heading; any other error is cut at 2,000 characters.
  
- **owallet is restarted when it stops under a running Norman**
  (`src/norm/revive.ts`, hooked in as the overpay provider's `fetch` in
  `src/provider/provider.ts`). `owallet serve` is one detached process
  shared by every window on a wallet and was only ever started at launch,
  so killing it left each request to fail with the AI SDK's "Cannot
  connect to API" after five blind retries. Now a request that cannot
  connect while owallet is down calls `Norm.startServer` (the launch
  path, under a file lock so several windows start one serve between
  them) and is sent again; the plugin's `onRevive` listener shows a toast
  and reconnects the owallet MCP server. When it cannot be restarted the
  request fails at once with an `OwalletDownError` whose message says why
  and what to do, worded so the session retry does not pick it up.
- **Orders know their conversation** (`Norm.orderSessionID`,
  `Norm.mcpCallMeta`). owallet files each order under the conversation
  that placed it and `get_wallet_orders` lists that conversation's by
  default, so "what has this conversation cost" is one tool call. Norman
  names the conversation two ways, always as the *root* session so a
  subagent's spend rolls up as it does for `/budget`: the
  `x-order-session-id` header on chat requests (`src/plugin/norm.ts`;
  `x-session-id` stays the turn's own id for provider routing), and
  `_meta["overpay.com/session-id"]` on every owallet MCP tool call
  (`McpCatalog.convertTool`'s `meta` argument, passed from
  `src/session/tools.ts`), because the MCP connection is shared by every
  conversation. owallet stores an HMAC of the id, never the id.
- **Dollar signs are money, not math** (`packages/tui/src/util/norm-markdown.ts`):
  the TUI's inline markdown grammar reads everything between two `$` as
  LaTeX and parses nothing inside, so a line naming two prices lost its
  bold. The terminal cannot typeset math, so assistant text is rendered
  with every `$` outside code escaped (`plainDollars`), and an extra
  highlight rule (`norm-dollar.scm`, added to opentui's built-in
  `markdown_inline` parser via `inlineParser`) shows `\$` as `$`. Only
  while concealment is on; stored text is never changed.

- **Starting, replacing and checking owallet serve** (`Norm.startServer`):
  every start goes through `Norm.startServerLocked`, a file lock per
  Overpay host shared by launch (`bootstrap`) and revive, so windows opened
  together start one serve between them. A running serve older than the
  binary on disk (or older than the binary's last write) is replaced only
  if Norman started it (`Norm.startedByNorman`: the command line is Norman's
  binary, or the bundled copy, with `serve --port <port>` and only Norman's
  optional flags). One started by hand is left alone with a notice.
  `Norm.MIN_OWALLET_VERSION` (0.1.11: the first owallet that enforces
  /budget's limits, reports MCP spend and files orders by conversation) is
  checked against the running serve after launch (`checkOwalletVersion`);
  older still chats, so it is a warning that says how to update. Both
  findings are launch notices: the Norman plugin shows them as toasts at
  the first chat request (the TUI owns the terminal during the bootstrap),
  `norman run` prints them to stderr, `norman debug norman` lists them.
  Raise the minimum when Norman starts relying on a newer owallet.

- `src/norm/wake.ts` (`SessionWake`) is how anything outside a turn gets
  the model's attention: `deliver` persists a hidden user
  message and guarantees a turn sees it, `whenIdle` does so after a delay
  once the session is idle. It exists because a bare `SessionPrompt.prompt`
  from the background can be dropped: a message that lands while a run is
  finishing joins that run and is never read. `SessionPrompt` hands it its
  `prompt`/`loop` at layer build (`wake.attach`) and calls `wake.interrupt`
  on cancel so a cancelled run is not started again; the abort route
  (`handlers/session.ts`) also calls `wake.clear`, so Esc drops pending
  timers while `send_queued` (which cancels too) keeps them. In-memory and
  per instance: timers die with the process or a config reload. The scheduling and
  background tools (ScheduleWakeup, Monitor, cron) build on it.

- **The chat history shows only what the human typed.** Everything the
  wake layer delivers (wakeup and cron prompts, monitor events,
  background-command exits) is `synthetic` text, which the session view
  skips, so none of it appears in the transcript, least of all as
  something the user submitted; the user sees the model's reply and the
  hints row's `wake 4m · 2 bg`. Such messages also do not count as
  queued user messages (`tui/src/util/norm-notification.ts`,
  `norm-queue.ts`), so esc still interrupts while one waits.

- **Claude Code's scheduling tools, under Claude Code's names**
  (`src/norm/tools.ts`, `src/norm/tool/`): models are post-trained on
  their vendor's tool schemas, and only Claude Code has these tools, so
  ids, parameter names and descriptions are copied from it rather than
  invented (PascalCase ids included). So far: `ScheduleWakeup`
  (`delaySeconds` clamped to 60-3600, `prompt`, `reason`, `noop`, `stop`;
  one pending wakeup per session, fired through `SessionWake.whenIdle`
  as a hidden user message plus a note saying it was not typed)
  and the `/loop` command that paces itself with it
  (`command/index.ts`, template `src/norm/loop.txt`). Hook-ins:
  `tool/registry.ts` appends `NormTools.infos` to the built-in list, and
  `tool/task.ts` denies `NormTools.primaryOnly()` in subagent sessions
  (a subagent that schedules a wakeup and ends its turn hands its parent
  nothing). `NORMAN_DISABLE_WAKE=1` (`SessionWake.disabled()`) leaves the tools and `/loop` out; unset
  they follow `NORMAN_DISABLE`; `=0` keeps them regardless (the test
  preload sets `NORMAN_DISABLE=1`, so their tests opt back in this way).
  A loop survives one forgotten reschedule, as in Claude Code:
  `SessionWake` knows a loop is running (`loopStart`, called by
  `SessionPrompt.command` for `/loop` and by every ScheduleWakeup), and
  `SessionPrompt.loop` calls `wake.settled` after each run; a run that
  ends with a loop active and no wakeup pending gets one fallback wakeup
  20 minutes later. If that iteration does not reschedule either, the
  loop is over. `stop: true` and esc end the loop outright.
  Tests: `test/norm/schedule-wakeup.test.ts`.

- **Monitor and TaskStop** (`src/norm/tool/monitor.ts`, `task-stop.ts`,
  engine in `src/norm/background.ts`, `BackgroundTask`): `Monitor` runs a
  shell command outside any turn; stdout lines (batched over 200 ms)
  reach the session as `<task-notification>` messages through
  `SessionWake.deliver`, stderr only reaches the output file (in the
  tool-output dir, so the read tool can open it). It ends with one
  notice on exit (exit code), at `timeout_ms` (default 5 min, max 30),
  or when it floods (more than 30 notifications a minute). Monitor does
  not spawn anything itself: it calls the shell tool with a `normDetach`
  handler in the tool context, so `tool/shell.ts` does its usual
  permission ask (`bash` rules), cwd and env resolution and then hands
  the prepared command over instead of running it (the one hook-in
  there). Tasks are `BackgroundJob`s filed under
  `metadata.ownerSessionId`, deliberately not `sessionId`: Esc cancels
  jobs filed under `sessionId`, and a monitor must survive Esc. They die
  on `TaskStop`, session delete (`session/session.ts` matcher), and
  instance dispose (so also a TUI config reload). Claude Code's
  WebSocket source (`ws`) is not implemented. Tests: `test/norm/monitor.test.ts`,
  `packages/tui/test/util/norm-notification.test.ts`.

- **Background commands** (`run_in_background` on the bash tool, as in
  Claude Code): the call returns at once with a task id and an output
  file; the command runs outside the turn (`BackgroundTask.shell`, same
  ownership and lifetime rules as a monitor) and the session gets one
  `<task-notification>` when it exits. `tool/shell.ts` always accepts the
  parameter in its schema but shows it to the model (and appends
  `BackgroundTask.SHELL_NOTE` to the description) only when it works:
  when the `BackgroundTask` service is in the layer and the wake tools
  are on. Otherwise it passes upstream's JSON schema, as `task.ts` does
  for `background`, so upstream's parameter snapshot is untouched and a
  stray `run_in_background` just runs in the foreground. Refused in
  subagent sessions (the notification would start a turn nobody reads).
  `timeout`, when given, kills the command with a notice; without it the
  command runs until it exits or is stopped. Tests:
  `test/norm/background-shell.test.ts`.

- **Cron tools** (`CronCreate` / `CronList` / `CronDelete`,
  `src/norm/tool/cron.ts`; scheduler `src/norm/cron.ts` (`SessionCron`),
  expression parser `src/norm/cron-expr.ts`): standard 5-field cron in
  local time, recurring (default) or one-shot. Each job is a fiber that
  sleeps to its next match and then hands the prompt to
  `SessionWake.whenIdle` under the key `cron:<id>`, which is what makes a
  fire wait for idle and several missed fires collapse into one. As in
  Claude Code: in memory only (gone on exit or config reload), at most
  50 per session, recurring jobs fire a last time at their first match
  past 7 days, and a fixed per-job jitter spreads fires (recurring: up
  to 10% of the period late, max 15 min; one-shots on :00/:30: up to
  90 s early). Jobs are not wake timers, so stopping the session (esc)
  drops at most a fire that was waiting for idle, not the job, and a
  cron job alone does not keep `norman run` open. A job whose session was
  deleted removes itself at its next fire. Tests:
  `test/norm/cron.test.ts`, `test/norm/cron-expr.test.ts`.

- **Pending work** (`GET /session/:id/pending`, Norman's own route beside
  `send_queued`: `{wakeups, tasks}`). Two readers. `norman run`
  (`src/norm/run-wait.ts`, hooked into `cli/cmd/run.ts`'s event loop)
  no longer exits at the first idle while a wakeup, monitor or
  background command is pending: it prints "Waiting for ..." (a
  `waiting` event with `--format json`) and goes on until a turn ends
  with nothing left; `--no-wait` restores exit-at-idle. Work that ends
  without a turn is caught on the server's 10 s heartbeats (two quiet
  ones in a row). It waits only for work that is certain to end:
  wakeups, monitors, and background commands started with a `timeout`
  (tasks carry a `deadline`; over HTTP a missing one is `null`). A
  background command with no timeout may be a server that never exits,
  so `norman run` does not wait for it and says so ("Not waiting for ...",
  a `not_waiting` event in JSON); without `--attach` it is stopped as
  the process exits. The TUI's
  prompt hints row shows "wake 4m · 2 bg" (`tui/src/util/norm-pending.ts`,
  re-read on status changes and every 15 s); idle with a wakeup
  scheduled, esc cancels it through the abort route (upstream's esc does
  nothing in an idle session). Tests: `test/norm/run-wait.test.ts`,
  `packages/tui/test/util/norm-notification.test.ts`.

Env knobs: `NORMAN_DISABLE=1` (turn the layer off), `OVERPAY_URL` (the
Overpay Norman uses, default `https://overpay.com`; replaces the
`--staging`/`--dev` flags), `NORMAN_OWALLET_URL` (explicit owallet URL, wins
over the derived one — ignored under `NORMAN_HOME`), `NORMAN_DEBUG=1`
(bootstrap diagnostics on stderr), `NORMAN_HOME` (sandbox root, below),
`NORMAN_OWALLET_IDLE_TIMEOUT` (how long a serve Norman starts may sit unused
before it exits and locks the wallet; off by default, `30m` or `2h` turns
it on), `NORMAN_KEYCHAIN=0` (never use the OS keychain for the wallet
password).

**No wallet password, no auto-lock** (management, 2026-12-18: the wallet
only spends credits for now, and an unattended `/loop` must never stall
because the wallet locked). A new wallet is set up under a random password
Norman generates and keeps in the OS keychain (`src/norm/keychain.ts`,
`WalletKeychain`, over `Bun.secrets`: macOS Keychain, Secret Service,
Windows Credential Manager; service `norman-owallet`, one entry per wallet
DB path), written before `owallet init`. Only where there is no keychain (a
Linux box without libsecret/D-Bus, a `NORMAN_HOME` sandbox,
`NORMAN_KEYCHAIN=0`) does it go into a file beside the database
(`Norm.walletPasswordFile()`, `<owallet dir>/norman-password`, mode 0600);
a file an older Norman left is moved into the keychain on first read where
one works. Every launch, TTY or not, reads it into `OWALLET_PASSWORD`
(`Norm.applyAutoSetupPassword`). An exported `OWALLET_PASSWORD` wins. A
wallet whose owner chose a password (`Norm.ensureServePassword`) is asked
at a TTY only when the launch needs it (no running serve, or no provider
key yet; a running serve stays unlocked for every window) and the password
is **never written to a file**: it may be one they use elsewhere. Where a
keychain works they are asked "Remember it in the macOS Keychain? [Y/n]";
otherwise it is used for that launch only and asked again the next time
owallet has to be started. The legacy `"norm"` default of norm#18 wallets
still applies. Random rather than
a fixed word so a copy of the database alone doesn't open. The same password
logs into the wallet dashboard, though nobody needs to type it there:
every serve Norman starts gets `--loopback-login` (owallet from
fathom-x/overpay#1317; only to a binary whose `serve --help` lists it,
`Norm.serveTakesLoopbackLogin`), which signs a browser on this machine
straight in; `NORMAN_OWALLET_LOOPBACK_LOGIN=0` leaves it off. The serve's idle lock (issue 25,
`Norm.idleTimeout()`, `--idle-timeout`) is off unless
`NORMAN_OWALLET_IDLE_TIMEOUT` is set, and then goes only to a binary whose
`serve --help` lists the flag (`Norm.serveTakesIdleTimeout`). Tests:
`test/norm/norm.test.ts`.

**One Overpay URL, one port per host** (`packages/core/src/norm-owallet-url.ts`,
`NormOwalletUrl`, shared by `norm.ts` and the TUI's owallet widget so the
two cannot drift; a hand-kept copy in the widget once kept polling the
staging port after Norman moved to prod). Without `OVERPAY_URL`, Norman follows
what a flagless owallet reads (`OVERPAY_RAILS_URL_PROD`, then
`OVERPAY_RAILS_URL`), then overpay.com. overpay.com serves on 8765; any
other host on a port in 9800-10799 hashed from its host. Every owallet
child is flagless and gets the URL as `OVERPAY_RAILS_URL_PROD` (owallet's
prod config replaces the plain variable with that one at startup).
Before reusing a running serve, `Norm.startServer` checks the Overpay it
reports on `/health` (`overpay_url`, owallet from fathom-x/overpay#603):
an owallet for another Overpay, or something that isn't owallet, is never
reused. At launch (`bootstrap`, `relocate: true`) Norman moves the host to
the next free port and records it in `owallet-ports.json` in its data
dir; the plugin's `config` hook then repoints the seeded provider/MCP
URLs (`Norm.repointDefaults`), since config loads before the bootstrap. A
restart under a running Norman (revive) keeps its port and fails with
`wrong-overpay` instead. The old `NORMAN_OWALLET_ENV=staging|dev` still
maps to `OVERPAY_RAILS_URL_STAGING` / `OVERPAY_RAILS_URL_DEV` (or
localhost:3001) for now; staging without a URL refuses to start a serve
(`no-overpay-url`). Release builds of owallet no longer enable
`dev-envs`. Whether a Norman build honors any of this is a build flag:
`NORMAN_OVERPAY_URL=on|off` (default on) at `script/build.ts` becomes the
`NORMAN_OVERPAY_URL_ENABLED` define, decided per target
(`overpayUrlEnabled`, one value for every target for now; set in
`norman-release.yml`). Off pins the binary to overpay.com
(`NormOwalletUrl.switchingEnabled`), and owallet children are told
overpay.com outright. From source it is on; tests flip
`globalThis.NORMAN_OVERPAY_URL_ENABLED`. Tests: `packages/opencode/test/config/config.test.ts`
(`norm defaults` describe block) and `packages/opencode/test/norm/norm.test.ts`.

`NORMAN_HOME=/tmp/example` puts **everything Norman owns** under one
directory — `data/` (auth.json, the owallet-binary/setup markers, logs),
`config/`, `cache/`, `state/`, `tmp/`, `owallet/` (the wallet DB plus
owallet's own state and `*.owallet` config, exported to child processes
as `OWALLET_HOME`/`OWALLET_DB_PATH`/`OWALLET_CONFIG_DIR`), and `bin/`
(what the installer writes when the same variable is set). The
auto-started serve also gets its own port, derived from the root path
(8800-9799): defaulting to 8765 would make `ensureServer` reuse the
*real* wallet's running serve and silently undo the isolation. For the
same reason the sandbox is **absolute**: ambient `OWALLET_HOME` /
`OWALLET_DB_PATH` / `OWALLET_CONFIG_DIR` pointing outside the root and
any `NORMAN_OWALLET_URL` are refused with a stderr notice (a leftover
export from earlier experiments once pointed a "sandboxed" Norman at the
real wallet); unset `NORMAN_HOME` to use them. Inside a
sandbox the owallet binary is picked without prompting — the sandbox's
own `bin/owallet` if the installer put one there, else whatever is on
PATH — so pointing `NORMAN_HOME` at an empty directory gives fresh state
with the already-installed binary. It is the supported way to exercise a
fresh install (or anything else that would otherwise write to
`~/.owallet`) without touching the real wallet database; read at process
start, so export it before launching. `rm -rf` the directory to undo.
  
## Testing Norman as an agent

Don't hand manual testing back to the user: Norman is fully drivable without
the TUI. The `norm-test` skill (`.claude/skills/norm-test/SKILL.md`) has the
recipes; the short version:

- `scripts/norm-dev` runs this checkout's source in the current directory
  (`bun dev` cds into `packages/opencode`, which puts sessions in the wrong
  project). Always under your own absolute `NORMAN_HOME`, and never touch
  norm/owallet processes you didn't start (check `ps`/`ss -ltn` first).
- `norman run --format json "<msg>"` is one turn as JSONL; `-s <sessionID>`
  resumes, `--fork` branches. Permission prompts are auto-rejected without
  `--auto`. The question tool is denied unless `--ask`/`--answer` (Norman's
  addition to upstream's `run.ts`, marked `// norm:`; test in
  `test/cli/run/run-question.test.ts`): `--answer` scripts answers;
  `--ask` stops at a question with exit code 3, and on a `norman serve` you
  `--attach` to it stays pending for `-s <id> --answer <label>`.
- `norman debug norman` — the Norman layer's state as JSON (serve, key
  fingerprint, `/v1/status`, models); `--bootstrap` starts serve/mints first.
- `norman budget [sessionID] [--set <usd|off>] [--request-max <usd|off>]` —
  the TUI's `/budget` and sidebar spend figures (`src/cli/cmd/budget.ts`).
- `scripts/fake-owallet` (`packages/opencode/script/fake-owallet.ts`): a
  fake owallet on the sandbox's port. It has a scripted model and owallet's
  spend rules (`charged_cents`, budget-header refusals, daily budget), plus a
  request log. This is the default for testing norm-side changes: no wallet,
  no Overpay link, and no real money, which staging does spend. End-to-end
  test: `test/norm/fake-owallet.test.ts`.
- TUI-only checks: tmux on a private socket + `capture-pane -p`.
- Only real-owallet/Overpay testing needs a human, who links a wallet to
  Overpay through a browser login. Ask once for a linked agent sandbox and
  reuse its `NORMAN_HOME`.

- **Safer file writes and planning** (two one-spot edits):
  - `src/tool/write.ts` refuses to overwrite an existing file this session
    never read, or one modified on disk since the session last read or
    wrote it (`src/norm/write-guard.ts`, from the session's own tool
    history; write.txt always claimed this, upstream didn't enforce it).
    edit is unchanged: it must match the file's exact text anyway.
  - The plan agent (`src/agent/agent.ts`) asks before shell commands
    other than a read-only list (`PLAN_READONLY_COMMANDS`), and before
    any redirect — upstream denied only the edit tools, so `sed -i` /
    `echo >` still changed files while planning. User `permission`
    config still wins.

## Rebrand

The fork was called norm and is now **Norman** (issue 97). It installs
as **`norman`**, side-by-side-safe with a stock opencode: the binary is
`norman` (`packages/opencode/package.json` bin → `bin/norman`, yargs
`scriptName`), and the app identity in `packages/core/src/global.ts` is
`norman` (`NormMigrate.APP`), so all XDG state is Norman's own
(`~/.config/norman`, `~/.local/share/norman` incl. `auth.json`, cache,
state). Internal names stay as they were (`src/norm/`, the `Norm`
namespace, `norm-*` files, `scripts/norm-dev`, the `norm-test` skill) to
keep the diff small; only what a user types or reads changed.

**Upgrading from norm** (`packages/core/src/norm-migrate.ts`,
`NormMigrate`): at startup `global.ts` moves each `~/.*/norm` folder to
`~/.*/norman` when the new one doesn't exist yet, and leaves an
`upgraded-from-norm` marker in the data folder. Only with that marker,
`ConfigPaths` (`config/paths.ts` `migrate`) moves a project's `.opencode/`
to `.norman/` and `opencode.json(c)` to `norman.json(c)` the first time
Norman reads config there, so someone who never ran norm keeps their
`.opencode/` for opencode. A project that already has `.norman/` keeps
both folders and only `.norman/` is read. The home folder's `~/.opencode`
(a stock opencode install) is never touched. The installer moves
`~/.norm/bin/owallet` to `~/.norman/bin` and leaves `~/.norm/bin/norm` as
a link to `norman`, so `norm` keeps working.

**Environment names** (`packages/core/src/norm-env.ts`, `NormEnv`,
imported first by the CLI entry, `global.ts` and `flag/flag.ts`): every
`NORMAN_<X>` is copied to `OPENCODE_<X>` at startup (the `NORMAN_` name
wins), so upstream's code reads `OPENCODE_*` unchanged and a sync that
adds a variable gets a `NORMAN_` name for free; `OPENCODE_*` alone still
works. Norman's own variables (`NormEnv.OWN`: `NORMAN_HOME`,
`NORMAN_DISABLE`, ...) are not mirrored. The old `NORM_*` names still work
and lose to a `NORMAN_*` one.

There is no ASCII-art logo: the banner is "Norman <version>"
(`cli/ui.ts` `logo()`, also printed by `norman`/`norman tui` ahead of the
first-run wallet prompts in `cli/cmd/tui.ts`), the exit summary is just
the session lines (`tui/src/util/presentation.ts`); the terminal window title is
"Norman" / "Norman | <session title>" (`tui/src/app.tsx`).

The TUI's empty-chat screen is Norman's `Welcome`
(`tui/src/component/welcome.tsx`): the green `mascot` from
`tui/src/logo.ts` beside "Norman Code" and the version, then a short
how-to (`/budget`, `/loop`, Overpay micropayments) on terminals at least
30 rows tall. `routes/home.tsx` puts it at the top of the chat column in
the `home_logo` slot. Startup paints a `Splash`
(`tui/src/component/splash.tsx`) from `app.tsx`'s `run()` the moment the
renderer owns the terminal. It sits *outside* the theme/KV/plugin-gated
provider tree, which stays empty until those resolve and used to read as
a black screen, so it takes fixed per-mode colors instead of the theme.
Before the renderer starts, `cli/cmd/tui.ts` prints and then erases a
dim "Starting Norman…" line while the worker boots.

The primary agent the user picks with tab (Build/Plan) is labelled a
**mode** in the TUI — hints row, "Switch mode" / `/modes` (`/agents`
still works), "Select mode", the keybind descriptions and tips
(`tui/src/app.tsx`, `component/dialog-agent.tsx`,
`component/prompt/index.tsx`, `config/keybind.ts`,
`feature-plugins/home/tips-view.tsx`). Code, config keys (`agent`,
`.norman/agents/`), command names (`agent.cycle`), subagents and
`norman agent` keep upstream's "agent".

Deliberately *kept* from upstream for compatibility and cheap merges:
the `$schema` URL, internal `@opencode-ai/*` package names, and the
system-wide managed config (`opencode.json` in the managed config dir,
which an administrator sets up). Norman ships only through the `install`
script: `norman upgrade` recognises only installer locations and refuses
package-manager methods (probing for `opencode`/`opencode-ai` would find a
*stock opencode* install), and `bin/norman` resolves `norman-<platform>-<arch>`
packages should npm distribution ever be added.

## Installing

One-line install (root `install` script; downloads the platform binary
from this repo's GitHub releases into `~/.norman/bin` and adds it to
PATH):

```bash
curl -fsSL https://norman.codes/install | bash
```

`https://norman.codes/install` is a redirect (302) to the script on
GitHub, `https://raw.githubusercontent.com/fathom-x/norm/main/install`,
which keeps working and is what `norman upgrade` fetches, so an upgrade
never depends on the domain. Nothing is hosted at norman.codes: the
script is only ever the one in this repo. The repository is still
`fathom-x/norm` (renaming it is separate); when it is renamed, point the
redirect at the new repository (GitHub redirects raw URLs too, but not
forever). The installer falls back to the old `norm-<target>`
asset names for releases made before the rename.

The repository and its releases are public — no token needed. `GITHUB_TOKEN` /
`GH_TOKEN` are still honoured by `install` (they raise the GitHub API rate
limit).

Releases are produced by `.github/workflows/norman-release.yml` on bare
`v*` tags: one ubuntu runner cross-compiles every target via
`packages/opencode/script/build.ts` (artifacts `norman-<os>-<arch>[-baseline][-musl]`
containing a `norman` binary) and uploads them to the tag's GitHub
release. Three ways to cut one: `git tag v0.1.1 && git push origin
v0.1.1`; the workflow_dispatch button (version input); or — from a
remote session whose git proxy only allows branch pushes — `git push
origin main:release/v0.1.1`, where the run mints the tag itself (the
`release/*` branch can be deleted afterwards).

## Syncing with upstreams

Both halves track a live upstream; keep Norman's divergence surgical so
merges stay cheap.

- `scripts/sync-from-opencode.sh` — merge upstream's latest `vX.Y.Z`
  release tag into the repo root (ordinary merge; upstream's full
  history is in this repo). Releases, not tip of `dev`, on purpose:
  known-good snapshots. `OPENCODE_REF` overrides.
- `scripts/sync-from-overpay.sh` — merge newer `owallet-rs/` commits
  from `fathom-x/overpay` into `owallet/` (deterministic
  `git subtree split` + `-Xsubtree=owallet` merge; see script header).

Run the relevant test suite after every sync.

## CI / releases

- `.github/workflows/norman-ci.yml` — typecheck for the opencode half
  (push to main + PRs).
- `.github/workflows/owallet-ci.yml` — fmt/clippy/test + Docker build
  for `owallet/**`.
- `.github/workflows/norman-release.yml` / `owallet-release.yml` — see
  Installing above; bare `v*` tags are the fork's, `owallet-v*` are
  owallet's.
- Upstream opencode's workflows (hourly `beta`, publish/deploy, issue
  triage, Blacksmith-runner CI…) are deliberately **deleted** — they
  targeted upstream's infra/secrets/runners and queued or failed here.
  An opencode sync that re-adds or modifies them shows modify/delete
  conflicts: resolve by keeping them deleted (cherry-pick anything
  genuinely useful into a `norman-*` workflow instead).
