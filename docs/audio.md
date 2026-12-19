# Hearing the meeting

`Ctrl Shift L` starts two independent WASAPI streams:

| | endpoint | hears |
| --- | --- | --- |
| **them** | render, opened for capture (loopback) | the remote participants |
| **me** | a capture endpoint | your microphone |

Loopback taps whatever is played to your speakers, so it hears the far side
without touching the mic and without any picker dialog. The trick is that you
take the *output* device and initialise it for capture:

```rust
let device = enumerator.get_default_device(&Direction::Render)?;
let mut client = device.get_iaudioclient()?;
client.initialize_client(&format, &Direction::Capture, &mode)?;
```

That `Render` + `Capture` combination is what makes the `wasapi` crate set
`AUDCLNT_STREAMFLAGS_LOOPBACK`. See
[`src-tauri/src/audio.rs`](../src-tauri/src/audio.rs).

Both sources are normalised to **16 kHz mono f32** and kept in *separate*
buffers, so each side of the conversation stays independently addressable.
Mixing to mono in the capture layer would throw speaker attribution away
permanently.

## Picking the microphone

The mic is whichever capture endpoint you choose in the overlay, defaulting to
the Windows default. **The default is often the wrong one.** A typical machine
has several virtual capture endpoints — Steam Streaming Microphone, NVIDIA
Virtual Audio, a Bluetooth headset that is paired but not connected — and
Windows will happily hand one out. They open without error and then deliver
digital silence forever, which is indistinguishable from a quiet room until you
notice the transcript only ever has one speaker in it.

So a source that opens but stays below −66 dBFS for six seconds raises
`audio:silent`, and the overlay says which device is dead and offers the list to
pick from. `list_capture_devices` enumerates active endpoints; passing
`micDevice` to `start_listening` opens that one by name instead of the default.

The mic is optional in the other direction too: if Windows privacy settings
block it or no device is present, capture continues with loopback alone and the
UI shows the reason instead of failing outright.

## How the two streams are consumed

Two consumers read the buffers differently:

- **`take_source`** drains one buffer alone. This is the Gemini path, which
  opens a connection per source. Nothing couples the two, so a silent mic cannot
  hold back loopback.
- **`take_stereo`** interleaves them — them on the left, you on the right — for
  Deepgram, whose `multichannel=true` returns a transcript per channel.

The stereo path has to decide every tick how many frames to take from each
buffer. While both sources are live it takes the *shorter* of the two so the
channels stay sample-aligned with no padding at all; only a source that has
produced nothing for 400 ms is treated as idle and zero-filled.

That distinction is not cosmetic. An earlier version took a fixed frame count
every tick and padded whichever source was mid-burst, which punched small holes
in live speech — the recogniser turned *"fifteen percent growth in the northern
region"* into *"15% growth region"*. Padding only genuinely idle sources
restored the full sentence.

It is also why the per-source path exists. Taking the shorter of two buffers
means an empty one produces zero frames, so a mic that opens but never delivers
can stall the whole stereo stream, and the debug WAV — which pairs the two the
same way — stays at 44 bytes of header with no data at all.

## Two clocks that drift

Two devices means two independent clocks. Both paths correct for it the same
way: if one source runs more than a second ahead, its oldest audio is dropped
rather than letting the sides drift apart without bound.

## Levels: clipping matters more than loudness

Each `audio:level` event carries rms, peak, and a count of samples that hit the
rail. Clipping is the one capture fault that silently wrecks recognition —
saturated speech makes the recogniser drop words — and it is invisible on a
level meter, which just shows "loud". Windows mic boost produces it routinely.
Sustained clipping turns the meter amber and raises a notice.

## Echo: your mic hears your speakers

Without headphones the mic picks up the remote side coming out of your speakers,
so their words can land on **both** channels and get attributed to you. A test
recording shows it plainly — loopback sound at −13.6 dBFS also appears on the
mic channel at −18.2 dBFS.

Headphones remove the problem entirely. The real fix is acoustic echo
cancellation, using the render endpoint as the reference signal; the `wasapi`
crate supports it (see its `aec.rs` example) and it is not wired up here yet.

## Verifying it

```bash
npm run verify:audio
```

With the app running, this drives the real `Ctrl Shift L` hotkey with
synthesised input, plays a known system sound, stops capture, and measures each
channel of the stereo WAV the app wrote to
`%TEMP%\ai-meeting-copilot\capture.wav`:

```
  format    : 16000 Hz, 2 ch, 16-bit
  duration  : 3.92 s (62,689 frames)
  them (loopback) : peak   6831 ( -13.6 dBFS)  rms 962.3
  me (microphone) : peak   4050 ( -18.2 dBFS)  rms 1,028.5
```

An all-zero result means capture ran but nothing was playing — a different
failure from capture not running at all, and the script says which. A file of
exactly 44 bytes means the writer never emitted a frame, which means one of the
two sources delivered nothing.

Note the script uses `keybd_event` rather than `SendKeys`: `SendKeys` posts
window messages, which never reach `RegisterHotKey`.
