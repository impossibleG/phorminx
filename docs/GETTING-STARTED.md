# Getting started

Phorminx targets Windows 10/11 x64. It is alpha software; recognition accuracy,
latency, and compatibility depend on the device, audio source, and model.

Download the latest installer from
[GitHub Releases](https://github.com/impossibleG/phorminx/releases/latest), or
build from source using the [development guide](DEVELOPMENT.md).
Speech models and Vosk runtime assets are separate downloads and are not
included in this source repository. Configure them in the application's setup
and model screens. Ollama is optional; dictation can run without AI formatting.

## Installer and guided setup

The branded installer opens Phorminx's setup window after installation. Choose
**Prepare everything** to install the local starter bundle without a terminal,
or review individual repair steps. Progress and errors appear in Phorminx; a
safe stop finishes the current step first. Use **Prepare Phorminx** in the Start
menu to retry. Silent updates skip this onboarding. Setup preserves existing
settings and saved text.

## Starter bundle from PowerShell

For an already installed app, an English starter bundle can be downloaded and
configured automatically. Close Phorminx (including its tray icon), then run
this from the repository folder in **64-bit PowerShell as your normal user**:

```powershell
powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\scripts\Initialize-Phorminx.ps1
```

The script downloads Vosk's English model/runtime, Whisper base.en, installs
Ollama and the Vulkan runtime if missing, and pulls `qwen2.5:1.5b` for formatting
and `nomic-embed-text` for semantic search. Allow several GB of free disk space
and time for downloads. Windows may request administrator approval for Vulkan.
The speech assets are hash-verified and installers are publisher-verified.
On a fresh installation it configures Accurate mode, custom two-pass formatting,
and local semantic search. Existing settings and saved text are preserved; existing
installations may need to select the downloaded models in Settings/Models.
The script can be rerun after a failed download. Add `-Plan` to preview its scope
without changing anything. It is also standalone: the script file can be shared
alongside the app installer, without requiring a repository checkout.

This does **not** install Phorminx itself, source-build tools, or GPU drivers.
Vulkan acceleration needs a compatible GPU/vendor driver; installing the Vulkan
runtime alone does not establish GPU compatibility. This starter downloads
English models, not every available language or model variant.

## First dictation and next steps

The default `Ctrl+Alt+Space` shortcut opens the P launcher. Choose Dictate, speak,
then press the shortcut again to finish. Settings provides shortcut and
appearance preferences. Meetings and Actions have their own workspaces.

Models also offers curated English Vosk choices ranging from a small download to
multi-gigabyte models. Downloads do not switch the active model: explicitly choose
**Use for English Instant** after setup. Native validation runs in the background.
Larger models require more memory and are not guaranteed to improve every voice.
Dual-source meetings run two recognizers; headphones help avoid speaker audio
being transcribed a second time through the microphone. Meeting settings save
the input and output devices separately for the next session. A configured,
installed small local fallback model may retry a failed assistant response once;
assistant failure never ends capture.

## AI link: Claude or ChatGPT for one meeting or investigation

A meeting or an investigation can get its own conversation in Claude or
ChatGPT, which Phorminx wakes when something happens. It is off until you
switch it on, and it is never needed: the local assistant keeps working
without it.

What you need: a Claude account (for Claude) or a ChatGPT account (for
ChatGPT). Phorminx talks to them through **Claude Code** or the **Codex
CLI**, because the plain claude.ai and ChatGPT chat apps cannot be woken by
another app. **You do not need a terminal** for any of this:

- If the tool is missing, the picker says "(not installed)". Choose it anyway
  and select **Install**: Phorminx shows what it will install and from where
  (Windows Package Manager, or Anthropic's official installer), and installs
  it in the background after you confirm.
- If you are not signed in, or your sign-in ran out, the picker says
  "(sign in)" and Phorminx shows **Sign in**. Your browser opens the Claude or
  ChatGPT sign-in page; sign in there and come back. Phorminx says "Signed in
  to Claude" and switches the link on. If the page shows a code, paste it in
  the box Phorminx shows. **Cancel** stops the sign-in.
- If a sign-in runs out while the link is on, Phorminx says "Claude needs you
  to sign in again." with the same **Sign in** button.

The Claude desktop app already includes Claude Code, and the ChatGPT Codex
app includes the Codex CLI; Phorminx finds those copies too.

- **Meetings**: start the meeting, then choose **AI link → Claude** (or
  ChatGPT) in the companion. A banner says "Sending transcript to Claude"
  while it is on. Speech finished after you switched it on is sent at the
  commentary interval, your typed questions go to the same conversation, and
  when the meeting ends it is asked for a summary, decisions and action items.
  Its replies appear in the Assistant pane labelled Claude or ChatGPT. Choose
  **Off** or **Stop sending** to stop at once. Each meeting starts with the
  link off; switching it on again later continues the same conversation.
- **Investigations**: in the chat, change **Local assistant** to **Claude (AI
  link)** or **ChatGPT (AI link)**. Your questions, with the investigation's
  matching cards, go to that investigation's own conversation. Nothing is sent
  until you ask.

The AI runs without tools: it cannot read your files, run commands or browse.
Audio, recognition and storage stay on your computer, but while a link is on
the text it sends goes to Anthropic or OpenAI under your account's terms.
Translation is not sent; it stays local. Details:
[ADR-023](ADR-023-AI-LINK.md).

### Your AI: connect any AI you already use

The third choice in the AI link picker, **Your AI**, works with any AI that
can run commands on this computer: Claude Code in a project you already have
open, the Codex app, Cursor, Gemini CLI and others. Phorminx does not start
it; you connect it once and it keeps listening.

1. Choose **Your AI** in the companion's AI link, in an investigation's chat,
   or as **Translated by** in Meeting settings → Live translation.
2. Select **Copy instructions** and paste the text into your AI. It reads
   Phorminx's short guide and connects by itself. Phorminx shows "Waiting for
   it to connect…", then "<name> is connected", and switches the link on.
3. From then on it works like the Claude and ChatGPT links: transcript,
   questions and the meeting-end summary go to it, and its answers appear
   labelled with the name it chose. As the translator, it receives the
   phrases in small numbered batches.

It only listens on this computer, at an address with a secret in it, and
only while Phorminx is open. **Disconnect** forgets the AI; **Turn off**
closes the address. If your AI's session ends, paste the instructions again.
Text you send to it goes wherever that AI runs. Plain chat apps such as
claude.ai or ChatGPT on the web cannot connect, because they cannot reach
your computer. Details: [ADR-024](ADR-024-CONNECT-ANY-AI.md).
