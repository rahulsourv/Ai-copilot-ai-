import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { getCurrentWindow } from "@tauri-apps/api/window";
import "./App.css";

// The handful a first-time user needs, in plain words. The rest (move, stop,
// quit) live on the settings window rather than crowding this one.
const HOTKEYS = [
  ["Ctrl ⇧ L", "Start or stop listening"],
  ["Ctrl ⇧ E", "Read my screen and answer"],
  ["Ctrl ⇧ A", "Answer the last question again"],
  ["Ctrl ⇧ G", "Group discussion mode on / off"],
  ["Ctrl ⇧ Space", "Unlock the panel to type or click"],
  ["Ctrl ⇧ \\", "Hide or show this panel"],
];

/// Map an RMS amplitude onto a -60..0 dBFS bar. A linear bar spends almost all
/// its range on levels too loud to occur in speech and looks dead otherwise.
// Per-viewer layout preferences. Storage can be unavailable or throw, and
// the overlay must still work without it.
function readStored(key, fallback) {
  try {
    return window.localStorage.getItem(key) ?? fallback;
  } catch {
    return fallback;
  }
}

function writeStored(key, value) {
  try {
    window.localStorage.setItem(key, value);
  } catch {
    // Not worth surfacing: the layout just will not be remembered.
  }
}

// Never so small the panel is useless, never so big it buries the answer.
function clampTranscript(px) {
  const max = Math.max(80, Math.round(window.innerHeight * 0.6));
  if (!Number.isFinite(px)) return 96;
  return Math.min(max, Math.max(40, Math.round(px)));
}

// "/gd Is AI a threat?" -> "Is AI a threat?"; "/gd" -> "".
function gdTopic(question) {
  return (question || "").replace(/^\s*\/gd:?/i, "").trim();
}

function meterWidth(rms) {
  if (!rms || rms <= 0) return 0;
  const db = 20 * Math.log10(rms);
  return Math.max(0, Math.min(1, (db + 60) / 60));
}

function formatDuration(seconds) {
  const total = Math.floor(seconds);
  const mins = String(Math.floor(total / 60)).padStart(2, "0");
  const secs = String(total % 60).padStart(2, "0");
  return `${mins}:${secs}`;
}

/// Split a streaming answer into prose and fenced code.
///
/// Runs on partial text, so the last fence is usually still open — an unclosed
/// block is treated as code that simply has not finished arriving, otherwise
/// every code answer would flicker between prose and code as it streams.
function parseBlocks(text) {
  const blocks = [];
  const pattern = /```([a-zA-Z0-9+#]*)\n?([\s\S]*?)(?:```|$)/g;
  let cursor = 0;
  let match;

  while ((match = pattern.exec(text)) !== null) {
    if (match.index > cursor) {
      blocks.push({ type: "prose", text: text.slice(cursor, match.index) });
    }
    blocks.push({ type: "code", lang: match[1] || "", text: match[2] });
    cursor = pattern.lastIndex;
  }
  if (cursor < text.length) {
    blocks.push({ type: "prose", text: text.slice(cursor) });
  }
  return blocks.filter((b) => b.text.trim().length > 0);
}

/// "qwen3-vl:4b-instruct" -> "Qwen3-VL 4B", "gemini-3.7-flash" -> "Gemini 3.7
/// Flash": the engine line is read at a glance, not parsed.
function prettyModel(name) {
  if (!name) return "not set up";
  const qwen = name.match(/^qwen3-vl:(\d+b)/i);
  if (qwen) return `Qwen3-VL ${qwen[1].toUpperCase()}`;
  if (/^gemini-/i.test(name)) {
    return name
      .split("-")
      .map((word) => word.charAt(0).toUpperCase() + word.slice(1))
      .join(" ");
  }
  return name.replace(/:latest$/, "");
}

function prettyEngine(name) {
  if (!name) return "not set up";
  if (/^gemini/i.test(name)) return "Gemini";
  if (/^deepgram/i.test(name)) return "Deepgram Nova-3";
  if (/whisper/i.test(name)) return "Whisper (on this laptop)";
  return name;
}

// Named so a fallback is visible: if the preferred model is overloaded the
// answer still arrives, and the user should know it came from elsewhere.
const PREFERRED_MODEL = "gemini-3.7-flash";

function Answer({ answer }) {
  const blocks = useMemo(() => parseBlocks(answer.text), [answer.text]);
  const local = Boolean(answer.model?.includes("(local)"));
  const fallback = !local && answer.model && answer.model !== PREFERRED_MODEL;

  return (
    <div className="answer">
      <p className="answer-q" title={answer.question}>
        <span className="q-tag">Q</span>
        <span className="q-text">
          {answer.kind === "gd"
            ? `Group discussion${gdTopic(answer.question) ? ` · ${gdTopic(answer.question)}` : " · what to say next"}`
            : answer.question || "What is on your screen"}
        </span>
        {local ? (
          <span className="via local" title={answer.model}>
            on this laptop
          </span>
        ) : fallback ? (
          <span className="via" title={`The main model was busy, so ${answer.model} answered`}>
            backup model
          </span>
        ) : null}
      </p>

      {blocks.length === 0 ? (
        <p className="answer-wait">
          <span className="dots" /> Writing your answer…
        </p>
      ) : (
        blocks.map((block, i) =>
          block.type === "code" ? (
            <pre key={i} className="code">
              {block.lang ? <span className="code-lang">{block.lang}</span> : null}
              <code>{block.text}</code>
            </pre>
          ) : (
            <p key={i} className="answer-text">
              {block.text.trim()}
            </p>
          ),
        )
      )}

      {answer.streaming ? <span className="caret" /> : null}
    </div>
  );
}

export default function App() {
  const [stealth, setStealth] = useState(null);
  const [interactive, setInteractive] = useState(false);
  const [audio, setAudio] = useState({ listening: false, info: null, seconds: 0 });
  const [levels, setLevels] = useState({ them: { rms: 0 }, me: { rms: 0 } });
  const [segments, setSegments] = useState([]);
  // One in-progress guess per speaker: the two finalize on their own schedules,
  // so a single slot would let one speaker wipe the other mid-sentence.
  const [partials, setPartials] = useState({});
  const [answer, setAnswer] = useState(null);
  const [assistant, setAssistant] = useState(null);
  const [engine, setEngine] = useState(null);
  const [error, setError] = useState(null);
  const [question, setQuestion] = useState("");
  const [capturing, setCapturing] = useState(false);
  const [showTranscript, setShowTranscript] = useState(() => readStored("transcript.open", "1") === "1");
  // Height of the conversation panel in pixels, set by dragging the divider
  // above it. Small by default: the answer is what gets read mid-interview.
  const [transcriptHeight, setTranscriptHeight] = useState(() =>
    clampTranscript(Number(readStored("transcript.height", "96"))),
  );
  const [devices, setDevices] = useState([]);
  const [micDevice, setMicDevice] = useState("");
  // Set when a source opens cleanly but carries nothing — the failure mode a
  // level meter cannot distinguish from a quiet room.
  const [silent, setSilent] = useState(null);
  const inputRef = useRef(null);
  const scrollRef = useRef(null);
  const answerRef = useRef(null);
  const screenButtonRef = useRef(null);
  const pinnedRef = useRef(true);

  // The hotkey handler is registered once but needs the current listening
  // state, so read it from a ref rather than resubscribing on every change.
  const listeningRef = useRef(false);
  const skipSessionRef = useRef(false);
  listeningRef.current = audio.listening;
  const micDeviceRef = useRef("");
  micDeviceRef.current = micDevice;

  const toggleListening = useCallback(async () => {
    setError(null);
    try {
      if (listeningRef.current) {
        // Stop the consumer before the producer, so the transcriber is not
        // left polling a buffer that no longer refills.
        await invoke("stop_transcribing").catch(() => {});
        const status = await invoke("stop_listening");
        setAudio({ ...status, listening: false });
        setLevels({ them: { rms: 0 }, me: { rms: 0 } });
        setPartials({});
      } else {
        // A session starts with the company and the projects. The first press
        // without one sends the candidate there; a second press listens
        // anyway, because a locked door is worse than a generic answer when
        // the interviewer has already started talking.
        if (!skipSessionRef.current) {
          const session = await invoke("session_status").catch(() => ({ active: true }));
          if (!session.active) {
            skipSessionRef.current = true;
            invoke("open_settings_tab", { tab: "session" }).catch(() => {});
            setError("Start a session first (company, projects) in the window that just opened — or press Ctrl ⇧ L again to listen without one.");
            return;
          }
        }
        setSilent(null);
        const info = await invoke("start_listening", {
          record: true,
          mic: true,
          micDevice: micDeviceRef.current || null,
        });
        setAudio({ listening: true, info, seconds: 0 });
        const status = await invoke("start_transcribing");
        setEngine(status.engine);
      }
    } catch (e) {
      setError(String(e));
    }
  }, []);

  const refreshAssistant = useCallback(() => {
    invoke("assistant_status").then(setAssistant).catch(() => {});
  }, []);

  const toggleAuto = useCallback(async () => {
    if (!assistant) return;
    await invoke("set_auto_answer", { auto: !assistant.auto }).catch(() => {});
    refreshAssistant();
  }, [assistant, refreshAssistant]);

  const toggleGd = useCallback(async () => {
    if (!assistant) return;
    await invoke("set_gd_mode", { on: !assistant.gdMode, topic: null }).catch(() => {});
    refreshAssistant();
  }, [assistant, refreshAssistant]);

  useEffect(() => {
    invoke("stealth_status").then(setStealth).catch(() => setStealth(null));
    invoke("list_capture_devices").then(setDevices).catch(() => setDevices([]));
    refreshAssistant();
  }, [refreshAssistant]);

  useEffect(() => {
    // Resolve to a no-op when opened outside the Tauri runtime (plain browser
    // against the Vite dev server), where there is no event bridge to bind to.
    const bind = (event, handler) => listen(event, handler).catch(() => () => {});

    const subs = [
      bind("overlay:interactive", (e) => setInteractive(e.payload)),
      bind("settings:changed", () => refreshAssistant()),
      // GD mode can be flipped by its hotkey, or its topic set by a typed /gd.
      bind("assistant:changed", () => refreshAssistant()),
      // Ctrl+Shift+Enter drops focus straight into the composer.
      bind("overlay:ask", () => {
        requestAnimationFrame(() => inputRef.current?.focus());
      }),
      bind("overlay:toggle-listening", () => toggleListening()),
      bind("overlay:stop-answer", () =>
        setAnswer((prev) => (prev ? { ...prev, streaming: false } : prev)),
      ),
      bind("audio:level", (e) =>
        setLevels((prev) => ({ ...prev, [e.payload.source]: e.payload })),
      ),
      bind("audio:error", (e) => setError(String(e.payload))),
      bind("audio:silent", (e) => setSilent(e.payload)),
      bind("audio:state", (e) => {
        if (!e.payload) setLevels({ them: { rms: 0 }, me: { rms: 0 } });
        setAudio((prev) => ({ ...prev, listening: e.payload }));
      }),
      bind("transcript:segment", (e) => {
        setSegments((prev) => [...prev, e.payload]);
      }),
      bind("transcript:partial", (e) => {
        const { speaker, text } = e.payload ?? {};
        setPartials((prev) => {
          // An empty speaker means clear everything; a named one clears only
          // its own line and leaves the other speaker alone.
          if (!speaker) return {};
          const next = { ...prev };
          if (text) next[speaker] = text;
          else delete next[speaker];
          return next;
        });
      }),
      bind("transcript:error", (e) => setError(String(e.payload))),

      // Encoding a 4K screen takes a beat before the request even leaves, so
      // say so rather than leaving the overlay looking asleep.
      bind("answer:capturing", () => {
        setError(null);
        setCapturing(true);
      }),
      bind("answer:start", (e) => {
        setCapturing(false);
        setError(null);
        setAnswer({
          id: e.payload.id,
          question: e.payload.question,
          kind: e.payload.kind,
          text: "",
          streaming: true,
        });
      }),
      bind("answer:model", (e) =>
        setAnswer((prev) =>
          prev && prev.id === e.payload.id ? { ...prev, model: e.payload.model } : prev,
        ),
      ),
      bind("answer:delta", (e) =>
        setAnswer((prev) =>
          // A late chunk from a superseded answer must not append itself to
          // the one that replaced it.
          prev && prev.id === e.payload.id
            ? { ...prev, text: prev.text + e.payload.text }
            : prev,
        ),
      ),
      bind("answer:done", (e) =>
        setAnswer((prev) =>
          prev && prev.id === e.payload ? { ...prev, streaming: false } : prev,
        ),
      ),
      bind("answer:error", (e) => {
        setCapturing(false);
        setError(String(e.payload));
        setAnswer((prev) => (prev ? { ...prev, streaming: false } : prev));
      }),
    ];
    return () => {
      subs.forEach((s) => s.then((unlisten) => unlisten()));
    };
  }, [toggleListening, refreshAssistant]);

  // Elapsed time comes from the frame count the capture thread keeps, so it
  // reflects audio actually captured rather than wall clock.
  useEffect(() => {
    if (!audio.listening) return undefined;
    const id = setInterval(() => {
      invoke("listening_status")
        .then((status) => setAudio((prev) => ({ ...prev, ...status })))
        .catch(() => {});
    }, 1000);
    return () => clearInterval(id);
  }, [audio.listening]);

  // Follow the transcript, but stop fighting the user if they scroll back.
  useEffect(() => {
    const el = scrollRef.current;
    if (el && pinnedRef.current) el.scrollTop = el.scrollHeight;
  }, [segments, partials]);

  // A new answer starts at the top, and a streaming one does NOT chase its
  // newest line. Following the tail pushed the start of a long answer out of
  // view while it was still being read aloud. It only follows if the user has
  // scrolled down to the end themselves.
  const answerPinnedRef = useRef(false);
  const answerId = answer?.id;
  useEffect(() => {
    const el = answerRef.current;
    if (el) el.scrollTop = 0;
    answerPinnedRef.current = false;
  }, [answerId]);
  useEffect(() => {
    const el = answerRef.current;
    if (el && answer?.streaming && answerPinnedRef.current) el.scrollTop = el.scrollHeight;
  }, [answer]);
  const onAnswerScroll = () => {
    const el = answerRef.current;
    if (!el) return;
    answerPinnedRef.current =
      el.scrollTop > 0 && el.scrollHeight - el.scrollTop - el.clientHeight < 24;
  };

  useEffect(() => writeStored("transcript.open", showTranscript ? "1" : "0"), [showTranscript]);
  useEffect(() => writeStored("transcript.height", String(transcriptHeight)), [transcriptHeight]);

  // Drag the divider up to grow the conversation, down to give the answer room.
  const startTranscriptDrag = (e) => {
    e.preventDefault();
    const startY = e.clientY;
    const startHeight = showTranscript ? transcriptHeight : 0;
    if (!showTranscript) setShowTranscript(true);
    const move = (ev) => setTranscriptHeight(clampTranscript(startHeight + (startY - ev.clientY)));
    const up = () => {
      window.removeEventListener("mousemove", move);
      window.removeEventListener("mouseup", up);
      document.body.classList.remove("dragging-split");
    };
    document.body.classList.add("dragging-split");
    window.addEventListener("mousemove", move);
    window.addEventListener("mouseup", up);
  };

  const onScroll = () => {
    const el = scrollRef.current;
    if (!el) return;
    pinnedRef.current = el.scrollHeight - el.scrollTop - el.clientHeight < 24;
  };

  const submit = useCallback(
    (e) => {
      e.preventDefault();
      const text = question.trim();
      if (!text) return;
      setQuestion("");
      invoke("ask", { question: text }).catch((err) => setError(String(err)));
    },
    [question],
  );

  // Whatever is typed in the composer rides along as the question; otherwise
  // the backend uses the interviewer's last line, or just solves the screen.
  const readScreen = () => {
    const typed = question.trim();
    invoke("answer_screen", { question: typed || null }).catch((e) => {
      setCapturing(false);
      setError(String(e));
    });
    if (typed) setQuestion("");
  };

  // Tell the backend where the screen button is, in physical pixels, so it
  // can make exactly that rectangle clickable while the rest stays
  // click-through. Re-sent whenever the overlay or the button changes size.
  useEffect(() => {
    const button = screenButtonRef.current;
    if (!button) return;
    const send = () => {
      const r = button.getBoundingClientRect();
      const scale = window.devicePixelRatio || 1;
      invoke("set_hot_zone", {
        x: r.left * scale,
        y: r.top * scale,
        width: r.width * scale,
        height: r.height * scale,
      }).catch(() => {});
    };
    send();
    const observer = new ResizeObserver(send);
    observer.observe(button);
    observer.observe(document.body);
    return () => observer.disconnect();
  }, []);

  // Leaving interactive mode returns clicks to whatever is underneath.
  const release = () => invoke("set_interactive", { interactive: false }).catch(() => {});

  // Undecorated windows get no resize border from the OS, so the grip asks
  // tao to run the resize loop itself.
  const startResize = (direction) => (e) => {
    e.preventDefault();
    getCurrentWindow().startResizeDragging(direction).catch(() => {});
  };

  const info = audio.info;
  const micOn = Boolean(info?.me);
  // Sustained clipping is the one capture fault that silently wrecks
  // recognition, so it gets called out rather than left to a level meter.
  const micHot = (levels.me?.clipped ?? 0) > 40;

  return (
    <div className={`overlay ${interactive ? "is-interactive" : "is-passive"}`}>
      <header className="bar" data-tauri-drag-region>
        <span className="brand" data-tauri-drag-region>
          <span className={`pulse ${audio.listening ? "live" : ""}`} />
          Copilot
        </span>

        {/* One click: screenshot, read, answer. Clickable even in click-through
            mode — the backend opens a hot zone around exactly this button. It
            sits right after the brand because the badges after it change width
            ("checking…" becomes "hidden"), which would move the button out
            from under its hot zone. */}
        <button
          ref={screenButtonRef}
          className={`chip screen ${capturing ? "busy" : ""}`}
          onClick={readScreen}
          disabled={capturing}
          title="Take a screenshot and answer what is on it (Ctrl ⇧ E)"
        >
          {capturing ? (
            "Reading…"
          ) : (
            <>
              📷<span className="chip-label"> Read screen</span>
            </>
          )}
        </button>

        <span className="spacer" data-tauri-drag-region />

        <span
          className={`chip status ${stealth === null ? "" : stealth.protected ? "ok" : "warn"}`}
          title={
            stealth === null
              ? "Checking whether screen sharing can see this panel…"
              : stealth.protected
                ? "Screen sharing and recordings cannot see this panel."
                : "Warning: screen sharing CAN see this panel right now."
          }
        >
          {stealth === null ? (
            "Checking…"
          ) : (
            <>
              {stealth.protected ? "🛡" : "⚠"}
              <span className="chip-label">{stealth.protected ? " Hidden" : " Visible"}</span>
            </>
          )}
        </span>

        <button
          className={`switch ${assistant?.auto ? "on" : ""}`}
          onClick={toggleAuto}
          disabled={!interactive || !assistant}
          title={
            !assistant?.configured
              ? "No AI set up yet — open settings (Ctrl ⇧ ,)"
              : assistant?.auto
                ? "Auto-answer is on: questions are answered as soon as they are asked"
                : "Auto-answer is off: press Ctrl ⇧ A to answer"
          }
        >
          <span className="knob" />
          Auto
        </button>

        <button
          className={`switch gd ${assistant?.gdMode ? "on" : ""}`}
          onClick={toggleGd}
          disabled={!interactive || !assistant}
          title={
            assistant?.gdMode
              ? "Group discussion mode is on: a passage to say appears after each speaker (Ctrl ⇧ G to turn off)"
              : "Group discussion mode (Ctrl ⇧ G)"
          }
        >
          <span className="knob" />
          GD
        </button>

        {/* The setup window hides itself once a key is saved, and the overlay
            has no taskbar entry, so without this the only way back to key and
            profile management is a hotkey nobody has been told about. */}
        <button
          className="icon-button"
          onClick={() => invoke("open_settings")}
          disabled={!interactive}
          title={interactive ? "Settings (Ctrl ⇧ ,)" : "Settings: Ctrl ⇧ ,"}
        >
          ⚙
        </button>

        <span
          className={`lock ${interactive ? "open" : ""}`}
          title={
            interactive
              ? "Unlocked: you can type and click here. Press Esc or Ctrl ⇧ Space to lock."
              : "Locked: clicks go through to the window behind. Press Ctrl ⇧ Space to unlock."
          }
        >
          {interactive ? "🔓" : "🔒"}
        </span>
      </header>

      <section className={`listen ${audio.listening ? "on" : "off"}`}>
        <button
          className="listen-toggle"
          onClick={toggleListening}
          disabled={!interactive}
          title={
            audio.listening && engine
              ? `Listening with ${engine}`
              : interactive
                ? ""
                : "Press Ctrl ⇧ L to start listening"
          }
        >
          {audio.listening ? "■ Stop" : "🎙 Start listening"}
          {/* Locked, the button cannot be clicked, so it names the key that
              does the same thing. */}
          {interactive ? null : <span className="btn-key">Ctrl ⇧ L</span>}
        </button>

        <div className="meters">
          <span className="meter-label">Interviewer</span>
          <div className="meter" title={info?.them?.name ?? "meeting audio"}>
            <div
              className="meter-fill them"
              style={{ width: `${meterWidth(levels.them?.rms) * 100}%` }}
            />
          </div>
          <span className="meter-label">You</span>
          <div
            className={`meter ${micOn ? "" : "off"} ${micHot ? "hot" : ""}`}
            title={
              micHot
                ? "Microphone is clipping — turn down the input level or mic boost in Windows sound settings"
                : (info?.me?.name ?? "microphone unavailable")
            }
          >
            <div
              className="meter-fill me"
              style={{ width: `${meterWidth(levels.me?.rms) * 100}%` }}
            />
          </div>
        </div>

        {/* Which engines are doing the work, always visible: the live one
            while listening, otherwise the one that would start. */}
        <div className="engines">
          <span title="Turns the interviewer's voice into text">
            🎤 Speech: {prettyEngine(audio.listening && engine ? engine : assistant?.sttEngine)}
          </span>
          <span title={assistant?.answerModel ? `Writes the answers: ${assistant.answerModel}` : ""}>
            🧠 Answers: {prettyModel(assistant?.answerModel)}
            {assistant?.answerLocal ? <em className="local-tag">local</em> : null}
          </span>
        </div>

        {audio.listening ? (
          <span className="elapsed">{formatDuration(audio.seconds || 0)}</span>
        ) : null}
      </section>

      {assistant?.gdMode ? (
        <p className="gd-banner">
          <strong>GD mode</strong>
          <span className="gd-topic">
            {assistant.gdTopic ? assistant.gdTopic : "Topic: type /gd followed by the topic"}
          </span>
        </p>
      ) : null}

      {error ? <p className="error">{error}</p> : null}
      {micHot ? (
        <p className="notice">
          Your mic is too loud and words are getting lost. Turn the microphone
          level down in Windows sound settings.
        </p>
      ) : null}
      {silent?.source === "me" ? (
        <p className="notice">
          We can't hear anything from “{silent.device}”. Unlock the panel
          (Ctrl ⇧ Space), pick your real microphone below, and start listening
          again.
        </p>
      ) : null}
      {info?.warning ? <p className="notice">{info.warning}</p> : null}

      {interactive ? (
        <div className="devices">
          <label htmlFor="mic-device">Microphone</label>
          <select
            id="mic-device"
            value={micDevice}
            onChange={(e) => setMicDevice(e.target.value)}
            disabled={audio.listening}
            title={
              audio.listening
                ? "Stop listening to change the microphone"
                : "Which capture device to use for your own voice"
            }
          >
            <option value="">Windows default</option>
            {devices.map((d) => (
              <option key={d.name} value={d.name}>
                {d.name}
                {d.isDefault ? " — default" : ""}
              </option>
            ))}
          </select>
        </div>
      ) : null}

      <section className="stage" ref={answerRef} onScroll={onAnswerScroll}>
        {capturing ? (
          <p className="answer-wait">
            <span className="dots" /> Reading your screen…
          </p>
        ) : answer ? (
          <Answer answer={answer} />
        ) : (
          <div className="empty">
            <p className="empty-title">
              {assistant?.gdMode
                ? "Group discussion mode"
                : audio.listening
                  ? "Listening…"
                  : "Ready when you are"}
            </p>
            <p className="empty-sub">
              {assistant?.gdMode
                ? audio.listening
                  ? "Listening to the group. After each person finishes speaking, a passage for you to say appears here."
                  : "Start listening (Ctrl ⇧ L). After each person speaks, you get a passage to say. Type /gd and the topic to set it."
                : audio.listening
                  ? "Your answer appears here the moment the interviewer asks a question."
                  : "Start listening, and answers appear here as soon as the interviewer asks something."}
            </p>
            <ul className="hints">
              {HOTKEYS.map(([keys, label]) => (
                <li key={keys}>
                  <kbd>{keys}</kbd>
                  <span>{label}</span>
                </li>
              ))}
            </ul>
          </div>
        )}
      </section>

      <div
        className="split-handle"
        onMouseDown={startTranscriptDrag}
        onDoubleClick={() => setShowTranscript((v) => !v)}
        title="Drag to resize the conversation · double-click to hide it"
      />
      <div className="transcript-head">
        <button className="collapse" onClick={() => setShowTranscript((v) => !v)}>
          {showTranscript ? "▾" : "▸"} Conversation
        </button>
        {audio.listening ? <span className="live">live</span> : null}
      </div>

      {showTranscript ? (
        <section
          className="transcript"
          ref={scrollRef}
          onScroll={onScroll}
          style={{ height: transcriptHeight }}
        >
          {segments.length === 0 ? (
            <p className="waiting">
              {audio.listening ? "Listening — nothing said yet." : "What you and the interviewer say shows up here."}
            </p>
          ) : (
            <ol className="lines">
              {segments.map((s) => (
                <li key={s.id} className={`said ${s.speaker}`}>
                  <span className="who">{s.speaker === "me" ? "You" : "Interviewer"}</span>
                  {s.text}
                </li>
              ))}
            </ol>
          )}

          {Object.entries(partials).map(([speaker, text]) => (
            <p key={speaker} className={`partial ${speaker}`} aria-live="polite">
              {text}
            </p>
          ))}
        </section>
      ) : null}

      <form className="composer" onSubmit={submit}>
        <input
          ref={inputRef}
          value={question}
          onChange={(e) => setQuestion(e.target.value)}
          onKeyDown={(e) => e.key === "Escape" && release()}
          placeholder={
            interactive
              ? "Type a question, or /gd topic for a group discussion…"
              : "Press Ctrl ⇧ Space to type a question"
          }
          disabled={!interactive}
          spellCheck={false}
        />
      </form>

      {/* Resize handles. Only shown while interactive, because in click-through
          mode the pointer never reaches them anyway. */}
      {interactive ? (
        <>
          <div className="grip edge-e" onMouseDown={startResize("East")} />
          <div className="grip edge-s" onMouseDown={startResize("South")} />
          <div className="grip edge-w" onMouseDown={startResize("West")} />
          <div className="grip edge-n" onMouseDown={startResize("North")} />
          <div className="grip corner-se" onMouseDown={startResize("SouthEast")} />
          <div className="grip corner-sw" onMouseDown={startResize("SouthWest")} />
        </>
      ) : null}
    </div>
  );
}
