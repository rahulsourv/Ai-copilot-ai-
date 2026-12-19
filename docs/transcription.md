# Transcribing

Three engines, picked by whichever key is present. Whichever one runs, committed
lines funnel through `transcribe::publish`, which numbers them, emits
`transcript:segment`, and hands them to [the assistant](answers.md) — so
question detection is wired up once rather than in each engine.

## Gemini live (default)

`gemini-3.5-transcribe-live` over `BidiGenerateContent`, at
[`transcribe/gemini.rs`](../src-tauri/src/transcribe/gemini.rs). Needs
`GEMINI_API_KEY`, the same key the answer path uses.

The Live API takes **mono** 16 kHz PCM, so there is no multichannel mode to lean
on for speaker attribution. Each source gets its own connection instead —
loopback on one, microphone on another, both labelled where they are opened.

That is the more robust arrangement anyway. Two connections have nothing to
synchronise: a source that goes quiet simply sends nothing, where the stereo
path has to take the shorter of two buffers and can stall on an empty one.

Audio goes up in 100 ms chunks as base64 in `realtimeInput.audio`. Results come
back as `interimInputTranscription` (speculative, replaced as the guess
improves) and `inputTranscription` (settled, on a pause). The overlay shows
interims as ghost text, one line per speaker, and commits on the settled one.

Connections are reconnected across drops — the server sends `goAway` before
rotating a long-lived one, and a meeting outlives any single connection. An
auth failure short-circuits the retry loop, because it will never fix itself.

## Deepgram nova-3 (fallback)

Used when `GEMINI_API_KEY` is absent and `DEEPGRAM_API_KEY` is set. One
WebSocket carries both sources interleaved as stereo with `multichannel=true`,
so Deepgram returns a transcript per channel and each result carries a
`channel_index` — 0 is loopback, 1 is your mic. Lines arrive already attributed.

Each channel finalises on its own schedule and gets its own in-progress buffer;
sharing one would splice two speakers into a single line whenever they talk over
each other. Deepgram does its own endpointing, so this path does not pre-segment
the audio — chopping it ourselves would fight Deepgram's utterance detection and
lose the cross-boundary context it uses for punctuation.

`smart_format` is what rewrites "fifteen percent" as "15%".

## Local whisper.cpp

[`transcribe/whisper.rs`](../src-tauri/src/transcribe/whisper.rs) runs
whisper.cpp in-process, so nothing leaves the machine. It is behind the
`local-whisper` feature and off by default, because `whisper-rs-sys` runs
bindgen (needs an LLVM/libclang install) and its pre-generated bindings fail
layout assertions against its own vendored whisper.cpp. To use it:

```bash
winget install LLVM.LLVM
npm run fetch:model
cargo build --manifest-path src-tauri/Cargo.toml --features local-whisper
```

Whisper transcribes a buffer in one shot rather than streaming, so that path
needs audio pre-split into utterances.
[`transcribe/segmenter.rs`](../src-tauri/src/transcribe/segmenter.rs) cuts on
silence, keeping the trailing pause in each segment because whisper drops the
last word when the audio ends flush. The streaming engines bypass it entirely.

## Verifying it

```bash
npm run verify:transcribe
```

Text-to-speech plays two known sentences through the speakers, loopback picks
them up, and the transcriber turns them back into text — a closed loop over
every stage:

```
The quarterly revenue forecast shows fifteen percent growth in the northern region.
Can you walk me through the migration timeline before we decide?

[transcript] The quarterly revenue forecast shows 15% growth in the Northern Region.
[transcript] Can you walk me through the migration timeline before we decide?
```

Two lines rather than one run-on, so utterance splitting works.

Note this exercises the **loopback** side only. It cannot tell you whether your
microphone is being transcribed, because it never speaks into one — for that,
check that the mic meter moves and that `capture.wav` has audio on the right
channel. See [the device notes](audio.md#picking-the-microphone).
