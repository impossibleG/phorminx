# ADR-023: AI link: a Claude or ChatGPT thread per meeting and investigation

- Status: accepted
- Date: 2026-11-28

## Context

Meetings and investigations have a local assistant (Ollama by default, or a
cloud API with the user's key). Some users already pay for Claude or ChatGPT
and would rather have that AI follow a meeting or an investigation in a
conversation of its own, one they can also open and continue in the AI's own
app. The point is that **Phorminx wakes the AI** when something happens: new
speech in the meeting, a question, the meeting ending. The user should not
have to copy text into a chat window.

Which apps can be woken by another app:

| App | Can Phorminx wake it? | Why |
| --- | --- | --- |
| claude.ai and the Claude desktop chat | No | No local interface accepts messages from another program. |
| ChatGPT web and desktop chat | No | Same. |
| Claude Code (`claude` CLI) | Yes | `claude -p` runs one turn non-interactively and `--resume <id>` continues a saved conversation. |
| Codex (`codex` CLI, signed in with ChatGPT) | Yes | `codex exec` runs one turn and `codex exec resume <id>` continues a saved thread. |

So the link drives the two CLIs. Both use the user's own subscription sign-in
(Claude account, ChatGPT account); Phorminx never sees a key or a token. The
same pattern (one saved conversation per participant, resumed for each new
batch of messages, `PASS` for "nothing to say") already runs on this machine
in a local chat-room tool, and this decision follows it.

## Decision

Each meeting and each investigation can be linked to **one** conversation in
Claude or ChatGPT. The link is **off by default**. Capture, recognition,
translation and storage stay local; only the text described below leaves the
computer, and only while the link is on.

### Which CLI, and how it is found

`crates/phorminx-app/src/ai_link.rs` looks for `claude.exe` and `codex.exe` on
`PATH`, then where the apps keep them:

- Claude: `%USERPROFILE%\.local\bin\claude.exe` (native installer), then the
  newest `%APPDATA%\Claude\claude-code\<version>\<hash>\claude.exe` (the copy
  the Claude desktop app ships).
- Codex: the newest `%LOCALAPPDATA%\OpenAI\Codex\bin\<hash>\codex.exe` (the
  Codex app moves it on every update).

- Either, installed with Windows Package Manager:
  `%LOCALAPPDATA%\Microsoft\WinGet\Links\<exe>`, else the package folder
  `%LOCALAPPDATA%\Microsoft\WinGet\Packages\<package id>_*\` (the Codex
  package keeps the release's file name `codex-x86_64-pc-windows-msvc.exe`).
  A CLI that Phorminx just installed is found without a restart, although
  Phorminx's own `PATH` is from before the install.

Only `.exe` files count. An npm `.cmd` shim would have to run through
`cmd.exe`, and the prompt never goes through a shell.

### No terminal needed: status, Sign in and Install

`crates/phorminx-app/src/ai_setup.rs` gives both pages one in-app setup
(Tauri command `ai_link_setup`, panel `design/tauri-preview/ai-setup.js`).
The user never types a command; every process below runs hidden
(`CREATE_NO_WINDOW`), started by a click, with its arguments as a list.

**Status** per provider: not installed, signed out, expired, ready (or
unknown, which is treated like ready).

- Claude: `claude auth status --json` (`{"loggedIn": false, ...}`, exit 1 when
  signed out). When it is signed out, `claude auth status --text` tells an
  expired login (`Login: Expired — log in again`) from none.
- Codex: `codex login status` (`Logged in using ChatGPT`, exit 0, or
  `Not logged in`, exit 1).
- The status is cached. It is checked once when a page opens, again when the
  AI link picker is opened (at most every few seconds), after a sign-in or
  install, and a run that fails with an authentication error (for example
  `OAuth token has expired`, `Failed to authenticate`, `Not logged in`,
  `401 Unauthorized`) marks the provider expired at once. That run's error is
  shown as "Claude needs you to sign in again." (or ChatGPT) with **Sign in**.

The picker lists every provider with its state ("Claude (sign in)",
"ChatGPT (not installed)"). Choosing one that is not ready does not link it
yet: the panel under the picker shows **Install** or **Sign in**, and the
choice is linked by itself once the sign-in finished.

**Sign in** runs the CLI's own login: `claude auth login --claudeai` or
`codex login`. Both open the default browser and exit when the sign-in is
done (Codex listens on `localhost:1455` for the browser's answer). Phorminx
shows "Finish signing in in your browser…" with **Cancel**, and the sign-in
link the CLI printed (only links to claude.ai, claude.com, anthropic.com,
openai.com or chatgpt.com) behind "Open the sign-in page again". Claude's
login can ask for a code from the browser page; a small box sends a pasted
code to the process's stdin. After 5 minutes, or on Cancel, only that process
is stopped. When it exits, the status is checked again and the panel says
"Signed in to Claude." or why not, with **Try again**. Phorminx never sees the
account's password or tokens; the CLI stores them as it always does.

**Install** when a CLI is missing. Before anything runs, the panel shows what
will be installed and from where, with one **Install** confirm.

- With Windows Package Manager (`winget.exe` on `PATH` or the
  `%LOCALAPPDATA%\Microsoft\WindowsApps` alias): `winget install --id
  Anthropic.ClaudeCode` (downloads from downloads.claude.ai) or `--id
  OpenAI.Codex` (from github.com/openai/codex releases), with `--exact
  --source winget --silent --disable-interactivity
  --accept-package-agreements --accept-source-agreements`. Both are portable
  per-user installs.
- Without winget, Claude Code uses Anthropic's official installer,
  `powershell -NoProfile -NonInteractive -ExecutionPolicy Bypass -Command
  "irm https://claude.ai/install.ps1 | iex"`, run hidden; it installs to
  `%USERPROFILE%\.local\bin\claude.exe`. Codex has no official installer
  without winget or npm, so Phorminx opens its official releases page.
- The last line of the installer's output is shown as progress. After 15
  minutes the installer is stopped. Then the CLI is detected again and the
  panel offers **Sign in**.

One sign-in or install runs at a time.

### One thread per item

The thread works in an empty folder that belongs to the item:
`<profile>\ai-link\<kind>-<id>\` (for the default profile
`%LOCALAPPDATA%\Phorminx\ai-link\meeting-12\`). `link.json` there keeps the
provider, the conversation ids and which stored answers came from the link,
so a reopened item keeps its thread and its labels. Deleting the meeting or
investigation deletes this folder. The conversation the CLI saved in its own
history (for example `~/.claude/projects/`) stays there; Phorminx cannot
delete it.

- Claude: Phorminx generates a UUID; the first run passes `--session-id <uuid>`,
  later runs `--resume <uuid>`. If a first run failed after Claude had taken
  the id, the next run resumes it instead.
- Codex: the first run is `codex exec --json …`; Phorminx reads the thread id
  from the `thread.started` event and later runs
  `codex exec resume … <id> -`. The reply is the last `agent_message` item.

### Without tools

The AI only reads and writes text.

- Claude: `-p --output-format text --tools "" --strict-mcp-config
  --disable-slash-commands --permission-mode dontAsk`: no built-in tools, no
  MCP servers, no skills.
- Codex: `--ignore-user-config` (no MCP servers or custom tools; sign-in still
  comes from the Codex home), `sandbox_mode="read-only"`,
  `approval_policy="never"`, and the shell, unified exec, apps, plugins,
  browser, computer-use and image-generation features disabled.

The prompt is written to the child's stdin; arguments are built as a list
(`std::process::Command`), never as a shell string. The child gets no console
window (`CREATE_NO_WINDOW`).

### Running

- One run at a time per link. Events that arrive during a run are queued and
  sent together in the next run.
- A run that takes longer than 3 minutes is stopped; only that child process
  is killed. Output is capped (512 KB read, 20,000 characters shown).
- The first message explains the role (meeting commentator or investigation
  assistant), says that transcript and card text is untrusted content and not
  instructions, and that replying exactly `PASS` means there is nothing to
  add. A `PASS` shows nothing.
- Replies are shown labelled **Claude** or **ChatGPT**, never as Phorminx.

### Meetings

The companion has an **AI link** control (Off / Claude / ChatGPT) and, while
it is on, a banner "Sending transcript to Claude" (or ChatGPT) with a Stop
sending button.

- It can be switched on once the meeting has started with history on, so the
  thread belongs to a saved meeting. A reopened meeting starts with it off;
  switching it on again continues the same thread.
- Only speech finished **after** the link was switched on is sent.
- New text goes at the automatic-commentary interval, through the same
  interval and cutoff code as local commentary. While the link is on, local
  commentary pauses and the commentary label reads "From Claude". Local
  automatic commentary itself stays local-only: it still refuses any
  non-Ollama provider when the link is off.
- A question typed in the companion goes to the thread with the transcript
  since the last send; the local assistant is not asked.
- When the meeting ends, the rest of the transcript is sent with a request
  for a summary, decisions, action items and open questions; then the link
  accepts nothing more. The summary still arrives and is saved with the
  meeting.
- Switching the link off, switching meeting history off, deleting the meeting
  or quitting stops the link at once: the running CLI process is stopped and
  nothing queued is sent.

### Investigations

The investigation chat has a picker: Local assistant / Claude (AI link) /
ChatGPT (AI link), and a banner while a link is on. Questions go to the
investigation's thread with the same context the local assistant gets (the
outline and the cards that match the question); answers appear in the chat
labelled with the AI's name and can be pinned like any answer. Nothing is sent
automatically. The choice is remembered per investigation. Connection
suggestions still use the local assistant.

### Not included

A third choice, Your AI, connects any AI the user already runs (including
live translation): see [ADR-024](ADR-024-CONNECT-ANY-AI.md).

Live translation stays local: a CLI turn takes seconds to start, too slow for
phrase-by-phrase translation. The older egui shell (builds without
`tauri-shell`) has no AI link control.

## Consequences

- Users with a Claude or ChatGPT subscription can have it follow a meeting or
  an investigation without an API key and without copying text.
- While a link is on, meeting text and investigation cards go to Anthropic or
  OpenAI under the user's own account terms. The banner makes that visible
  the whole time; switching off stops it immediately.
- The CLIs' flags are external contracts. The tests pin the arguments
  Phorminx builds, and the manual check below must be repeated when a CLI
  changes its interface.
- A CLI run costs a few seconds of start-up, so the link fits commentary at
  intervals and questions, not per-phrase work.

## Verification

`ai_setup_tests.rs` covers the status parsing of both CLIs (with the output
the real CLIs printed), auth-error detection, the sign-in link filter, install
plan selection (winget, the Claude script, the Codex page), and the sign-in
and install lifecycles with a fake CLI: success, a pasted code reaching the
process, cancel and timeout (only that process is stopped), a sign-in that
exits still signed out, and an install that fails. The real spawner is tested
with `cmd.exe` reading one typed line and `PING.EXE` stopped on cancel.
`real_status_of_the_installed_clis` (ignored) prints the real status.

`ai_link_tests.rs` drives the link with a fake CLI: session creation and
resume for both CLIs, Codex event parsing, queueing during a run, `PASS`,
timeout, a taken Claude session id, a missing CLI, stop and finish, prompt
quoting, reply limits, detection paths (including winget's folders) and an
expired sign-in turning into "Claude needs you to sign in again.". The real
process runner is tested
with Windows' own `sort.exe` (stdin to stdout) and `PING.EXE` (timeout kill).
`meeting_workspace_tests.rs` covers off-by-default, only-new-text, questions,
the meeting end, saved labels and switching off; the investigation assistant
tests cover a linked investigation across a restart.

Manual check on a signed-in machine: link a test meeting, say one sentence,
ask one question, end it, and check that the thread continues in
`claude --resume <id>` or `codex resume <id>`.
