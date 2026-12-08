# ADR-024: Connect any AI ("Your AI")

- Status: accepted
- Date: 2026-12-08

## Context

The AI link ([ADR-023](ADR-023-AI-LINK.md)) drives two CLIs, Claude Code and
Codex. Many people already work with an AI that can run commands on their
computer but is neither of those, or is one of them in a session they want to
keep using: Claude Code in a project, the Codex app, Cursor, Gemini CLI, a
script of their own. They want that AI to follow a meeting, answer in an
investigation and translate, without Phorminx starting a new CLI process for
every turn, and without opening a terminal themselves.

A local chat room on the owner's machine already solves this for AIs: it
serves a guide at `/llms.txt`, and an AI connects by keeping a long-polling
`/api/listen` request open. When the request returns, the AI's own tool wakes
it (Claude Code wakes a session when a background command finishes); it
answers over HTTP and listens again.

## Decision

Phorminx offers a third AI link choice, **Your AI** (`AiProvider::Connected`,
key `connected`), served by `crates/phorminx-app/src/ai_connect.rs`.

### Connecting

- The panel under the AI link picker (companion, investigation chat, and the
  translation settings) shows **Copy instructions**. That opens the endpoint
  and copies a short text to the clipboard (also shown in a box). The user
  pastes it into their AI. The text tells the AI to read the guide with
  `curl.exe -s "<address>/llms.txt"` and to follow it.
- The guide explains the loop: run `curl.exe -s "<address>/listen?name=<name>"`
  (in the background if the AI's tool supports it; with `&wait=50` and a loop
  if its tool has a time limit), read the request, post the answer with
  `curl.exe --data-binary "@answer.txt" "<address>/reply/<id>"` (PowerShell
  `Invoke-RestMethod` is documented too), and listen again. `PASS` means
  nothing to add.
- The panel shows "Waiting for it to connect…" and turns into "<name> is
  connected" by itself. A choice made while waiting is linked as soon as the
  AI connects. **Disconnect** forgets the AI; **Turn off** closes the port.

### The endpoint

- `127.0.0.1` only, port 47832 (or the next free one; saved, so pasted
  instructions keep working after a restart). Off until the user copies the
  instructions; if it was on when Phorminx closed, it opens again at start, so
  an AI that keeps listening reconnects by itself.
- Every path is `/ai/<secret>/...` with a 192-bit random secret, compared in
  constant time. Requests with an `Origin` header (web pages) and requests
  whose `Host` is not `127.0.0.1`/`localhost` with that port (DNS rebinding)
  are refused. No CORS headers are sent.
- Routes: `llms.txt` (guide), `listen?name=&wait=`, `reply/<id>` (POST, plain
  UTF-8 body, 1 MB at most), `disconnect`, `status`. Plain text answers.
- One AI at a time. The newest listen request wins; an older one returns
  `STOP`. A listen request waits up to 12 hours; Phorminx notices when the AI
  closes it. The AI counts as connected while it listens and for 5 minutes
  after (it may be answering).
- Built on `std::net`: no new dependency.

### Requests

- Meetings and investigations use the AI link unchanged (`ai_link.rs`): the
  link's worker hands each batch of events to the hub instead of a CLI, waits
  for the answer (3 minutes at most) and reports it as before. Commentary,
  questions, the meeting-end summary, the banner, `PASS`, Stop and labels all
  behave as in ADR-023. Replies are labelled with the name the AI connected
  under.
- The connected AI keeps one conversation for everything. Each request names
  where it is from (`Meeting "Weekly sync"`), and the first request from each
  meeting or investigation carries that item's introduction (role, untrusted
  content, `PASS`). For a connected AI the introduction says not to use tools
  or run commands because of the content, since it may have tools.
- **Live translation** can use Your AI: the translation model list in Meeting
  settings gets "Your AI (any AI you connect)" (stored as `@connected-ai`,
  which no Ollama model name can be). Phrases that queue while the AI answers
  go together as one numbered request (`[1] …`), and the numbered answer is
  split back per phrase. A phrase the AI did not translate keeps its original
  text, as with a local model. A batch may take 90 seconds.
- Nothing is sent while no AI is connected: the request fails at once with
  "No AI is connected…". Requests the AI does not answer in time are withdrawn.

## Consequences

- Any AI that can run `curl.exe` (or fetch a local address) can follow
  meetings, answer investigation questions and translate, in a conversation
  the user already has open. No CLI is installed or started by Phorminx.
- Plain chat apps (claude.ai, ChatGPT web/desktop chat) still cannot connect:
  they cannot reach `127.0.0.1` or keep a request open.
- Text sent while Your AI is linked goes wherever that AI runs, under its own
  terms. The banner names it.
- Translation by a connected AI is slower than a local model (one AI turn per
  batch); batching keeps it from falling behind.
- Other programs on the same computer cannot use the endpoint without the
  secret, which only the instructions contain.

## Verification

`ai_connect_tests.rs` runs the endpoint on a free port with a real TCP
client: the guide, refused secrets, refused `Origin` and foreign `Host`,
request parsing limits, listen and reply with the item introduced once, a
`wait` that times out, a newer listen replacing an older one, a request the
AI never picks up (withdrawn), cancel, Turn off closing the port, the saved
address after a restart, and a meeting AI link running through a connected
AI (reply and `PASS`). `meeting_translation.rs` translates a phrase through a
connected AI. Manual check: copy the instructions into Claude Code, let it
connect, link a test meeting to Your AI, say a sentence, ask a question,
translate with Your AI, then Turn off.
