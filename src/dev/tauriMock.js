// Dev-only stand-in for the Tauri runtime, so both windows can be opened in a
// plain browser against the Vite dev server while working on the UI.
//
//   http://localhost:1420/?window=main          the overlay
//   http://localhost:1420/?window=main&demo=1   the overlay with a live answer
//   http://localhost:1420/?window=setup         the settings window
//   http://localhost:1420/?window=setup&fresh=1 settings on a brand-new install
//
// main.jsx only loads this under `vite dev` and only when the real runtime is
// absent, so it never reaches a production build.

const params = new URLSearchParams(location.search);
const label = params.get("window") === "setup" ? "setup" : "main";
const fresh = params.has("fresh");
const demo = params.has("demo");

const handlers = {};
// Group-discussion mode, so the overlay's GD toggle can be exercised here.
const gd = { mode: params.has("gd"), topic: params.get("gd") || "" };
let nextId = 1;

function emit(event, payload) {
  for (const id of handlers[event] || []) {
    window[`_${id}`]?.({ event, payload, id });
  }
}

// Lets a dev session push any event by hand from the console, e.g. a long
// answer to check how the overlay scrolls. Dev-only: this file never ships.
window.__mockEmit = emit;

const profile = fresh
  ? { name: "", headline: "", card: "", facts: [], resumeText: "", resumeName: "", importedAt: "" }
  : {
      name: "Rahul Kumar",
      headline: "Full-stack developer, React and Node.js",
      card: "ROLE: Full-stack developer\nSKILLS: React, Node.js, MongoDB, Redis\nPROJECTS: AI Meeting Copilot — live interview assistant in Rust and React",
      facts: ["Cut API latency from 900ms to 120ms with a Redis cache"],
      resumeText: "",
      resumeName: "resume.pdf",
      importedAt: "2026-09-21",
    };

const view = {
  geminiConfigured: !fresh,
  geminiHint: fresh ? "" : "...af31",
  geminiSource: fresh ? "none" : "settings",
  deepgramConfigured: !fresh,
  deepgramHint: fresh ? "" : "...9c2e",
  deepgramSource: fresh ? "none" : "settings",
  defaultLanguage: "Java",
  profile,
  company: fresh
    ? { name: "", role: "", sourceText: "", card: "", notes: [], website: "" }
    : {
        name: "Razorpay",
        role: "Backend Engineer",
        sourceText: "",
        card: "PRODUCT: Payment gateway and banking APIs for Indian businesses\nSTACK: Go, Java, Kubernetes, MySQL\nRESPONSIBILITIES: Build payment APIs, own reliability\nREQUIREMENTS: 2+ years backend, distributed systems",
        notes: ["Second round is system design"],
        website: "razorpay.com",
      },
  screenAuto: false,
  screenMonitor: "",
  transcribeEngine: "deepgram",
  answerEngine: "local",
  localModel: "qwen3-vl:4b-instruct",
  projects: fresh
    ? []
    : [
        {
          name: "AI Meeting Copilot",
          repo: "https://github.com/rahul/ai-meeting-copilot",
          notes: "I built the whole app: audio capture in Rust, the overlay in React.",
          brief: "A hidden overlay that listens to interviews and drafts answers.",
          stack: ["Rust", "Tauri", "React"],
          qa: [
            { q: "Why did you use Rust for audio?", a: "Audio has to run without gaps. Rust gives me native speed and no garbage-collector pauses, so capture never stutters." },
            { q: "How is the model integrated?", a: "The app talks to Ollama over its HTTP API and streams tokens into the overlay as they arrive, so the first words show in about two seconds." },
          ],
          analyzedAt: "2026-09-21",
        },
      ],
  prepQa: fresh ? [] : [{ q: "Tell me about yourself.", a: "..." }],
  preparedAt: fresh ? "" : "2026-09-21",
  configPath: "C:\\Users\\you\\AppData\\Roaming\\com.rahul.ai-meeting-copilot\\settings.json",
};

const commands = {
  settings_view: () => view,
  local_setup_status: () => ({
    installed: !fresh,
    running: !fresh,
    model: "qwen3-vl:4b-instruct",
    modelReady: !fresh,
    busy: false,
  }),
  session_status: () => ({ active: false, company: view.company.name, hasResume: !fresh, projects: view.projects.length, prepared: !fresh }),
  stealth_status: () => ({
    protected: true,
    affinity: 17,
    hiddenFromSwitcher: true,
    neverActivates: true,
    platform: "windows",
    detail: "excluded from capture (WDA_EXCLUDEFROMCAPTURE)",
  }),
  set_gd_mode: ({ on, topic }) => {
    gd.mode = on;
    if (!on) gd.topic = "";
    if (topic) gd.topic = topic;
    return on;
  },
  assistant_status: () => ({
    auto: true,
    gdMode: gd.mode,
    gdTopic: gd.topic,
    configured: true,
    answering: false,
    model: "gemini-3.7-flash",
    defaultLanguage: "Java",
    hasProfile: !fresh,
    answerModel: fresh ? "gemini-3.7-flash" : "qwen3-vl:4b-instruct",
    answerLocal: !fresh,
    sttEngine: fresh ? null : "Deepgram nova-3",
  }),
  list_capture_devices: () => [
    { name: "Microphone (Realtek Audio)", isDefault: true },
    { name: "Headset (boAt Rockerz)", isDefault: false },
  ],
  list_monitors: () => [{ name: "\\\\.\\DISPLAY1", isPrimary: true, width: 1920, height: 1080 }],
  local_status: () => ({ running: true, model: "qwen3-vl:4b-instruct", installed: true, available: ["qwen3-vl:4b-instruct"] }),
  listening_status: () => ({ listening: demo }),
  "plugin:event|listen": ({ event, handler }) => {
    (handlers[event] ||= []).push(handler);
    return handler;
  },
  // StrictMode mounts every effect twice; without a real unlisten each event
  // would be delivered to both copies and every answer would print twice.
  "plugin:event|unlisten": ({ event, eventId }) => {
    handlers[event] = (handlers[event] || []).filter((id) => id !== eventId);
    return null;
  },
};

window.__TAURI_INTERNALS__ = {
  metadata: { currentWindow: { label }, currentWebview: { windowLabel: label, label } },
  transformCallback(callback) {
    const id = nextId++;
    window[`_${id}`] = callback;
    return id;
  },
  async invoke(cmd, args) {
    const handler = commands[cmd];
    if (handler) return handler(args || {});
    console.info("[mock] unhandled command", cmd, args);
    return null;
  },
  convertFileSrc: (path) => path,
};

// The event API unregisters through this before it invokes unlisten; without
// it, unlisten throws and StrictMode's second mount doubles every event.
window.__TAURI_EVENT_PLUGIN_INTERNALS__ = {
  unregisterListener(event, eventId) {
    handlers[event] = (handlers[event] || []).filter((id) => id !== eventId);
  },
};

// A scripted slice of an interview, so the overlay can be styled mid-answer.
if (demo && label === "main") {
  setTimeout(() => {
    emit("audio:level", { them: { rms: 0.08 }, me: { rms: 0.02 } });
    emit("transcript:segment", { id: 1, speaker: "them", text: "So tell me, why did you use Redis in your project?" });
    emit("answer:start", { id: 1, question: "Why did you use Redis in your project?", kind: "spoken", language: null });
    emit("answer:model", { id: 1, model: "qwen3-vl:4b-instruct (local)" });
    const text =
      "I used Redis as a cache in front of the database. Most requests asked for the same data again and again, so reading it from memory was much faster. It cut the API response time from 900 milliseconds to about 120. I also set a short expiry, so the data never gets too old.";
    let i = 0;
    const tick = setInterval(() => {
      i += 12;
      emit("answer:delta", { id: 1, text: text.slice(i - 12, i) });
      if (i >= text.length) {
        clearInterval(tick);
        emit("answer:done", 1);
      }
    }, 60);
  }, 600);
}
