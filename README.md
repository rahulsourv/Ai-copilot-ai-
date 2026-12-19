# AI Meeting Copilot

A Windows desktop overlay that listens to a meeting, writes down what both sides
say, and drafts an answer to the interviewer's question while they are still
finishing it.

The window is visible to you on the physical screen but absent from screen
capture — screen share, recording software and screenshots see the desktop
behind it.

Built with **Tauri 2** (Rust backend, React frontend). Runs on Windows 10 2004+.

---

## Contents

- [What it does](#what-it-does)
- [How it works](#how-it-works)
- [Tech stack](#tech-stack)
- [Engineering highlights](#engineering-highlights)
- [Getting started](#getting-started)
- [Hotkeys](#hotkeys)
- [Project layout](#project-layout)
- [API surface](#api-surface)
- [Deeper documentation](#deeper-documentation)
- [Limits and honesty](#limits-and-honesty)

---

## What it does

| | |
| --- | --- |
| **Hears both sides** | Captures the meeting audio *and* your microphone as two separate streams, so it always knows who said what. No "share your screen" prompt, no bot joining the call. |
| **Live transcript** | Both sides are transcribed as they speak and shown in the overlay, labelled by speaker. |
| **Answers on its own** | When the interviewer asks something, the answer starts appearing within a second or so, streamed word by word. You can also press a key to answer their last sentence manually, or type your own question. |
| **Knows your background** | Upload your resume once. It is distilled into a short profile card that is sent with every answer, so replies are grounded in your actual experience rather than generic advice. |
| **Stays out of the recording** | Excluded from screen capture at the OS level, kept out of Alt-Tab, and it never steals keyboard focus from the meeting window. |
| **Stays out of the way** | Click-through by default — your clicks pass to the app underneath. One hotkey makes it interactive when you need to type. |
| **Practice mode** | A built-in coach chat lets you rehearse against your own resume before the interview. |

---

## How it works

### The flow, end to end

```mermaid
flowchart TD
    A["🔊 Meeting audio<br/>(speakers)"] -->|WASAPI loopback| C
    B["🎤 Your microphone"] -->|WASAPI capture| C

    C["Audio layer<br/>two separate 16 kHz mono streams"] --> D

    D["Speech-to-text<br/>Gemini Live · one socket per speaker"] --> E

    E["Committed transcript line<br/>tagged them / me"] --> F
    E --> G["📺 Overlay transcript"]

    F{"Local check:<br/>is this a question?"}
    F -->|no| H["Kept as context<br/>(last 12 lines)"]
    F -->|yes| I["Wait 700 ms<br/>in case more is coming"]

    I --> J["Build the prompt:<br/>profile card + recent context + question"]
    J --> K["Gemini Flash<br/>streaming, low thinking"]
    K -->|token by token| L["📺 Answer panel"]
```

### In plain English

1. **Two microphones, in effect.** Windows lets you record the audio *going to*
   your speakers ("loopback"). That is the interviewer. Your own mic is recorded
   separately. Because they never get mixed together, the app can always tell
   the two apart — and mixing them would throw that away permanently.

2. **Both streams are transcribed live.** Each one gets its own connection to
   Google's live transcription model. Finished sentences are "committed" and
   appear in the transcript, tagged with who said them.

3. **Every line from the interviewer is checked — locally.** A small amount of
   Rust decides whether the line looks like a question. This deliberately does
   *not* ask an AI model, because asking a model whether to ask a model would
   double the delay that matters most.

4. **Short pause to let them finish.** Questions often arrive as two or three
   fragments: *"So my next question is."* / *"How would you scale this?"*
   The app waits 700 ms after the interviewer stops, merges what it has, and
   only then sends one request.

5. **The answer streams back.** The prompt carries your profile card, the last
   twelve lines of conversation, and the question. Words appear in the overlay
   as they arrive, so the first sentence is readable long before the last one is
   written.

6. **Nothing waits in a queue.** If the interviewer asks something new while an
   answer is still being written, the old request is cancelled immediately.
   A stale answer is worse than no answer.

---

## Tech stack

| Layer | Choice | Why |
| --- | --- | --- |
| **Shell** | Tauri 2 | Native Windows APIs from Rust, a web UI for the front, and a ~3 MB installer instead of Electron's ~100 MB. |
| **Backend** | Rust | Audio capture and window hardening both need direct Win32 calls. |
| **Frontend** | React 19 + Vite 7 | Two windows — the overlay and settings — served from one bundle. |
| **Audio** | WASAPI (`wasapi` crate) | Loopback capture of system audio with no mic permission and no device picker. |
| **Window control** | `windows` crate (Win32) | `SetWindowDisplayAffinity`, extended window styles, focus behaviour. |
| **Speech-to-text** | Gemini Live over WebSocket | Same API key as the answer path, so the app needs one key, not two. |
| **Answers** | Gemini Flash over HTTP streaming | Streaming is what makes it usable; low "thinking" is the biggest speed lever. |
| **Networking** | `tokio` · `tokio-tungstenite` · `reqwest` · `rustls` | Async runtime, WebSockets, HTTP, TLS without OpenSSL. |
| **Packaging** | NSIS installer, per-user install | No admin rights needed to install. |

**Fallbacks.** Deepgram Nova-3 can take over transcription if a key is present.
A fully offline mode using local whisper.cpp exists behind a build flag — no
audio leaves the machine at all, at the cost of speed.

---

## Engineering highlights

The parts that took real work, and what the problem actually was.

**Keeping the two speakers apart.**
The obvious design mixes meeting audio and mic audio into one stream and sends
that to transcription. It is also unrecoverable: once mixed, no amount of later
processing tells you reliably who spoke. The audio layer keeps two buffers and
lets each consumer decide — Gemini opens one connection per speaker, Deepgram
takes them interleaved as stereo and returns a transcript per channel.

**Latency, treated as a feature.**
The whole product fails if the answer arrives after the silence gets awkward.
Four separate decisions exist only to protect that:
question detection runs locally instead of costing a round trip;
model "thinking" is pinned low, which moves time-to-first-token more than
anything else; a new question cancels the one in flight rather than queueing;
and a model that returns *overloaded* is remembered as demoted for five minutes,
so only the first question during an outage pays for a failed request.

**Fighting the windowing layer.**
Tauri's underlying window library recomputes Windows' extended style flags on
almost every window call, silently dropping any flag it does not know about —
which includes every one this app sets. Anything applied before `show()` is
lost. The fix is to re-apply the hardening *after* every operation that touches
the window, and then to **read the flags back** and report what actually stuck,
rather than trusting that the call worked. The overlay tells you honestly
whether it is hidden or not.

**Failing loudly in the right places.**
Two failures here are invisible if you let them be. TLS was one: the crypto
library refuses to pick a provider when several are available, and the failure
surfaces as a panic on the first network call rather than at startup, so it is
installed explicitly during boot. Killing the app with the quit hotkey was
another: it bypassed the normal stop path and left the debug audio file with a
corrupt header, so shutdown is now handled on the exit event.

**A key management path that survives shipping.**
The app originally read its key from a `.env` file next to the source — fine
while you own the checkout, useless once it is an installer. Keys and profile
now live in the user's `%APPDATA%`, written from the settings window, with the
old environment and `.env` lookups kept as lower-priority fallbacks so an
existing developer setup keeps working untouched. A pasted key is verified
against Google *before* it is saved, so a truncated paste fails at paste time
instead of mid-interview.

**Narrow trust boundaries.**
The settings window can ask the OS to open a link, but the command accepts only
two specific URLs and refuses everything else — a link is never taken on trust
from page content. Resume uploads are size-capped and type-checked before any
bytes reach a model.

---

## Getting started

**You need:** Windows 10 (build 2004) or newer, Node 18+, and Rust.

```bash
npm install
npm run tauri dev
```

On first run — any run with no key saved — the settings window opens by itself.
Paste a Gemini API key. Get one free at
[aistudio.google.com/apikey](https://aistudio.google.com/apikey).

One key covers both jobs: live transcription and answers.

Then, in the settings window:

1. **Key tab** — paste the key. It is checked against Google before it is saved.
2. **Profile tab** — upload your resume (PDF, `.txt` or `.md`). It is read once
   and distilled into a short profile card. Edit that card by hand; extraction
   is a starting point, not the last word.
3. **Coach tab** — optional. Rehearse against your own history, and save any
   good line as a fact for later.

Close settings. The overlay parks itself top-right, click-through, with no
taskbar button and no tray icon. `Ctrl Shift Q` is the way out.

### Where your key lives

Keys are looked up in this order, first hit wins:

1. `settings.json` in `%APPDATA%\com.rahul.ai-meeting-copilot\` — what the
   settings window writes, and the only one a shipped install has
2. the process environment
3. `.env` at the project root (gitignored — see `.env.example`)

The last two exist so a developer's existing `GEMINI_API_KEY` keeps working.
Nothing in a packaged build depends on them.

### Building an installer

```bash
npm run tauri build
```

Output: `src-tauri/target/release/bundle/nsis/ai-meeting-copilot_0.1.0_x64-setup.exe`

---

## Hotkeys

Global — they work while the meeting window has focus.

| | |
| --- | --- |
| `Ctrl Shift \` | hide / show |
| `Ctrl Shift Space` | click-through ↔ interactive |
| `Ctrl Shift L` | start / stop listening |
| `Ctrl Shift A` | answer the last thing the interviewer said |
| `Ctrl Shift S` | stop the answer being written |
| `Ctrl Shift Enter` | show, go interactive, focus the composer |
| `Ctrl Shift ← → ↑ ↓` | move the overlay |
| `Ctrl Shift ,` | settings: key, resume, profile |
| `Ctrl Shift Q` | quit |

Drag the title bar to move it, drag any edge or bottom corner to resize. Both
need interactive mode.

---

## Project layout

```
src/
  main.jsx               window label picks the root component: overlay or setup
  App.jsx                overlay UI: answer panel, transcript, meters, composer
  App.css                transparent-window styling
  Setup.jsx              settings window: key, resume/profile, coach chat
  Setup.css              opaque-window styling, overriding App.css for setup

src-tauri/src/
  lib.rs                 window lifecycle, global shortcuts, command registry
  stealth.rs             capture exclusion + style hardening, with read-back
  audio.rs               WASAPI capture, device selection, WAV writer
  settings.rs            persisted keys and profile in %APPDATA%
  profile.rs             resume extraction and the coach chat
  config.rs              environment and .env lookup (the fallback tiers)
  transcribe/
    mod.rs               engine selection; every line commits through publish()
    gemini.rs            Gemini Live API, one connection per speaker
    deepgram.rs          Nova-3 streaming client (fallback)
    whisper.rs           local whisper.cpp (build feature: local-whisper)
    segmenter.rs         silence-based utterance splitting (whisper only)
  assistant/
    mod.rs               question settling, answer streaming, commands
    prompt.rs            question detection and the system instruction
```

---

## API surface

The frontend never touches the OS or the network directly. It calls named
commands, and listens for named events.

**Commands** — `stealth_status`, `set_interactive`, `quit`, `open_settings`,
`close_settings`, `open_url`, `settings_view`, `save_gemini_key`,
`save_deepgram_key`, `clear_gemini_key`, `set_default_language`, `save_profile`,
`clear_profile`, `import_resume`, `profile_chat`, `add_fact`, `start_listening`,
`stop_listening`, `listening_status`, `list_capture_devices`,
`start_transcribing`, `stop_transcribing`, `transcription_status`, `ask`,
`answer_last`, `stop_answer`, `set_auto_answer`, `assistant_status`,
`clear_context`.

**Events** — `overlay:visibility`, `overlay:interactive`, `overlay:ask`,
`overlay:toggle-listening`, `overlay:stop-answer`, `audio:state`, `audio:level`,
`audio:error`, `audio:silent`, `transcript:segment`, `transcript:partial`,
`transcript:state`, `transcript:error`, `answer:start`, `answer:delta`,
`answer:model`, `answer:done`, `answer:error`.

---

## Deeper documentation

Each of these covers one subsystem, including the failures that shaped it.

- [docs/stealth.md](docs/stealth.md) — capture exclusion, window styles, and
  what it does **not** cover
- [docs/audio.md](docs/audio.md) — WASAPI loopback, device selection, resampling
- [docs/transcription.md](docs/transcription.md) — the three engines and how
  lines get committed
- [docs/answers.md](docs/answers.md) — question detection, settling, streaming,
  model fallback

### Gotchas that cost real time

- **`tauri dev` does not restart on `.env` changes**, only on Rust changes. A
  stale process keeps using the key it started with, which looks exactly like a
  bad key. Restart before concluding anything about a key.
- **rustls picks no crypto provider by default** when several are available, and
  it fails as a panic on the first TLS handshake rather than at startup.
- **The window library rewrites extended styles on every window call**, dropping
  what it does not recognise. Anything set before `show()` is lost.

---

## Limits and honesty

**Capture exclusion is a compositor feature, not invisibility.** It stops
software that reads the framebuffer. It does not stop a phone camera pointed at
your screen, a second person in the room, eye-tracking, or a proctoring tool
that watches process names rather than pixels. It is not covert, and it is not
designed to defeat monitoring software. Read
[the limits](docs/stealth.md#what-this-does-not-cover) before relying on it for
anything that matters.

**Your audio goes to Google.** Both transcription and answers use the Gemini
API with your own key. The offline whisper build exists for when that is not
acceptable.

### Not built yet

1. **Acoustic echo cancellation**, so speakers bleeding into the mic stop
   producing duplicate lines attributed to you.
2. **Transcript persistence** — everything is in memory and dies with the app.
3. **Hotkey remapping and opacity** — settings covers keys, resume and profile;
   the shortcuts and the overlay's look are still hard-coded.
