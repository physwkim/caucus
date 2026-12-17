# Changelog

All notable changes to caucus are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/). caucus is pre-1.0 — the
CLI, MCP tool surface, and keybindings may still shift between minor
versions.

## [0.14.2] — 2026-12-17

A client that follows lane events can now tell which instructions a
reminder covers: `task_reminded` carries `upto`, the count its task had when
caucus decided to remind, so a follow-up that arrives meanwhile is no longer
mistaken for one the reminder already covered.

### Added

- **`task_reminded` says how many instructions it is for.** The lane event
  carries `upto`, the number of instructions its task had when the turn
  ended and caucus decided to remind; one that arrives while the reminder
  waits to be typed is not among them. Task changes come on another stream,
  so a client that counted the task's instructions with `GetTask` once the
  reminder reached it could count that later one too, and take a follow-up
  for something the reminder covered. Events recorded before this version
  have no `upto`.

## [0.14.1] — 2026-12-17

A client that types into a panel can now leave main out of it: `send_keys`
with `"watch": false` types without arming a watch, so a gate's `/clear` and
notices into its agent lanes no longer prompt main when the turns they open
end, and main is not nudged about those panels as stranded. A watch main
armed on the panel stays.

### Added

- **`send_keys` takes `watch`.** With `"watch": false` the text is typed
  without arming a watch, so nothing reaches main when the turn it opens
  ends; a watch the panel already has stays. This holds for a slash command
  such as `/clear` as well, whose submit names no send: caucus matches it to
  the send by the offset of its Enter. The default, `true`, arms a watch as
  before. A client that typed into a panel and then called `stop_watching`
  to keep main from being prompted can pass `"watch": false` instead.

## [0.14.0] — 2026-12-16

Panels hand each other work as A2A tasks. The main worker delegates with
`delegate` and hears each settled report once; any panel or outside client
does the same over the control socket, and the assignee reports with `caucus
task update`. A roles file can close the role set and restrict a role's tools
for real, and a client can name the control socket, follow every lane event,
and type only while a panel is in a given state. Claude's own hooks now count
a Claude panel's turns, so a claude running inside a panel no longer ends the
panel's turn, and the scroll wheel no longer reaches a panel. Run `caucus init
--install-hook` again on every machine, since a Claude panel now starts only
where the new hooks are installed (an ssh host installs them itself), and use
Claude Code 2.1.246 or later, whose hooks carry the `CLAUDE_PID` caucus
attributes them by. A 0.13 host daemon still running panels refuses this
build until it is stopped there.

### Added

- **A2A tasks — `delegate`, `task_reply`, `task_cancel`, `task_get` and
  `task_list`; the MCP surface is now twenty-one.** caucus types a `[task <id>
  from <sender>]` message into the assignee, which reports with `caucus task
  update <id> --state … --text …` (plus `--artifact` / `--artifact-file`),
  from a sub-host too; each settled status reaches the delegator once, by
  push, Stop hook or `collect_workers`. An instruction still unreported at the
  assignee's Stop is reminded once. Tasks are written to the session's
  `tasks/` directory, follow their panel through resume and `restart_panel`,
  and fail when it is killed or cannot be restored.
- **The control socket speaks A2A.** `SendMessage`, `GetTask`, `ListTasks`,
  `CancelTask`, `SubscribeToTask` and `GetAgentCard` (Agent2Agent v1.0 method
  names and JSON) let any panel or client delegate; a blocking `SendMessage`
  returns when the task settles, and `subscribe_events` carries task changes
  in the panel rows' sequence.
- **Closed role sets and tool limits in `roles.toml`.** `closed = [...]` makes
  those the only roles a spawn may name, with no inline `prompt` and no
  `agent_cli` or `model` override; `main` names the main panel's role;
  `tools`, `mcp_config` and `strict_mcp_config` pass claude's `--tools`,
  `--mcp-config` and `--strict-mcp-config`, so such a role does not spawn on
  codex; and `reports_via = "tool:<name>"` points a shell-less role's task
  contract at that tool and drops its note contract.
- **`caucus --roles-file <file>` and `caucus --sock <path>`.** The first reads
  one file in place of both `roles.toml` layers, the second binds the control
  socket where a client already looks for it; the session keeps both for
  `caucus resume`.
- **`subscribe_lane_events`** streams each lane event once it is written to
  the panel's manifest. Manifests and lane events name the panel's host, and
  the `subscribe_events` snapshot names the session.
- **`send_keys` takes `if_state` / `if_role`.** The text is written only while
  the panel meets them, checked at every write including a bracketed paste's
  Enter; otherwise the call fails `condition_failed` with nothing written.
- **`spawn_role` takes a `label`**, the caller's own name for the panel, kept
  across resume, `restart_panel` and a sub-host relaunch and shown in
  `list_panels`.
- **`caucus doctor` shows `claude --version`**, as information only.

### Changed

- **Claude's hooks count a Claude panel's turns.** caucus installs a
  `UserPromptSubmit` hook beside `Stop`, `PostCompact` and `SessionStart`, and
  ends every text it submits to a Claude panel with a `[caucus send <id>]`
  line. A turn opens at a prompt claude takes and ends at a Stop that reports
  every marked send taken, instead of following the `\r`s caucus wrote. A
  panel's mode is fixed at spawn: codex panels keep screen detection.
- **A hook signal counts only for its panel's own claude.** Claude panels
  start with `--session-id`, and a signal is attributed by the `CLAUDE_PID`
  Claude Code 2.1.246 and later gives its hooks, so a nested `claude -p` no
  longer settles its panel or moves its conversation. A panel whose claude
  sets no `CLAUDE_PID` is reported once and left untracked; when that is main,
  the status bar says to update claude.
- **The turn-signal script declares a version and always exits 0.** It posts
  through the caucus that started the panel (`CAUCUS_BIN`), falling back to
  `caucus` by name, so an older caucus on `PATH` can no longer block a prompt
  with exit 2. Any script of version 1 or later serves, so builds on one
  machine share it; one from 0.13 or earlier is refused until `caucus init
  --install-hook` replaces it.
- **Every input to a panel goes through one queue.** A send is written whole
  once nothing is owed before it, and waits while the user types into that
  panel; a slash command goes to a claude only with its Enter and only when
  it is idle; a line the user edits or takes becomes theirs, and a task whose
  first instruction the user took fails instead of being typed twice.
- **`broadcast` answers at once** with each panel's send as written, queued,
  refused or failed; a later failure reaches the panel that broadcast.
- **The scroll wheel belongs to caucus.** It no longer sends `PageUp` /
  `PageDown` to a panel, which could take a line caucus was typing; a notch up
  opens the scrollback pager, as tmux's wheel opens copy mode, and in the
  pager it pages.

### Fixed

- **A send holding `ESC[201~` can no longer type keys into a panel.** The
  sequence ended the bracketed paste and the rest of the text arrived as
  keystrokes; every ESC in a pasted body is now written as `␛`.
- **`caucus doctor`'s hook self-test passes on macOS and the BSDs.** An
  accepted socket inherits the listener's non-blocking mode there, so a hook
  that connected before it wrote was reported as silent.
- **`caucus doctor` no longer hangs on a command that leaves a process
  behind.** A process holding the command's output, such as ssh's connection
  master or a claude wrapper's child, kept the check waiting with no limit.
  A command is now answered 200 ms after it exits, and its process group is
  killed then or at the deadline, keeping what it wrote.

## [0.13.0] — 2026-11-24

The main worker can run sub-agent panels on other machines. Hosts listed in
`hosts.toml` are reached over ssh or a local socket, `list_hosts` reports
their load, and `spawn_role`'s `host` places a panel there; a remote panel is
watched, typed into and reported on as a local one is. A host's daemon owns
its panels and outlives the connection, and an ssh host needs nothing
installed but the agent CLIs. A Claude panel is no longer killed mid-exit, which
had made the next Claude Code launch drop to its classic renderer and lose
Page Up/Down. No hook reinstall is needed on machines already set up.

### Added

- **Sub-hosts — `list_hosts`, and `spawn_role`'s `host`; the MCP surface is
  now sixteen.** Hosts come from `~/.caucus/hosts.toml` and
  `<repo>/.caucus/hosts.toml`. An ssh host runs `caucus host bridge` in the
  remote login shell, which starts that user's host daemon (`caucus host
  serve`); a `socket` host is a daemon on this machine. After a dropped
  connection main reconnects, replays each panel's missed output (up to its
  last 8 MiB), and delivers the input and turn signals the drop lost once.
- **Worktree lanes on sub-hosts.** A lane starts as main's `HEAD` pushed to a
  branch of the host's own clone (`dir`), and the branch is fetched back into
  this repo after every turn, so review and merge happen here. A host whose
  checkout is this repo is refused at connect.
- **`caucus resume` brings sub-host panels back.** A panel its host still runs
  is adopted with its output replayed; any other restarts on its host,
  resuming its conversation on its lane's branch. A host panel the session
  record does not name is killed, and a daemon kills the panels of a session
  no main has reached for a week; their worktrees stay for a later resume.
- **An ssh host sets itself up.** Without a `caucus` key, main copies its own
  build to `~/.caucus/bin/caucus` there whenever that copy is missing or
  another build; the bridge installs the Claude Stop hook; the daemon puts
  its own caucus first on its panels' `PATH`; and an idle daemon of an older
  protocol exits so the next bridge starts the new build.
- **`caucus doctor` checks every sub-host** through that host's daemon, in the
  environment its panels inherit, including a live test of the host's hook.
  `caucus host doctor` checks an ssh host's login shell before any daemon
  runs there.

### Changed

- **The hook script leaves finding sockets to caucus.** It posted an unbound
  signal only when it saw `$TMPDIR/caucus-*.sock`, which a host daemon's
  socket under `~/.caucus/host/<hostname>/` never matches; it now posts
  whenever caucus is installed, falling back to `~/.caucus/bin/caucus`. The
  previous script still works for local panels.

### Fixed

- **Page Up/Down keep working in Claude panels.** Closing a panel turned
  `SIGHUP` into `SIGKILL` after 200 ms, but Claude Code needs about 0.6 s to
  exit, and a launch killed that early makes the next one start in the
  classic renderer, which has no Page Up/Down. An agent now gets up to 3 s to
  exit, so killing or restarting a Claude panel takes about 0.6 s, and
  quitting caucus waits for all panels' exits at once.
- **A resumed Claude panel keeps its conversation through another resume.**
  Its new manifest named no conversation until its first turn ended, so a
  session record written before then dropped the id and the next resume
  started the agent over.
- **`caucus doctor` no longer stalls on output larger than a pipe.** A hook
  test or a checked command that wrote more than a pipe holds blocked on the
  write and was reported only at its deadline, or not at all.

## [0.12.0] — 2026-11-04

caucus wakes the main worker less. Every main turn re-reads main's whole
conversation from the prompt cache, and in a 7-day session 43.5% of main's
API calls were caucus reporting a worker that was still running; a running
worker now reports only when its screen falls silent, and workers that
finish together arrive in one message. A turn whose completion signal is
lost ends about 1 s after the agent finishes instead of 20 s, codex panels
start and finish reliably, and `caucus ctl` drives a session from a shell.
The control socket's format changed, so restart running sessions after
upgrading; no hook reinstall is needed.

### Added

- **`CAUCUS_PROF=1` logs where the event loop spends its time.** Once a
  second, `.caucus/caucus.log` gets each loop pass's call count, mean and max
  time, with the turn count and total busy time; the idle input wait is not
  counted. Unset, it costs one branch per pass.
- **A `wait` MCP tool — the surface is now fifteen.** `wait(panel,
  timeout_secs)` holds the main worker's call until that panel's
  `list_panels` state leaves `working`/`spawning`, then returns its entry; a
  panel fed its next queued task is not reported between tasks. It errors on
  timeout (default 600 s, max 3600 s), on a killed or restarted panel, and on
  the main panel. caucus now registers a 3660 s tool timeout with Claude Code
  (`.mcp.json` `timeout`) and codex (`tool_timeout_sec`) so neither client
  abandons a held call.
- **`caucus ctl` calls an MCP tool on a running session from a shell.**
  `caucus ctl list_panels` sends one call to the session's control socket
  (`--session`, defaulting to `CAUCUS_SESSION_ID`, or `--sock`) and prints
  the reply as a JSON line; it exits 2 on an error reply and 3 when the
  socket cannot be reached. The socket now speaks
  `{"id","method","params"}` with `{"id","result"}` / `{"id","error":{"code",
  "message"}}` replies, where `method` and `params` are the MCP tool name and
  arguments, decoded only by the main process. A `caucus mcp-serve` from an
  older build cannot talk to a session started by this one.
- **`caucus ctl subscribe_events` streams panel changes.** The reply is the
  `list_panels` rows with the `seq` they reflect; after it comes one line per
  later change, `panel_updated` with the whole new or changed row or
  `panel_removed`, numbered without gaps. A client more than 512 events
  behind gets an `events_lost` error and is disconnected, and subscribes
  again for a fresh snapshot. With no subscriber, nothing is computed.

### Changed

- **A turn whose Stop hook never arrived ends in ~1 s, not 20 s.** caucus now
  reads each working panel's screen with rules ported from herdr's Claude
  Code and codex detection: once a live-turn indicator has been seen, an idle
  prompt held for 1 s ends the turn. Live, a dropped Claude Stop or codex
  `notify` was reconciled 1.0–1.1 s after the agent finished, in 6 of 6 runs.
  A panel never seen working falls to the prompt-stall check below or the
  20 s quiescence window, and one stopped at a blocked prompt is still never
  reconciled.
- **A prompt that never starts a turn is closed after 5 s.** When a panel
  prompted from idle still shows its idle prompt 5 s after the submit reached
  it, with no working or blocked screen in between, caucus ends the turn as
  `prompt_stalled` (herdr's prompt-effect rule and timeout) instead of waiting
  20 s. The watch report says the prompt may still sit unsubmitted in the
  panel's input, and a stalled worker's queued tasks are not fed, since the
  next paste would join the stuck one.
- **The main worker's caucus tool calls run concurrently.** `mcp-serve`
  answered one call at a time, so parallel calls queued behind the slowest;
  each call now runs on its own task and is answered as it finishes. A call
  the client cancels is dropped and not answered.
- **A worker still running no longer reports in every fallback window.**
  `fallback_secs` (and `round_fallback_secs`) now count screen silence: a
  watched panel mid-turn is reported only when its screen has not changed
  for that long, as "may be stuck", and once per silence until the screen
  changes again. In a 7-day main session the old repeating "forced out"
  notice made up 43.5% of main's API calls.
- **Workers that finish while the main worker is busy arrive in one
  message.** The push delivered one worker per main turn, so each further
  ready worker cost another turn that re-read main's whole context; every
  worker ready when main goes idle now rides one push, as the Stop
  hook-reply already did.

### Performance

- **Lost-turn recovery reads the cached prompt scan.** Every loop tick
  (~250 Hz) re-rendered each `Working` panel's viewport to text to look for a
  blocked prompt; it now shares the per-panel scan the blocked-panel announcer
  already caches against the grid generation, so an unchanged screen is not
  rescanned. A quiet one-panel tick drops from ~10 µs to under 0.5 µs; with 50
  active panels, from ~39 µs to ~29 µs.
- **Output from panels hidden behind a zoom no longer repaints the screen.**
  Any panel's output used to redraw the whole frame on the next 16 ms tick,
  visible or not; now only panels on screen do, and the transcript overlay
  still refreshes when a turn completes. With 49 busy workers behind a zoomed
  panel, caucus drops from ~54 frames/s to 1 and from ~28% to ~15% CPU.
- **`list_panels`, `read_menu` and `select_option` reuse the cached prompt
  scan.** Each call re-rendered panel screens to text to look for a blocked
  prompt; they now read the per-panel scan the event loop already caches
  against the grid generation. The loop time one `list_panels` request takes
  drops from ~30–55 µs to ~2–3 µs over one panel, and from ~70–155 µs to
  ~35–70 µs over 50.
- **A burst of MCP tool calls no longer freezes the screen.** caucus answered
  every queued control request in one loop turn, so 4096 queued
  `list_panels` calls held input and drawing for 0.18–0.41 s; it now answers
  at most 64 per turn and leaves the rest for the next one, and the longest
  turn stays under 15 ms at any burst size.

### Fixed

- **A panel that has not been prompted yet reads `idle`, not `working`.** A
  new panel's record started as `working`, so `list_panels`, the transcript
  overlay and `wait` showed a freshly spawned panel as mid-turn until its
  first turn ended, and a `wait` on it held until its deadline. It now reads
  `spawning` while its CLI boots and `idle` after.
- **A new panel reads `spawning` until its CLI accepts input.** It used to
  turn `idle` at its first output byte, ~0.14 s before Claude Code's input
  is live, so a prompt sent on that `idle` lost its Enter and sat unsent. It
  now turns `idle` when the CLI enables bracketed paste.
- **Input sent to a panel that is still booting waits for it.** `send_keys`
  to a `spawning` panel wrote its Enter before the CLI enabled bracketed
  paste, so the prompt sat unsent; caucus now holds that input in order and
  pastes it once the CLI accepts input.
- **A codex panel starts at its prompt.** codex 0.162 can open on an update
  chooser or a background-server chooser, where caucus's first Enter picked
  "Update now" or "Cancel" and the panel never reached its prompt. codex
  panels now launch with `check_for_update_on_startup=false` and
  `features.daemon_auto_start=false`, which codex before 0.156 ignores.
- **Nothing is typed into the main worker while it shows a dialog.** Claude
  Code's folder-trust dialog reads as idle, so a push to main sent then
  picked the dialog's default, "No, exit", and main quit. Worker results and
  nudges now wait until main's screen shows no dialog or blocked prompt.
- **A worker that is still booting is not reported as unassigned work.** The
  stranded-main check counted `spawning` panels as busy, so main was told
  about a worker that was only starting, e.g. on resume when a worker boots
  slower than main.
- **A codex panel's turn ends only on its own completion.** codex runs its
  `notify` program for every thread it drives, including its sub-agents and
  the hidden thread that writes the conversation title mid-turn, so either
  could end the panel's turn early. caucus now reads codex's rollout record
  for the thread: a sub-agent's names its parent and the title thread has
  none, and both are ignored. Without a `$CODEX_HOME/sessions` directory,
  every completion still counts.
- **Viewing a codex sub-agent no longer ends the panel's turn.** While
  `/subagents` shows a sub-agent, codex's screen is that thread's, so once it
  finished caucus read the panel as idle with its own turn still running.
  caucus now takes no idle evidence from that view and resumes when the
  panel's own conversation is back on screen.

## [0.11.0] — 2026-10-15

Never tagged or published to crates.io; its changes first ship in 0.12.0.

caucus no longer works in rounds. A main worker used to register a round over
the panels it had briefed and hear back once, when the last of them settled;
now every panel caucus hands a prompt to is watched on its own, its result is
pushed to main the moment it finishes, and the watch re-arms when main sends
the next task — instruct → finish → instruct is a loop with no registration
step. The MCP surface changes with it (breaking, below), and a set of fixes
closes the ways a panel could sit wedged `Working` or report the wrong turn's
output as a task's answer. No hook reinstall or config change is needed.

### Changed

- **BREAKING (MCP surface): `register_round` / `round_status` / `cancel_round`
  are replaced by `queue_tasks` / `collect_workers` / `stop_watching`.** The
  runtime had already stopped working in rounds, but the tools main reads still
  taught the concept — and main follows its tool names, which is what made it
  keep waiting for a round that no longer existed. The new surface is per
  worker, with no round id anywhere:
  - `queue_tasks(panel, tasks?, read_mode?, fallback_secs?, selection_hints?)`
    — queue follow-up tasks on one worker and tune its watch. It configures the
    watch caucus already armed rather than creating one, so a panel still has
    exactly one watch. It is no longer needed to *hear back* from a worker at
    all: `send_keys` is enough.
  - `collect_workers()` — the in-turn pull, now argument-free: it hands back
    every ready worker and reports the ones still running. This is the livelock
    escape hatch (the push can only land while main is idle), so it survives the
    redesign; it no longer needs an id, and covers workers main never registered.
  - `stop_watching(panel)` — stop being woken by one worker and stop feeding it
    backlog. The panel is untouched, and the next prompt re-arms the watch.

  `RoundId` is deleted along with the `round` handle on the watch, so a watch is
  now identified by its panel and nothing else. `broadcast` no longer tells main
  to follow up with a registration, and `docs/review-loop.md` drops the
  `register_round` step from every pass.

- **Results reach the main worker one worker at a time; the all-settled
  barrier is gone.** A round that ran across several panels delivered only once every
  panel had settled — the main worker sat idle behind the single slowest
  sub-agent. Each worker's result is now delivered the instant that worker
  settles (latched by Invariant I-9), so the main worker starts on the early
  finishers while the slow ones are still working, and is woken once per
  worker rather than once total. Every path — the keystroke push, the
  `collect_workers` pull, and the Stop hook-reply — delivers each worker
  exactly once. Design §8 flow, §7.6, Invariant I-10.

- **Every worker caucus hands a prompt to is watched, and the watch re-arms
  after each delivery.** A round retired when it was delivered, so once main
  sent a worker its next task nothing was watching that worker until main
  registered another round — and a worker main simply talked to, without
  registering anything, was never reported at all. Now the watch is armed at
  the moment caucus delivers the prompt (in the single `Idle -> Working`
  owner, so `send_keys`, `broadcast`, a backlog feed and a human typing into
  the panel all arm exactly once), spent on delivery, and re-armed by the
  next prompt. The stranded-main nudge survives but only covers panels
  working on something caucus never handed them. Design §8 flow.

- **The round object is gone: caucus watches one worker at a time.** The
  `PendingRound` (a panel list plus four per-panel maps plus a `delivered`
  ledger) collapsed into a per-panel `WorkerWatch` — one panel, one settle
  latch, one backlog queue, one captured list. Exactly-once delivery
  (Invariant I-10) is now structural rather than book-kept: **delivering a
  worker removes its watch**, so a spent watch cannot be asked again — the
  `delivered` set and the `round_fully_delivered` / `retire_gone_round_panels`
  retirement logic it needed are deleted, not re-implemented. Spilled reports
  move from `rounds/<round-id>-<panel-id>.md` to `rounds/<panel-id>-<n>.md`,
  so a worker re-prompted across a session no longer overwrites its previous
  assignment's report. The resume snapshot (`pending-rounds.json`) flattens
  to one record per watched worker; a snapshot written by an older caucus is
  unreadable and is treated as "nothing in flight" (the same best-effort path
  a corrupt file already took). Design §8, §7.6, Invariants I-9/I-10.

### Fixed

- **A local slash command sent to a worker panel no longer registers as a task
  and reports a bogus result to main.** The classifier knew only `/compact` and
  `/clear`, so `/model` (and every other client-local builtin) fell through to
  the prompt path: it opened a capture turn, flipped the panel `Working`, **armed
  a worker watch**, and counted an outstanding prompt. Since nothing closes a
  hookless command, the panel wedged — and once reconciliation returned it to
  `Idle`, that phantom watch settled and delivered the command's own screen to
  main as the worker's finished task. Local commands are now classified in two
  kinds: hook-closed (`/compact`, `/clear`) still record the marker
  `close_local_command` needs, while hookless ones (`/model`, `/status`,
  `/cost`, …) open no turn, arm no watch, count nothing, and record no marker
  (nothing would ever consume it, and a stale one would suppress a later
  hand-typed `/compact` close). The hookless list is deliberately conservative:
  omitting a command degrades to reconciliation, whereas wrongly listing one
  that runs a real turn would lose the work entirely.
- **A panel wedged `Working` by a hookless local slash command (`/model`,
  `/help`, `/status`, …) — or a dropped Stop hook — is now recovered.** Only
  `/compact` and `/clear` fire a lifecycle hook caucus can close a turn on;
  every other local builtin fires none, and a directly-typed command cannot be
  classified at submit time. caucus opened a capture turn for it and flipped the
  panel `Working`, and nothing ever closed it: a watched worker could never
  settle, and a wedged **main** panel — which carries no watch — never became
  deliverable, so every finished worker was stranded with nothing able to push
  it (the `/model` report: "workers all finish but no completion signal
  arrives"). A new per-tick pass (`poll_lost_turns`) reconciles a panel that has
  sat `Working` with an unchanging grid, and no blocked prompt, past a
  quiescence window (20s) — the PTY signature of an agent idle at its prompt,
  since a working agent repaints its status line continuously. Reconciliation
  closes the phantom turn, clears its outstanding-prompt count, flips the panel
  to `Idle`, and records a distinct `TurnReconciled` timeline event (not a
  fabricated `TurnCompleted`), covering main and workers with one uniform rule.
- **A worker prompted twice in a row no longer reports the first task's output
  as the second task's answer — and no longer goes dark on the second.** A
  prompt submitted while the panel's turn was already open is queued by the
  agent CLI, not started, and caucus held no record of it: `begin_turn` no-ops
  on an open turn and the panel was already watched. The *first* turn's Stop
  therefore passed for the queued prompt's boundary — the panel went `Idle`, its
  watch latched the first task's output and delivered it to main as the second
  task's answer, and the delivery spent the watch, so the second task's real
  result was never reported at all. caucus now counts outstanding prompts per
  panel (incremented only where a prompt is submitted, decremented only at a
  real turn boundary): while any remain the boundary keeps the panel `Working`
  and re-opens a capture turn, so the watch settles on the last queued prompt's
  own Stop and every task's output is captured in its own turn.
- **A `/compact` completing no longer settles a prompt that arrived while it
  was still running.** caucus classifies a `/compact` it submits itself and
  deliberately opens no capture turn for it, but `close_local_command` decided
  from the panel's *live* state — so when the next brief landed mid-compaction
  (queued inside the CLI, not started), the compaction's `PostCompact` ended
  that brief's turn and flipped the panel `Idle`. The watch settled and
  delivered the worker's **previous** report as the brief's answer: a false
  positive main acted on. The classification is now recorded
  (`local_commands_without_turn`) and consumed by the close, so a local command
  can only ever close a turn it opened; a hand-typed `/compact` (unclassifiable,
  and with no Stop hook to follow) still closes its own turn as before.
- **A worker that paused on a selection menu, was answered, and then finished
  is now reported to main.** A panel blocked on a prompt (selection menu,
  `[y/N]`) has an open turn that the agent is waiting inside; answering
  resumes that same turn, so exactly one Stop still follows. But
  `select_option` — and the auto-answer from `selection_hints`, and a `[y/N]`
  answered with `send_keys` — routed through `note_prompt_delivered`, which
  counted the answer as another prompt: the resumed turn's single Stop
  decremented the count from two to one, read as "a queued prompt is still
  pending", and pinned the panel `Working`, so its watch never settled and the
  finished worker was never delivered. The single owner now applies one rule:
  a submission into a panel that is `Working` *and* showing a blocked prompt
  is an answer that resumes the open turn and is not counted; a submission
  into a running, unblocked turn is genuinely queued by the CLI, brings its
  own Stop, and still is.
- **A watch armed on an idle panel no longer delivers that panel's previous
  output as its first task.** `queue_tasks` on an idle panel captured the
  panel's old `last_message` as task 1, and every fallback notice re-delivered
  it under the forced-out header as if it were new. The watch now marks the
  panel's timeline when it arms and at each backlog feed, and reads nothing
  older than that mark; a turn that has not ended has no body to deliver.
- **A fallback notice no longer spends the watch.** The fallback deadline
  stopped feeding the worker's backlog and its delivery removed the watch, so
  a panel that was still alive lost its queued tasks and its eventual result.
  A forced-out watch now keeps its backlog and finished turns and restarts its
  fallback window; only a settled delivery spends the watch, and backlog is
  discarded only on kill, exit, or `stop_watching`.

## [0.10.3] — 2026-07-23

Two ways a panel's real state and caucus's belief about it could diverge,
in opposite directions: a local `/compact` left a panel wedged `Working`
forever, and a `Stop` fired while background work was still in flight
delivered a still-working worker's "done" to the main panel. Run
`caucus init --install-hook` to update the deployed hook script and
settings entries — both fixes need it.

### Fixed

- **A local `/compact` or `/clear` no longer wedges a panel in `Working`.**
  Both are Claude Code builtins: they run no agent turn, so no `Stop` hook
  ever fires, and nothing closed the `Working` that submitting them opened —
  the panel stuck there forever and any round including it never settled.
  The shared hook script is now installed on `PostCompact` and
  `SessionStart` too, and `caucus signal post` lifts the payload's own
  discriminant (`trigger` / `source`) into a lifecycle signal. The runtime
  closes the command phase through the same manifest owner a turn signal
  uses (`record_local_command_completed`), so `derived_state` follows in
  lockstep and no second settle path exists. A `send_keys` classifier is
  the second layer, covering the MCP path on machines whose hooks are not
  installed. Design §7.9.
- **An auto-compaction no longer settles a panel that is still working.**
  caucus reads `trigger` off the `PostCompact` payload rather than
  reconstructing it: `manual` closes the `/compact` phase, `auto` — which
  Claude Code runs *inside* the agent's query loop, mid-turn — is ignored.
  This replaces a latch that had to be invalidated on every real turn
  signal, prompt delivery, and panel kill.
- **A `Stop` waiting on background work no longer reports the turn as
  done.** Claude Code puts `background_tasks` on the payload precisely to
  separate "session is done" from "session is paused waiting for background
  work to wake it", pre-filtered to `running`/`pending` backgrounded work.
  caucus's round-settle gate is panel state, so such a `Stop` used to latch
  the panel's contribution and push a still-working worker's summary to
  main — likelier the longer the worker ran. It is now handled like a
  mid-turn note: nothing transitions, nothing is recorded, the hook is
  allowed through, and the real `Stop` lands when the work wakes the
  session. A payload without the field is unchanged. Design §7.7b.
- **`caucus init --install-hook` now uninstalls hooks for events caucus has
  retired.** The prune only visited events caucus currently installs, so a
  retired event's entry stayed in `settings.json` indefinitely, invoking
  the script with an argument the binary no longer accepts. It now sweeps
  every event in the file; third-party hooks are preserved as before.

### Added

- **A lineage-resolved unbound signal is now logged with its evidence.**
  Rule 2 of §7.8 (match an unknown conversation id through the transcript
  head) is inference, not proof — conversations forked from one ancestor
  all carry that ancestor's id — and a claim settles the panel's round
  unconditionally. Each such claim now logs the claimed panel, the ancestor
  id matched, the transcript path, and the panel's state at claim time. A
  claim landing on a `Working` panel is the signature of a mis-attribution;
  the gate is deliberately left undesigned until one is observed (§7.8).

## [0.10.2] — 2026-07-22

A panel's turn signals died silently whenever its agent process stopped
inheriting the panel's environment — observed live when Claude Code's daemon
re-hosted a running main worker's session (`--fork-session` on recovery): the
panel wedged `Working` forever, settled rounds were never delivered to the
main worker, and `caucus resume` revived the pre-fork conversation. This
release closes that whole family: a hook that finds no `CAUCUS_*` env now
recovers its identity from the hook payload itself.

### Fixed

- **An env-less Stop hook no longer silently drops the turn signal.** Panel
  identity lived entirely in process-env inheritance, and Claude Code can move
  a live conversation into a process that inherited nothing from the panel's
  PTY. The hook script now falls back to `caucus signal post --discover`: it
  broadcasts an *unbound* signal — built purely from the payload's
  `session_id` / `transcript_path` / `cwd` — to every live caucus signal
  socket, and each server resolves ownership itself
  (`Multiplexer::handle_unbound_signal`): first by exact conversation-id
  match against its manifests, then by fork lineage (the transcript head of a
  forked conversation carries the records copied from its parent, which name
  the parent's conversation id; a unique match claims the panel, ambiguity
  claims nothing). A resolved signal rides the existing turn-completion path,
  which also heals the manifest's stored conversation id — so the fork's first
  signal restores exact-id matching and correct `caucus resume`, and a main
  panel's due rounds ride the unbound reply exactly as on the env path. A cwd
  gate and a not-ours cache keep ordinary (non-panel) Claude sessions on the
  machine from costing a transcript read per turn. Known bound (design §7.8):
  a panel whose env broke before caucus ever learned its conversation id
  stays unresolvable. Run `caucus init --install-hook` to update the deployed
  hook script — the fallback lives in the script body.

## [0.10.1] — 2026-07-21

0.10.0 opened the middle of the main↔sub-agent channel; this release makes it
hold under a real session. A resumed sub-panel reported itself idle after every
command it was given, a steady stream of due rounds could wedge the main worker
in a compact→continue loop, and mouse-selecting panel text had quietly stopped
copying. It also retires the runtime layout-rearrangement commands in favour of
a single `[settings] layout` key.

### Added

- **`[settings] layout` selects the pane arrangement.** The four arrangements
  are now chosen once, by a config key read by `Multiplexer::new` when a fresh
  session starts, instead of being rearranged live. `caucus resume` still
  restores the persisted mode; directional focus (arrows), zoom (`z`), and
  linear focus nav (`n` / `p`) are unchanged.

### Changed

- **The status bar shows the working-panel count.** The `· layout: <mode> ·`
  indicator is replaced by `· working: <n>`, counting panels in
  `PanelState::Working`; the layout-mode label and its keymap hints no longer
  appear on the status line.

### Removed

- **Runtime layout rearrangement.** The `Ctrl-A` pane resize (`Ctrl`-arrows),
  move (`<` / `>`), and cycle-layout (`Space`) commands are gone, along with the
  layout-tree resize machinery (`LayoutTree::{resize,adjust}`, nudge, ratio-band
  constants) and `LayoutMode::{next,label}`. Arrangement is now a
  start-of-session setting (see Added).

### Fixed

- **A resumed sub-panel no longer reports `idle` after every command.** A
  reloaded conversation ends on a completed turn, so the backend's `Stop` hook
  fires on resume and pins `derived_state = Idle` — and `PromptDelivered` was the
  one turn-phase lane event that appended without recomputing `derived_state`, so
  the manifest value `list_panels` reports stayed `idle` while the live panel
  flipped to `working`. `manifest::record_prompt_delivered` is now the third
  `derived_state` owner (mirroring `record_turn_completed`): both `Idle ->
  Working` paths route through it, so the reported state flips in lockstep with
  the live one.

- **A stream of due rounds no longer wedges the main worker mid-compaction.** The
  main's `Stop` hook is answered with a due round to continue the turn in place;
  with rounds always due this fired at every boundary, so the main never returned
  to idle and sat in a continue→compact→continue loop where Claude Code could not
  compact at a clean boundary and the user could not type. caucus now holds an
  alternation invariant — it never hook-continues the main on two consecutive
  boundaries: after a hook-continued boundary the next `Stop` passes through to a
  real idle boundary (where compaction and user input happen) and the still-due
  round rides the idle-gated keystroke push. Only main boundaries move the flag; a
  sub panel's `Stop` leaves it untouched.

- **Mouse drag-select and copy work out of the box.** Mouse capture defaulted on,
  which routes the wheel to `PageUp` / `PageDown` but suppresses the terminal's
  native drag-to-select, so copying panel text with the mouse silently stopped
  working. The shipped default is now off; `mouse = true` opts back into
  wheel-driven scrollback, and the pager still scrolls with `PageUp` / `PageDown`
  either way.

### Breaking (library API)

Retiring the runtime rearrangement commands also removed the public methods
behind them, so as a library this is a breaking release even though the version
is a patch: cargo reads `0.10.1` as compatible with `^0.10`, so a consumer
pinning `caucus = "0.10"` picks it up on `cargo update`. Pin `=0.10.0` to stay on
the old surface.

- `render::LayoutMode::{next, label}` and `render::LayoutTree::resize` are gone.
  A caller must drop the call — the arrangement is now chosen once via
  `[settings] layout`, not mutated at runtime.

## [0.10.0] — 2026-07-18

caucus knew when a sub-agent's turn ended and almost nothing in between, and a
round that finished while the main worker was mid-turn had no way to reach it
until the worker next went idle. The main worker read the terminal to learn what
a panel had done; a sub-agent with a question or a progress note had to end its
turn to say so; a round completing inside the main worker's turn queued behind
its idle. This release fills the middle of the channel: a structured turn-signal
payload, a mid-turn backchannel, delivery at the turn boundary, and capture of
the in-band notifications tools already emit.

### Added

- **`transcript_path` on the turn signal, surfaced by `list_panels`.** Claude's
  `Stop` hook payload names the conversation transcript on disk; caucus now lifts
  it onto the manifest and reports it, so the main worker reads a sub-agent's whole
  conversation from the JSONL file instead of scraping the panel. Kept once learned
  — a later signal that omits it does not clear it — and `None` for backends whose
  payload carries no such path (codex).

- **`caucus signal note` — a sub-agent mid-turn backchannel.** A sub-agent can post
  a `progress`, `artifact`, or `question` note *without ending its turn*: it lands
  on the panel's lane timeline (`NoteRecorded`) and as `last_note` in `list_panels`,
  with no state transition — the panel stays `working`. A `question` note (one the
  agent can keep working past) is additionally announced to the main worker, one per
  tick, under the same deliverability gate as a round push; a note body is capped at
  2 KiB once at ingest. The contract is stated at the single sub-agent spawn path
  (`SUBAGENT_NOTE_CONTRACT`), distinguishing a work-on question-note from a blocking
  question that must end the turn and rise as a round.

- **Hook-reply push — a round is delivered through the main worker's `Stop` hook.**
  A caucus→main round push types the report into the main panel, so it could only
  land while the panel was idle; a round that completed *during* the main worker's
  turn waited for the turn to end. Claude's `Stop` hook can continue the same turn
  when its reply is `{"decision":"block","reason":...}`, so caucus now delivers a
  due round's summary — and the whole queued question-notice list — as that reason,
  at the turn boundary. Capability is negotiated by env (`CAUCUS_HOOK_REPLY=1`,
  injected into the claude main panel only), so sub panels, codex, and older
  binaries send a byte-identical wire and degrade naturally to the keystroke push,
  which remains for a main worker that goes idle without a reply slot. A 1500 ms
  server / 2500 ms client timeout ladder fails open to the ordinary turn end; a
  reply that cannot be delivered consumes nothing.

- **In-band desktop notifications (OSC 9 / 99 / 777) are captured.** The middle
  layer of the signal hierarchy — hook > OSC in-band > screen — was empty: a panel
  with no turn-completion hook (a bare shell, an arbitrary TUI tool) had no signal
  but the screen. The grid now parses the three notification escapes into a bounded
  per-panel queue (16, drop-oldest), and the runtime drains them each tick onto the
  lane timeline as `NotificationSeen`, surfaced as `last_notification`. Capture only
  — no state transition, no settle semantics.

- **`caucus doctor` warns when the `caucus` on `PATH` is a different version.** The
  turn-signal hook execs the `PATH` binary, so the whole signal chain runs whatever
  build `PATH` resolves — not the running one. A stale `PATH` binary is the one
  *silent* degradation: it still posts signals (the live selftest passes) but speaks
  an older wire, so newer capabilities degrade quietly to fire-and-forget. doctor
  reads `<path> --version` and warns on a mismatch, naming both builds.

### Fixed

- **A question notice reports the questioning panel's state as of delivery.** A
  notice can wait behind a round push for a whole main turn, and the panel can
  settle or exit in that window. The notice asserted the enqueue-time state
  unconditionally — "the panel is still mid-turn, its agent queues input" — so a
  main worker following it literally would open a spurious new turn on an idle panel
  with `send_keys`, or answer into a dead one. The guidance clause now renders from
  the panel's live state at delivery: `working` keeps the queue-input claim, `idle`
  says the turn has ended (check the result first; an answer starts a new turn),
  gone/exited advertises no answer path. The notice itself is never suppressed —
  whether the question is already resolved is knowledge caucus does not have.

### Changed

- **ratatui 0.29 → 0.30.2, ulid 1 → 3, unicode-width `=0.2.0` → `=0.2.2`.** ratatui's
  facade now resolves to the split `ratatui-core` / `ratatui-crossterm` /
  `ratatui-widgets` crates; caucus's usage compiles unchanged. `ulid::Ulid::new()`
  was renamed `generate()` (one call site, the id-newtype macro). The exact `=` pin
  on unicode-width is kept — grid cell widths must not drift under an uncontrolled
  bump — and moved to the current release.

### Breaking (library API)

The CLI, MCP tool surface, and keybindings are unchanged — nothing here affects
using caucus as a binary. As a library, this is a breaking release: cargo reads
`0.10.0` as incompatible with `^0.9`, so a consumer pinning `caucus = "0.9"` stays
put until they opt in.

- `LaneEventKind` gains `NoteRecorded` and `NotificationSeen` variants — an
  exhaustive `match` on it must add arms.
- `PanelSummary` gains `last_note` and `last_notification` fields — a struct literal
  must set them.
- The turn-signal wire types changed: `SignalEvent` is now a tagged enum carrying
  either a `TurnSignal` or an `AgentNote`, `TurnSignal` grew a `transcript_path` and
  a `wants_reply` field, and `StopDirective` / `SignalReply` are new.

## [0.9.1] — 2026-07-14

The per-agent lane-event timeline named eight kinds of event and emitted two.
`LaneCommitProvenance` carried three fields nothing wrote. A surface that
advertises a fact caucus has no way to observe is worse than an absent one: a
reader waits for a record that never arrives. Every variant and every field now
has exactly one producer, or it is gone.

### Added

- **The lane-event timeline is written, not just declared.** `LaneEventKind` had
  seven variants no code constructed: a per-agent timeline that named the events it
  could report and then reported only `Started` and `TurnCompleted`. Six now have a
  producer, each in exactly one place. `Blocked` / `Failed` are born from the same
  `match` on the turn signal that builds `current_blocker`, so the timeline and the
  derived state cannot disagree about how a turn ended. `PromptDelivered` is written
  by `note_prompt_delivered`, the only `Idle -> Working` path. `CommitCreated`
  records a SHA the agent named in its final message *and* git verified against the
  panel's own worktree — the join between an agent and the commits it left on its
  branch, which nothing recorded before. `WorktreeCreated` is written at the
  manifest's first write; `WorktreeRemoved` only by the cleanup worker, from what it
  actually removed, because a removal can be refused (I-8) and recording the
  intention would claim a removal for a directory still on disk.

- **`LaneEventKind::CommitSuperseded`** — an agent that amends or rebases leaves the
  SHA it announced pointing at a commit no branch holds, and the timeline went on
  claiming it, so every later reader chased a commit `git log` cannot show. On each
  turn signal caucus asks the branch about the commits still live on the timeline
  (`merge-base --is-ancestor`) and retires the ones that are gone. What replaced a
  commit is found by patch identity (`git patch-id --stable`), which an amend or
  rebase preserves — so a reworded or rebased commit is named exactly, at any depth,
  while an amend that rewrote the content is recorded as `SupersededBy::Unknown`
  rather than guessed at. Caucus never claims a disappearance git did not confirm:
  a git call that fails to answer means the commit stays live.

### Fixed

- **A commit is provenance only if it is on this agent's branch.** `CommitCreated`
  recorded any SHA the agent's final message named that git could resolve — and a
  worktree shares its object database with the main checkout and with every other
  panel's worktree, so *every* commit in the repository resolves there, including a
  sibling lane's. An agent that merely mentioned a commit — quoted from `git log`,
  read out of another lane's work — had it recorded as work it created. Worse, that
  commit is not on its branch and never was, so the next turn's supersession check
  found it "no longer on the branch" and retired it as superseded. One unverified
  join, two false claims. A commit is provenance now only when git confirms both
  halves: the token resolves to a commit, *and* that commit is reachable from this
  panel's own branch.

- **Every hex run in an agent's message is a SHA candidate, not just the first.**
  Decimal numbers are runs of hex digits too, so an agent that counted anything
  ("processed 1048576 bytes, committed abc1234de") led with a token that is not a
  commit — and stopping at the first candidate threw away the SHA that followed it,
  recording no provenance at all.

- **A commit named across several turns is recorded once.** Agents refer back to the
  commit they made ("still building on abc1234"), and each mention appended another
  `CommitCreated`, so the timeline showed one commit as repeated work.

### Removed

**Breaking (library API), in a patch release.** cargo treats `0.9.1` as compatible
with `^0.9`, so a library consumer pinning `caucus = "0.9"` picks these removals up on
`cargo update` and will not compile against them. Pin `=0.9.0` to stay on the old
surface. The CLI, MCP tool surface, and keybindings are unchanged — nothing here
affects using caucus as a binary.

- **`provenance::extract_verified_commit`**, replaced by `extract_branch_commit`, which
  takes the panel's branch and confirms the commit is on it. The old function proved
  only that a SHA resolved to some commit in the repository, which — with one object
  database shared across every worktree — is not evidence that this agent created it.

- **`LaneEventKind::Finished`.** The only completion signal caucus has is the
  backend's turn-completion hook, so "the agent finished the work" and "the agent's
  turn ended" are one event arriving once — there is no second signal that could
  distinguish them, and no honest producer for a variant claiming the difference.
  The claim is stated to the agent instead, as a contract in its system prompt
  (`SUBAGENT_TURN_CONTRACT`), rather than pretended in the timeline.

- **`LaneCommitProvenance::{canonical_commit, superseded_by, lineage}`.** All three
  were recorded as `None`/`vec![]` at the one site that builds a provenance record.
  `canonical_commit` — the commit as it lands on the integration branch — has no
  producer even in principle: caucus runs `worktree add/remove` and never `merge`,
  `rebase` or `cherry-pick`, so the identity of a lane commit after integration is
  decided by a human outside the session, possibly squashed, possibly after caucus
  has exited. It returns as a `CommitIntegrated` event if caucus ever owns that step.
  `superseded_by` and `lineage` *are* observable, but not as fields: the timeline is
  append-only, so a commit's later fate is a later event (`CommitSuperseded`, above),
  and the lineage is the chain of those events. A commit's standing — live, replaced
  by a named commit, or replaced by something unnameable — is derived from the
  timeline (`AgentManifest::live_commits`), so one fact lives in one place.

## [0.9.0] — 2026-07-14

A round could hang until its 3600s fallback and then deliver a report saying a
panel that had done all its work was "still working — no output captured".
caucus read each panel's result from the panel's *live* state at delivery time,
but delivery waits for the main panel to go idle — an unbounded gap in which a
finished panel can be woken back into `working` by a background shell it left
running. A completion signal is only worth what the moment it is read is worth.

### Fixed

- **A round panel's result is latched when it settles, not re-read when the round
  is delivered** (Invariant I-9). caucus judged the round barrier — and read each
  panel's result — from the panels' *live* state at delivery time, but delivery
  waits for the main panel to go idle, so those two moments can be arbitrarily far
  apart. A sub-agent that ends its turn with a background shell still running gets
  woken by that shell finishing, and its CLI starts a fresh turn caucus never
  prompted. Re-judging live state saw that panel back in `working` and un-settled
  an already-finished round; worse, `working` made the report skip the panel's
  output entirely and deliver a panel that had done all its work as "still working
  — no output captured". The stray turn's `Stop` hook also overwrote the manifest's
  `last_message`, so what *did* get reported was a line like "that was a leftover
  wait-loop; nothing new came out of it" in place of the panel's actual result.
  Each panel's contribution is now captured at the instant it settles and frozen:
  no later state or output can change the round's dueness or what it delivers.

- **A round can be collected by a main worker that stays inside its turn**
  (Invariant I-10). Round delivery was push-only, and the push types the report
  into the main panel, so it can only land while that panel is idle — i.e. only
  after the main worker ends its turn. A main worker that instead polled
  `round_status` from inside its turn was `working` for the whole poll, so the push
  could never fire, and `fallback_secs` did not help: the deadline makes a round
  *due*, not *deliverable*. Main waited for the round; the round waited for main to
  stop waiting. `round_status` now returns the assembled report itself once the
  round completes, and completes the round — so the poll that used to deadlock is
  the collection. Delivery stays exactly-once: both halves complete the round
  through one owner.

### Added

- **Every sub-agent is told that ending its turn claims the work is done** — the
  contract caucus's completion signal has always assumed but never stated. caucus
  knows a panel is finished only from its backend's turn-completion hook, and a
  round now latches the panel's result at exactly that instant. An agent that
  starts a long command in a background shell and ends its turn — or polls that
  shell with a wait-loop across turns — therefore reports "done" while it is still
  working, and gets a half-finished result captured. `SUBAGENT_TURN_CONTRACT` is
  appended at the single spawn path (so it covers preset roles, inline prompts,
  promptless roles, and both backends, alongside the question and worktree
  contracts): do not end a turn with work in flight, wait for long commands in the
  foreground, and if the work cannot finish in one turn say so in plain text rather
  than leaving it running. The main worker is exempt — it registers rounds rather
  than settling into them.

### Removed

**Breaking (library API).** Chasing the round bug turned up a state surface whose
variants nothing constructs. Each one reads like a live classification path and is
in truth a dead branch — and on a surface the main worker *reads*, an unproducible
state is worse than an absent one: it advertises that caucus can report a condition
it has no way to detect, so a main worker waits for a state that will never arrive
instead of checking for the thing itself. All four are `pub` and were re-exported
from `agent`; no removed name can appear in a persisted manifest, because no
version of caucus could write one.

- **`GridHint`**, and the `grid_hint` parameter of `derive_agent_state` (now four
  arguments, not five). It was a regex fallback for a backend with no
  turn-completion hook; caucus has no such backend — claude posts the `Stop` hook,
  codex posts the same `TurnSignal{Stop}` through `-c notify=[...]`. Both callers
  passed `None` and nothing ever built one. The one real grid→state path is
  `overlay_blocked_state`, which scans the live grid at read time and never went
  through `GridHint`.

- **`PanelState::Blocked`**, its transitions (`Working|Idle -> Blocked`,
  `Blocked -> Working`), and its `"blocked"` border label. No production
  `transition()` ever named it, and it cannot be entered: a panel stopped on a
  permission prompt or a chooser fires no turn signal, so nothing wakes to move it
  — which is exactly why blocking is detected on the grid and surfaced on
  `DerivedState`. Removing it makes the round owner's per-panel disposition total:
  a panel that is not `Working`/`Spawning` is `Idle` or `Exited`, so "feed" and
  "latch" are now exhaustive.

- **`LaneFailureClass::{PromptDelivery, MergeConflict, BackgroundJob, McpHandshake,
  Unknown}`.** A blocker is born in exactly one place, `record_turn_signal`, which
  maps the turn signal's `kind` exhaustively: `tool_blocked -> PermissionPrompt`,
  `error -> Transport`, `stop -> None`. The other five had no signal that produces
  them, so `blocker_state` read as a seven-way classifier and was a two-way one
  padded with five unreachable arms.

- **`DerivedState::{BlockedMergeConflict, BlockedBackgroundJob, DegradedMcp}`**, and
  their `list_panels` names `blocked_merge_conflict` / `blocked_background_job` /
  `degraded_mcp`. Left with no producer once the above went. Every remaining variant
  has one, and there are exactly two producers: a blocker born from the turn signal,
  and a prompt seen on the live grid.

## [0.8.0] — 2026-07-10

A `worktree=true` sub-agent was isolated by cwd but never told so. Three of
four panels in one round inferred the shared checkout's absolute path, worked
there, and raced each other; the guidance then told the main worker to kill
each panel as soon as it had read its result, and killing force-removed the
worktree without preserving anything uncommitted. Isolation you are not told
about is not isolation, and disposal that discards work is not cleanup.

### Fixed

- **A worktree sub-agent is told which checkout is its own.** The panel's cwd
  was already its worktree, so relative paths were correct by construction.
  Absolute paths were not: the repository is checked out twice — once at the
  session root, once at the worktree — and nothing in a sub-agent's context
  named which one it owned. An agent handed absolute reference paths in its
  brief would infer a plausible sibling path into the *shared* checkout, then
  read, edit, and commit there, racing every other panel. A worktree contract
  now names the worktree by absolute path, appended at the same single spawn
  path as the question contract, so it covers preset roles, free-form inline
  prompts, promptless roles, and both the claude and codex backends.

- **`--force` worktree removal no longer destroys uncommitted work**
  (**Invariant I-8**). `kill_panel` and shutdown enqueued a bare `git worktree
  remove --force`, so a panel killed before it committed lost its work with no
  trace; only the crash/resume path (`reconcile_stale`) salvaged first. Both
  force-remove sites now commit a dirty worktree onto its own branch before
  removing it, and a worktree whose work *cannot* be salvaged is left on disk
  rather than force-removed — a leaked worktree is recoverable by hand, a
  force-removed one is not. The spawn-failure path deletes the branch in the
  same job and so has nothing to preserve; a dirty worktree on a detached HEAD
  has no branch to commit onto and is now a typed error that keeps the
  directory.

- **The main worker stops killing panels it is about to reuse.** The role
  guidance pulled two ways — "reuse an idle panel before you spawn" and "once
  you have read a sub-agent's result, `kill_panel` it rather than leaving it
  idle". The second was unconditional, so no idle panel ever survived to be
  reused and every round paid a fresh spawn. Idle is now the reusable state,
  and killing needs a named reason: the next task belongs on a different
  branch, the roster exceeds the work in flight, or the panel is wedged
  (`restart_panel` is preferred there — it keeps the worktree).

### Changed

- **Breaking (library API).** `CleanupSummary` gained a
  `salvaged_worktrees: Vec<(PathBuf, String)>` field reporting each worktree
  whose work was committed before removal, as `(worktree, branch)`; a struct
  literal that names every field no longer compiles. `WorktreeError` gained a
  `DirtyDetachedHead(PathBuf)` variant; an exhaustive `match` over it no
  longer compiles. The `caucus` binary is unaffected.

- `kill_panel`'s MCP tool description now states what it does to uncommitted
  work and when a panel is worth killing at all, instead of describing the
  worktree as merely "enqueued for cleanup".

- Invariant I-3 (`docs/design.md` §12) recorded a known exception it always
  had: `reconcile_stale` force-removes outside the cleanup queue, because
  `attach()` re-checks-out the same branch at a new path and the async queue
  gives no ordering guarantee. Both removal sites enforce I-8.

## [0.7.2] — 2026-07-09

A global Claude `Stop` hook pointed into one project's directory, so deleting
that repo — or merely installing from a second one — silently broke turn
signalling for every Claude Code session on the machine. The hook is now
per-machine, and the writes that install it are crash- and race-safe.

### Fixed

- **The turn-signal hook script moved out of the project.** `caucus init
  --install-hook` wrote the script to `<repo>/.caucus/bin/turn-signal` and
  pointed the *global* Claude `Stop` hook (`~/.claude/settings.json`) at that
  absolute path. A global hook holding one project's path is only valid while
  that project is: delete the repo — or merely run `caucus init --install-hook`
  in a second one, which repoints the hook — and every Claude Code session on
  the machine, in every project, ran a Stop hook that exited 127. No panel
  signalled, no round ever settled, and the only symptom was panels stuck at
  `working` forever.

  The script now lives at `~/.claude/hooks/caucus-turn-signal`, one copy per
  machine. Its body never held project state (it reads `CAUCUS_SOCK` from the
  env and no-ops when unset), so nothing was lost by hoisting it. Installing
  from a second project is now a no-op rather than a hijack of the first, and
  `caucus init` without `--install-hook` no longer creates `.caucus/bin/` at
  all. Re-running `caucus init --install-hook` once prunes a legacy per-project
  hook entry and wires the machine-wide one; `caucus doctor` names that case
  explicitly instead of blaming a settings file synced from another machine.

- **The hook script is written atomically.** It was written with `fs::write`,
  which truncates in place, and only then chmod'd — two windows in which the
  script on disk is empty, partial, or not executable. A per-project script hid
  this, since the only session that could observe a window was the one running
  `init`. A machine-wide one does not: the hook fires on every agent turn in
  every live session, so `init --install-hook` — after a `cargo install`
  upgrade, say — could kill the turn signal of a panel in an unrelated session
  that fired mid-rewrite. caucus now writes and chmods a sibling temp file and
  `rename(2)`s it over the target, so no instant names a broken script.

- **Concurrent `caucus init --install-hook` runs no longer destroy the
  settings backup.** Both installers read `~/.claude/settings.json`, both merged
  their edit into their own copy, and both wrote. The final file looked correct
  — each installer computes the same result from the same input — so the damage
  hid in `.bak`: the second installer backed up a file the first had already
  modified, leaving the user's original unrecoverable. The whole read → backup →
  write is now one transaction under an exclusive file lock
  (`std::fs::File::lock`, no new dependency). `settings.json` is written
  atomically as well, so Claude Code and `caucus doctor` — which take no lock —
  never read a truncated file. An external writer still races caucus; only
  caucus-vs-caucus is ordered.

- **`write_atomic`'s temp file is unique per call.** It was keyed on the pid
  alone, so two writers in one process shared a temp path and could rename or
  delete each other's half-written file.

## [0.7.1] — 2026-07-05

Documentation-only release so the crates.io page carries the setup fix.

### Changed

- **README documents the per-machine turn-signal hook install.** The
  only mention of `caucus init --install-hook` was one line in the CLI
  reference — nothing told a new machine's user that the Stop hook is a
  required setup step, or what its absence looks like (every panel
  stuck at `working` forever while the TUI otherwise runs). Install
  gains a first-run-setup section — install once per machine, why it is
  per-machine, one install covers all repos, `caucus doctor` verifies
  live delivery — and the turn-completion paragraph cross-references it.

## [0.7.0] — 2026-07-05

A hardened session lifecycle: caucus now survives display-wake resize
storms, tears itself down when its hosting terminal dies, dodges tmux
prefix collisions, presents a clean terminal identity to panels, and
`caucus doctor` proves the turn-signal chain live instead of trusting
configuration.

### Added

- **`prefix` settings key + tmux prefix-collision auto-dodge.** The
  command prefix can now live in the `[settings]` table
  (`~/.caucus/settings.toml` global, `<repo>/.caucus/settings.toml`
  project), validated through the same grammar as `--prefix` so the two
  spellings cannot drift; `--prefix` / `CAUCUS_PREFIX` still win. With
  nothing configured, launch-time detection dodges the default to
  Ctrl-B inside a tmux whose own prefix is Ctrl-A (previously every
  caucus chord needed `C-a C-a <key>` and plain `C-a n`/`C-a p`
  switched tmux windows instead of caucus panels). The dodge applies
  only to the default — a chosen prefix is honoured even when it
  collides — and the status bar always shows the live prefix.
- **`caucus doctor` verifies the turn-signal chain end-to-end.** The
  old check only asserted a caucus-shaped Stop-hook string exists in
  `~/.claude/settings.json` — on a machine where that command cannot
  run (settings synced from another machine carrying its absolute
  `turn-signal` path, or a clone where `caucus init` never ran) it
  reported ok while every worker panel sat at `working` forever.
  Doctor now resolves the hook command on *this* machine and runs the
  hook exactly as Claude Code would (`sh -c`, `CAUCUS_*` env, JSON on
  stdin) against a throwaway socket, requiring the signal to actually
  arrive; failures surface the hook's stderr.

### Fixed

- **Display-wake resize storms no longer kill the session.** Waking a
  Mac with the terminal on an external monitor resizes the window in a
  burst, and a lost Resize event left the layout tiling a stale, larger
  area — the first cell write past the buffer edge panicked ratatui and
  took the whole session down. `render::draw` now clips every slot rect
  to the frame area (the buffer is the sole size authority at paint
  time), the event loop reconciles the mux area against the real
  terminal size each draw tick, and a reflowed layout repaints
  immediately instead of waiting for child output.
- **caucus ends the session when its hosting process dies.** After
  `tmux kill-server` (or any death of the hosting terminal) caucus
  survived headless at 100% CPU with all agent panels left running: as
  its pane's session leader its pty was never revoked, and crossterm
  busy-loops on the resulting stdin EOF without ever returning. Stdin
  input now lives on a dedicated reader thread so terminal I/O can
  never wedge the event loop, and the loop watches for reparenting to
  init — the death signal that works even for a session leader — then
  ends the session through the orderly shutdown path, reaping every
  panel. Detaching tmux keeps panes parented to the live server, so
  detach never trips this.
- **Panel children see the grid's terminal identity, not the outer
  terminal's.** Panels inherited the outer environment's `TERM`,
  `$TMUX`, `WEZTERM_*`, `ITERM_SESSION_ID`, … while actually running
  inside caucus's vte grid — under tmux this downgraded agents to
  256-color output and handed them a live handle to the *host* tmux
  session. `PtyCommand::to_builder` now owns the panel environment:
  `TERM=xterm-256color` and the outer-terminal variables scrubbed,
  with explicit per-command entries still winning.

## [0.6.1] — 2026-06-30

### Changed

- **The main worker now keeps its sub-agent roster small.** Its prompt
  gained a roster-discipline section: before `spawn_role` it checks
  `list_panels` for a fitting `idle` panel and reuses it with `send_keys`
  (sending `/clear` or `/compact` first to keep that panel's context
  lean) rather than spawning a fresh one for every slight topic shift,
  and it retires a panel with `kill_panel` once its result has been read
  and reported/merged. Reuse is scoped to non-worktree panels or work on
  a worktree panel's own branch. This is main-worker policy only — caucus
  still never auto-kills a live worktree panel (its branch may hold
  un-merged commits).

## [0.6.0] — 2026-06-11

Scrollback you can search and copy from, a larger MCP control plane,
crash-durable rounds, and a session garbage collector.

### Added

- **Scrollback pager copy mode, search, and mouse-wheel scroll.** The
  in-session pager (`Ctrl-A [`) gains a tmux copy-mode-style selection that
  yanks to the terminal clipboard over OSC 52, an incremental `/` search that
  jumps between matches, and opt-out mouse capture so the wheel scrolls the
  focused panel's scrollback directly.
- **Four more MCP control tools — the surface is now fourteen.**
  `round_status` / `cancel_round` give a registered round an identity the main
  worker can poll and abort; `restart_panel` respawns a wedged agent in place;
  `send_key` sends raw keys that `send_keys` cannot express; and `read_panel`
  gains a turn mode for reading a panel's past-turn history. `PanelSummary` now
  also reports each panel's worktree path, branch, and model.
- **Pre-authorized auto-answers for round selection menus.** `register_round`
  accepts an optional `selection_hints={prefer:[…], avoid:[…]}`. When a round
  panel stops on an AskUserQuestion-style direction chooser and the keywords
  single out exactly one option (label contains a `prefer` keyword and no
  `avoid` keyword, case-insensitive), caucus answers it for you and sends no
  notice — only ambiguous or unmatched menus, and raw `[y/n]` prompts, still
  escalate to the main worker, and each auto-answer is listed at the head of
  the delivered round report.
- **Crash-durable rounds.** In-flight rounds are persisted, so a restart
  surfaces a round that was running rather than losing it, and round membership
  now survives a panel restart. The main worker is also told about *any*
  blocked panel mid-round, not only selection menus.
- **`caucus gc`.** A new subcommand prunes old, not-running session state
  (ageing a session by its last activity, not its creation time), reclaiming
  disk that resumable sessions would otherwise hold — including orphaned
  session directories with no readable record.
- **Single-instance session lock.** A session root is locked
  (`std::fs::File::try_lock`, the reason for the 1.89 MSRV) so two caucus
  processes cannot drive the same session at once.
- **`[settings]` config table** for the scrollback line cap, round-fallback
  seconds, and capture tunables; **`--topic`** labels a session, defaulting to
  the repo directory name.
- **Round report spill-to-disk.** A round's full report is written to the
  session dir and only a bounded summary is injected into the main worker's
  turn, so a large fan-in cannot blow the context budget.
- **`caucus doctor` reports the version and checks the cwd is a git repo**, and
  **`caucus init` adds `.caucus/sessions/` to the project `.gitignore`.**

### Changed

- **MSRV raised to 1.89** for `std::fs::File::try_lock` (the session
  single-instance lock).
- **Sub-agent selection-menu stalls are prevented at the source** rather than
  only detected after the menu is already drawn.

### Fixed

- **A monitor switch no longer ends a session, but a real `SIGHUP` still
  does.** caucus verifies the controlling terminal on `SIGHUP` instead of
  trusting the signal.
- **A wedged agent can no longer stall the event loop.** PTY input is written
  through a dedicated writer thread; the writer queue is bounded so a wedged
  child cannot grow it without bound; and `kill()` tears down in bounded time
  and reaps the child's process group.
- **Round lifecycle holes closed.** A round settles when a panel exits with
  undrained backlog; a due round is dropped and spilled when the main worker is
  gone but kept on a delivery failure; the caucus→main push is marked notified
  only once it lands; and the injected round-report body is bounded with the
  overflow spilled.
- **Resume is faithful.** Stale worktrees are reconciled so resumed panels stay
  isolated; a crashed worktree's uncommitted work is salvaged; the per-role
  spawn counter persists; the drop notice is persisted so a second crash cannot
  lose it; resume never resurrects a gc-pruned session root; and a failed
  replacement spawn retires its worktree.
- **Terminal-grid correctness.** SGR colon sub-params are parsed instead of
  flattened; alt-screen rows are kept out of primary scrollback on shrink; the
  render cache is versioned by appended bytes rather than byte length; split
  wide-glyph pairs are healed after row edits; the open capture turn is trimmed
  at a clean replay boundary; and OSC title and hyperlink URIs keep their
  semicolons.
- **Input edges.** A bare Enter on empty main input no longer wedges the main
  panel, and the deferred-submit hold scales with paste size.
- **Bounded against abuse.** Inbound IPC line reads are capped so a peer cannot
  OOM the reader; the OSC 52 yank is bounded to the terminal clipboard cap;
  `scrollback_lines` is clamped to a ceiling on resolve; and `roles.toml`
  rejects unknown fields.
- **The main worker cannot be killed at the destruction owner**, and the pager
  page height stays in sync with the area on resize.

### Performance

- **Rendering.** The redraw is dirty-gated on a render signature; the per-panel
  liveness probe is throttled to 250 ms; and the `CAUCUS_DUMP_PTY` lookup is
  cached instead of probed per pump.
- **Grid hot paths.** SGR params are flattened on the stack instead of a
  per-escape heap `Vec`; IL/DL line shifts and scroll-region shifts batch into
  a single memmove, cloning the leaving row only when it is retained.
- **Capture and I/O.** The `since_last_turn` render is memoized; a single open
  turn's in-memory buffer is bounded; the PTY reader-thread channel is bounded
  for back-pressure; `git worktree add` runs off the event loop with a deferred
  reply; and the per-tick menu scan is gated on a grid generation counter.

## [0.5.0] — 2026-05-29

Survives multi-monitor display switches, and lets you remap the prefix key.

### Added

- **Configurable prefix key.** The reserved prefix (still `Ctrl-A` by default)
  can be remapped with `--prefix <letter>` or `CAUCUS_PREFIX=<letter>`, so it can
  dodge a collision with an outer multiplexer — e.g. a tmux remapped to `Ctrl-A`.
  `--prefix b` (or `CAUCUS_PREFIX=b`) reserves `Ctrl-B`; a bare letter or a
  `ctrl-b` / `^b` form both parse, case-insensitively. The status-bar hint and
  the literal-prefix passthrough (`prefix prefix` → one literal `Ctrl-<key>`
  byte) follow the configured key. Applies to fresh launches and `resume`.

### Fixed

- **The TUI survives a monitor/DPI switch.** A WezTerm window moving between
  displays of different DPI — e.g. the MacBook built-in panel handing off to an
  external monitor as it powers on — fires a `SIGWINCH` storm. crossterm's
  `terminal::size()` does the `TIOCGWINSZ` ioctl with no `EINTR` retry, so each
  storm-interrupted call failed and surfaced as an error out of `event::poll`;
  with the signal staying pending no successful idle poll ever cleared the
  streak, and the consecutive-error give-up budget tripped after ~2.5 s and tore
  down a live session (clean exit to the shell). caucus now treats every
  terminal I/O error as transient and ends the session only on a genuine
  `SIGHUP` (window closed, parent gone, SSH dropped), which a monitor switch
  never sends — and still does so through the orderly shutdown path.

## [0.4.1] — 2026-05-27

Patch release: turn-completion and rendering fixes on top of 0.4.0.

### Fixed

- **Codex panels now report turn completion, so the main worker wakes on time.**
  caucus detected the end of a turn only through claude's `Stop` hook; codex has
  no such hook, so a codex panel sat in `working` forever after its first prompt
  and a registered round settled only at its (long) fallback deadline — then
  misreported the finished panel as *"still working."* caucus now registers
  `caucus signal codex-notify` as codex's `notify` program (`-c notify=[...]`,
  injected for every codex panel); codex invokes it on `agent-turn-complete` with
  the event JSON, and it posts the same `Stop` turn-signal claude's hook posts,
  so both backends settle a panel through one owner. The grid-hint path that was
  intended for this (`GridHint::PromptReady`) was never wired and is unchanged.
- **Capture turns survive a second submit/selection in the same turn.** A submit
  or selection response arriving while a panel was still `Working` could drop the
  active output capture; the open capture turn is now preserved.
- **Round backlog stops launching tasks after the fallback deadline.** Once a
  round's fallback deadline passes no new backlog task is sent, and any queued
  backlog must drain before the round settles.
- **Scroll pager opens at the true bottom.** The pager page height was corrected
  so opening at the bottom includes the newest retained line.
- **Stale wide-glyph halves are cleared on overwrite**, preventing shifted
  rendering when a wide cell is partially overwritten.

## [0.4.0] — 2026-05-27

Free-form roles: the main worker is no longer limited to a fixed roster.

### Added

- **Selectable main-worker backend.** `caucus --agent-cli claude|codex` picks
  the CLI that runs the main panel you talk to (default `claude`). A codex main
  still orchestrates sub-agents: caucus registers its MCP control plane with
  codex via `-c mcp_servers.caucus.command/args` (codex has no `--mcp-config`
  flag and reads MCP servers only from `[mcp_servers.<name>]` config), so the
  same ten control-plane tools are available regardless of backend. When the
  flag switches the backend away from a role's native model, that role's model
  is dropped rather than passed to the other CLI.
- **Free-form sub-agent roles.** `spawn_role` now takes a free-form role
  *label* plus an optional inline `prompt`. A known preset name reuses that
  preset's tool allowlist and permission mode; any other label is an ad-hoc
  role built on the generic `worker` defaults under that name. When `prompt`
  is set it *is* the agent's system prompt (replacing the preset's template),
  so the main worker invents a role on the fly — naming it, writing its
  instructions, and picking its model and backend CLI by its own judgment.
  An unknown role label no longer errors; it spawns a generic worker.

### Changed

- **Codex-backed roles now receive their system prompt**, injected via codex's
  `-c instructions=<text>` base-instructions override (codex has no
  `--append-system-prompt` flag). Previously the role prompt was dropped for
  the codex backend; now both preset (`serious-reviewer`) and free-form
  codex roles run with their instructions.
- **Codex panels no longer stall on the directory-trust gate.** codex prompts
  *"Do you trust the contents of this directory?"* before its first turn the
  first time it runs in a directory; caucus drives codex non-interactively, so
  nothing answered it and the panel hung. caucus now pre-grants trust for each
  codex panel's cwd (`[projects."<realpath>"] trust_level = "trusted"`) in
  codex's on-disk config — the same entry codex persists on "Yes". A runtime
  `-c` override is not honored for the trust decision, so the on-disk entry is
  required; the edit is format-preserving (`toml_edit`) and best-effort (a
  write failure logs a warning and the panel still launches). Honours
  `CODEX_HOME` when set.

### Removed

- **Dropped the `gemini` backend.** The Gemini CLI is no longer a supported
  `agent_cli`: the `AgentCli::Gemini` variant, its argv builder, and the
  `caucus doctor` gemini probe are gone, and the `spawn_role` `agent_cli` enum
  is now `claude` | `codex`. A persisted `session.json` that pinned any panel
  to `gemini` no longer deserializes, so `caucus sessions` skips that whole
  session (logged as an unreadable record) and it cannot be resumed.

## [0.3.1] — 2026-05-26

### Fixed

- Extended-colour (256-colour / truecolor) indices are folded into the ANSI
  encoding, so dark text rendered through an agent CLI's palette stays legible
  in caucus panels.

## [0.3.0] — 2026-05-26

Push-based rounds, an in-session scrollback pager, and sub-agent menu control.

### Added

- **Push-based round fan-in.** `register_round` replaces the old blocking
  `wait_for_panels`: caucus watches the named panels and, once they all settle
  (or `fallback_secs` elapses), assembles their results and pushes them to the
  main worker as a fresh turn — so the main worker ends its turn instead of
  sleep-polling. An optional per-panel `backlog` queue feeds an early finisher
  its next task so it never idles at the barrier.
- **Sub-agent selection menus.** `read_menu` / `select_option` let the main
  worker read and answer an AskUserQuestion-style chooser shown in a sub-agent
  panel; caucus detects a stuck `awaiting_selection` panel and notifies the
  main worker so the round can settle.
- **In-session scrollback pager** (`Ctrl-A [`): a tmux copy-mode-style view of
  the focused panel's scrollback (the grid ring, up to 10,000 rows).
- **Role system-prompt injection.** A role's prompt template is resolved at
  spawn and injected into the `claude` backend via `--append-system-prompt`.
- **Cross-panel handoffs.** `CAUCUS_SESSION_DIR` is injected into every panel —
  a shared path reachable even from an isolated worktree cwd — for artifacts
  passed between panels (e.g. a review doc).
- **tmux-style panel reorder** — `Ctrl-A <` / `Ctrl-A >` move the focused panel
  earlier / later in the arrangement.
- **Resilient event loop** with a consecutive-error budget, and a screen-grid
  clamp that bounds panel dimensions to a safe maximum.

### Changed

- The MCP tool surface is now ten tools: `wait_for_panels` is gone, replaced by
  `register_round`, alongside the new `broadcast`, `read_menu`, and
  `select_option`.
- `src/runtime` is decomposed from one god-file into focused submodules
  (control / input / layout / mcp / rounds / scroll / spawn / persist) with no
  behaviour change.

### Fixed

- Prompts are delivered as bracketed paste with the submitting Enter deferred
  as a discrete keypress, so multi-line prompts submit reliably.
- Non-worktree panels run in the session repo root, not `$HOME`.
- Control + turn-signal sockets are removed on shutdown; `caucus mcp-serve`
  self-terminates when the main caucus process is gone.
- `caucus init` errors instead of panicking on a malformed `settings.json`, and
  migrates stale caucus Stop hooks rather than bailing.

## [0.2.0] — 2026-05-17

The live-multiplexer rewrite. caucus pivots from an async tmux-based
meeting protocol to a self-built terminal multiplexer for teams of AI
coding agents.

### Added

- **Self-built multiplexer** — a PTY per panel (`portable-pty`), a
  `vte`-backed screen grid, `ratatui` rendering, and keystroke routing.
  No tmux or zellij dependency.
- **Main worker + dynamic parallel sub-agents** — one `main` worker
  panel orchestrates sub-agent panels over a caucus MCP server. Eight
  tools: `send_keys`, `ctrl_c`, `read_panel`, `spawn_role`,
  `kill_panel`, `list_panels`, `wait_for_panels`, `broadcast`.
- **Multiple agent backends** — `claude` / `codex` / `gemini`, selected
  per role; the main worker overrides model and CLI by its own judgment.
- **Worktree-isolated execute phase** — `spawn_role(worktree=true)` runs
  a sub-agent in its own git worktree.
- **Turn-completion signals** — a Claude `Stop` hook posts to a caucus
  socket; no file sentinels, no polling.
- **Layout control** — `Ctrl-A` keymap: zoom (`z`), panel reorder
  (`<` / `>`), layout-mode cycle (`Space`: tiled / even-horizontal /
  even-vertical / main-vertical).
- **Transcript overlay** — `Ctrl-A t`, a team observation view.
- **Session persistence and resume** — `caucus sessions` lists
  resumable sessions; `caucus resume <id>` relaunches one, restoring the
  panel roster, layout, and worktrees and continuing each agent's
  conversation (`claude --resume`).
- **kodex integration** — sub-agents query the kodex knowledge graph to
  self-serve codebase context, so the main worker can keep briefs lean.
- **GitHub Actions CI** — `cargo fmt --check`, `cargo clippy
  --all-targets -- -D warnings`, build, and test on Linux and macOS.

### Changed

- Complete rewrite of `src/`. The old async meeting-protocol modules
  (tmux service, file sentinels, round lifecycle, consensus) are
  replaced by the live-multiplexer model.

## [0.1.0]

Pre-rewrite prototype of the async meeting protocol (superseded).
