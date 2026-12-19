import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import "./Setup.css";

// Pages in the order a first-time user needs them. Titles and subtitles are
// written for someone who has never heard of an API key.
const TABS = [
  {
    id: "session",
    icon: "🚀",
    label: "Start interview",
    title: "Get ready for your interview",
    sub: "Tell the app about the company and your work. It prepares your answers before the interview begins.",
  },
  {
    id: "profile",
    icon: "👤",
    label: "My resume",
    title: "Your resume",
    sub: "Answers are written as you, using your real jobs, projects and skills.",
  },
  {
    id: "company",
    icon: "🏢",
    label: "Company",
    title: "The company",
    sub: "What they build and what the role needs, so your answers fit this job.",
  },
  {
    id: "coach",
    icon: "💬",
    label: "Practice",
    title: "Practice",
    sub: "Rehearse answers about your own resume. Save the good ones for the real interview.",
  },
  {
    id: "screen",
    icon: "🖥",
    label: "Screen reading",
    title: "Screen reading",
    sub: "For coding rounds: the app reads the question and your code straight off the screen.",
  },
  {
    id: "key",
    icon: "⚙",
    label: "Settings",
    title: "Settings",
    sub: "Which AI answers, and the keys it uses. Most people never need to change these.",
  },
];

// Ready-made openers for the Practice page, so it never starts as a blank box.
const STARTERS = [
  "Quiz me with 5 questions about my resume",
  "Help me answer \"Tell me about yourself\"",
  "What will they ask about my projects?",
  "How do I explain a gap or a weakness well?",
];

// Every shortcut, for the reference at the bottom of the sidebar.
const SHORTCUTS = [
  ["Ctrl ⇧ L", "Start or stop listening"],
  ["Ctrl ⇧ E", "Read the screen and answer"],
  ["Ctrl ⇧ A", "Answer the last question"],
  ["Ctrl ⇧ S", "Stop the answer"],
  ["Ctrl ⇧ Space", "Unlock the panel"],
  ["Ctrl ⇧ ↵", "Type a question"],
  ["Ctrl ⇧ \\", "Hide or show the panel"],
  ["Ctrl ⇧ ←→↑↓", "Move the panel"],
  ["Ctrl ⇧ ,", "Open this window"],
  ["Ctrl ⇧ Q", "Quit"],
];

// The backend only opens these two, so the buttons and its allowlist agree.
const GEMINI_KEY_URL = "https://aistudio.google.com/apikey";
const DEEPGRAM_KEY_URL = "https://console.deepgram.com/";

/// A resume crosses the bridge as base64: `invoke` serialises to JSON, so raw
/// bytes are not an option and the backend decodes what we send here.
function readAsBase64(file) {
  return new Promise((resolve, reject) => {
    const reader = new FileReader();
    reader.onerror = () => reject(new Error("That file could not be read."));
    reader.onload = () => {
      const result = String(reader.result);
      // data:<mime>;base64,<payload> — the backend wants the payload alone.
      resolve(result.slice(result.indexOf(",") + 1));
    };
    reader.readAsDataURL(file);
  });
}

function sourceNote(source, hint) {
  if (source === "settings") return `Saved in this app (${hint})`;
  if (source === "env") return "Coming from your environment, not from here";
  return "Not set";
}

export default function Setup() {
  const [view, setView] = useState(null);
  // Every launch is a new interview, so the window opens on the session.
  const [tab, setTab] = useState("session");
  const [busy, setBusy] = useState("");
  const [error, setError] = useState("");
  const [note, setNote] = useState("");

  // Key drafts are never seeded from the backend: it returns a hint like
  // "...af31" and never the key itself, so an empty box means "leave it".
  const [geminiDraft, setGeminiDraft] = useState("");
  const [deepgramDraft, setDeepgramDraft] = useState("");
  const [language, setLanguage] = useState("");

  // Profile drafts, reseeded only when the stored copy actually changes, so a
  // save (which echoes back what we just sent) never yanks the cursor.
  const [card, setCard] = useState("");
  const [facts, setFacts] = useState([]);
  const [newFact, setNewFact] = useState("");
  const storedProfile = useRef("");
  const fileInput = useRef(null);

  // Session drafts. The company fields here feed the same brief as the
  // Company tab; the website is new and only lives on this tab.
  const [sessionSite, setSessionSite] = useState("");
  const [sessionJob, setSessionJob] = useState("");
  const [resumePaste, setResumePaste] = useState("");
  const [projects, setProjects] = useState([]);
  const storedProjects = useRef("");
  const [prepLabel, setPrepLabel] = useState("");
  const [openProject, setOpenProject] = useState(-1);
  const [localStatus, setLocalStatus] = useState(null);
  const [localSetup, setLocalSetup] = useState(null);
  const [localProgress, setLocalProgress] = useState(null);
  const [localModel, setLocalModel] = useState("");

  // Company drafts, reseeded on the same rule as the profile ones.
  const [companyName, setCompanyName] = useState("");
  const [companyRole, setCompanyRole] = useState("");
  const [companyCard, setCompanyCard] = useState("");
  const [notes, setNotes] = useState([]);
  const [newNote, setNewNote] = useState("");
  const [jobDraft, setJobDraft] = useState("");
  const storedCompany = useRef("");

  const [monitors, setMonitors] = useState([]);

  const [messages, setMessages] = useState([]);
  const [draft, setDraft] = useState("");
  const scroller = useRef(null);

  const applyView = useCallback((next) => {
    setView(next);
    setLanguage(next.defaultLanguage || "");
    const stamp = JSON.stringify([next.profile.card, next.profile.facts]);
    if (stamp !== storedProfile.current) {
      storedProfile.current = stamp;
      setCard(next.profile.card || "");
      setFacts(next.profile.facts || []);
    }
    const company = next.company || {};
    const mark = JSON.stringify([company.name, company.role, company.card, company.notes]);
    if (mark !== storedCompany.current) {
      storedCompany.current = mark;
      setCompanyName(company.name || "");
      setCompanyRole(company.role || "");
      setCompanyCard(company.card || "");
      setNotes(company.notes || []);
      setSessionSite(company.website || "");
    }
    const list = next.projects || [];
    const projectMark = JSON.stringify(list);
    if (projectMark !== storedProjects.current) {
      storedProjects.current = projectMark;
      setProjects(list);
    }
    setLocalModel(next.localModel || "");
  }, []);

  // The backend narrates long preparation, and the overlay can ask for a tab.
  useEffect(() => {
    const subs = [
      listen("prep:progress", (e) => setPrepLabel(String(e.payload || ""))),
      listen("setup:tab", (e) => setTab(String(e.payload))),
      listen("local:progress", (e) => {
        setLocalProgress(e.payload?.stage ? e.payload : null);
        // The automatic install starts before this window has asked anything,
        // so the first progress event is also the cue to show the card.
        if (e.payload?.stage) setLocalSetup((s) => (s ? { ...s, busy: true } : s));
      }),
      listen("local:finished", (e) => {
        const failure = String(e.payload || "");
        setLocalProgress(null);
        invoke("local_setup_status").then(setLocalSetup).catch(() => {});
        invoke("settings_view").then(applyView).catch(() => {});
        if (!failure) setNote("Local AI is ready. Answers now come from this laptop.");
        else if (failure !== "Cancelled.") setError(failure);
      }),
    ];
    return () => subs.forEach((s) => s.then((unlisten) => unlisten()).catch(() => {}));
  }, [applyView]);

  useEffect(() => {
    invoke("settings_view")
      .then(applyView)
      .catch((e) => setError(String(e)));
  }, [applyView]);

  useEffect(() => {
    if (scroller.current) scroller.current.scrollTop = scroller.current.scrollHeight;
  }, [messages, busy]);

  /// Every backend call goes through here, so one place owns the busy flag and
  /// the error line and no handler can leave either of them stuck on.
  const run = useCallback(
    async (label, command, args, done) => {
      setBusy(label);
      setError("");
      setNote("");
      try {
        const result = await invoke(command, args);
        if (done) done(result);
        else applyView(result);
      } catch (e) {
        setError(String(e));
      } finally {
        setBusy("");
      }
    },
    [applyView]
  );

  const saveGemini = () =>
    run("gemini", "save_gemini_key", { key: geminiDraft }, (next) => {
      applyView(next);
      setGeminiDraft("");
      setNote("Key checked against Google and saved.");
    });

  const saveDeepgram = () =>
    run("deepgram", "save_deepgram_key", { key: deepgramDraft }, (next) => {
      applyView(next);
      setDeepgramDraft("");
      setNote("Deepgram key saved.");
    });

  const saveLanguage = () =>
    run("language", "set_default_language", { language }, (next) => {
      applyView(next);
      setNote("Default language saved.");
    });

  const importResume = async (file) => {
    if (!file) return;
    setBusy("resume");
    setError("");
    setNote("");
    try {
      const data = await readAsBase64(file);
      const next = await invoke("import_resume", { name: file.name, data });
      // An import replaces the profile wholesale, so the old drafts go too.
      storedProfile.current = "";
      applyView(next);
      setNote(`Read ${file.name}. Check the card below before you rely on it.`);
    } catch (e) {
      setError(String(e.message || e));
    } finally {
      setBusy("");
      if (fileInput.current) fileInput.current.value = "";
    }
  };

  const addFact = () => {
    const fact = newFact.trim();
    if (!fact) return;
    setFacts([...facts, fact]);
    setNewFact("");
  };

  const importJob = () =>
    run("job", "import_job_description", { text: jobDraft }, (next) => {
      // Like a resume import, this replaces the whole company wholesale.
      storedCompany.current = "";
      applyView(next);
      setJobDraft("");
      setNote("Read the posting. Check the brief below before you rely on it.");
    });

  const saveCompany = () =>
    run(
      "company",
      "save_company",
      { name: companyName, role: companyRole, card: companyCard, notes },
      (next) => {
        applyView(next);
        setNote("Company brief saved.");
      }
    );

  const clearCompany = () =>
    run("company", "clear_company", {}, (next) => {
      storedCompany.current = "";
      applyView(next);
      setNote("Company cleared — do this between interviews.");
    });

  // ---- session ----

  const readCompany = () =>
    run(
      "company-read",
      "import_job_description",
      { text: sessionJob, website: sessionSite, name: companyName, role: companyRole },
      (next) => {
        storedCompany.current = "";
        applyView(next);
        setSessionJob("");
        setNote("Company read. The brief is below — fix anything that is wrong on the Company tab.");
      }
    );

  const importPastedResume = () =>
    run("resume-text", "import_resume_text", { text: resumePaste }, (next) => {
      storedProfile.current = "";
      applyView(next);
      setResumePaste("");
      setNote("Resume read.");
    });

  const editProject = (i, field, value) =>
    setProjects(projects.map((p, at) => (at === i ? { ...p, [field]: value } : p)));

  const blankProject = { name: "", repo: "", notes: "", brief: "", stack: [], qa: [], analyzedAt: "" };

  // Analysis is keyed by position on the backend, so the list is always saved
  // first — otherwise an unsaved edit would be analysed as the old project.
  const analyzeProject = async (i) => {
    setBusy("analyze");
    setError("");
    setNote("");
    try {
      await invoke("save_projects", { projects });
      storedProjects.current = "";
      const next = await invoke("analyze_project", { index: i });
      storedProjects.current = "";
      applyView(next);
      setOpenProject(i);
      setNote("Project read. Check the prepared answers before the interview.");
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy("");
      setPrepLabel("");
    }
  };

  const startSession = async (prepare) => {
    setBusy("prepare");
    setError("");
    setNote("");
    try {
      await invoke("save_projects", { projects });
      if (prepare) {
        storedProjects.current = "";
        applyView(await invoke("prepare_session"));
      }
      await invoke("start_session");
      await invoke("close_settings");
    } catch (e) {
      // A partial failure still prepared the rest, so show what did land.
      setError(String(e));
      invoke("settings_view").then((next) => {
        storedProjects.current = "";
        applyView(next);
      });
    } finally {
      setBusy("");
      setPrepLabel("");
    }
  };

  const checkLocal = () =>
    run("local", "local_status", {}, (status) => setLocalStatus(status));

  const refreshLocalSetup = useCallback(() => {
    invoke("local_setup_status").then(setLocalSetup).catch(() => {});
  }, []);

  useEffect(() => {
    if (tab === "session") refreshLocalSetup();
  }, [tab, refreshLocalSetup]);

  // The result arrives through the "local:finished" event, which the automatic
  // install at launch sends too, so both paths end up in the same place.
  const installLocal = () => {
    setError("");
    setLocalSetup((s) => (s ? { ...s, busy: true } : s));
    invoke("install_local_ai").catch((e) => {
      if (String(e) !== "Cancelled.") setError(String(e));
      refreshLocalSetup();
    });
  };

  const cancelLocal = () => {
    invoke("cancel_local_install").catch(() => {});
    setNote("Stopped. It will not start again on its own — press Install when you are on Wi-Fi.");
  };

  const gb = (bytes) => (bytes / 1e9).toFixed(2);

  const addNote = () => {
    const note = newNote.trim();
    if (!note) return;
    setNotes([...notes, note]);
    setNewNote("");
  };

  // Monitors are only needed on the Screen tab, and listing them touches the
  // display driver, so it waits until the user actually goes there.
  useEffect(() => {
    if (tab !== "screen") return;
    invoke("list_monitors")
      .then(setMonitors)
      .catch((e) => setError(String(e)));
  }, [tab]);

  // `text` is set when a starter question is picked; otherwise it is the draft.
  const send = async (text = draft.trim()) => {
    text = text.trim();
    if (!text || busy) return;
    const history = [...messages, { role: "user", text }];
    setMessages(history);
    setDraft("");
    setBusy("chat");
    setError("");
    try {
      const reply = await invoke("profile_chat", { messages: history });
      setMessages([...history, { role: "assistant", text: reply.text }]);
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy("");
    }
  };

  if (!view) {
    return (
      <div className="setup setup-loading">
        {error ? <p className="setup-error">{error}</p> : <p>Loading settings…</p>}
      </div>
    );
  }

  const profile = view.profile;
  const page = TABS.find((t) => t.id === tab) || TABS[0];
  const projectsReady = projects.some((p) => p.qa?.length);
  const hasCard = Boolean(profile.card && profile.card.trim());

  return (
    <div className="setup">
      <aside className="side">
        <div className="logo">
          <span className="logo-mark">◆</span>
          <div>
            <strong>Interview Copilot</strong>
            <small>Your quiet helper</small>
          </div>
        </div>

        <nav className="side-nav">
          {TABS.map((t) => (
            <button
              key={t.id}
              type="button"
              className={tab === t.id ? "on" : ""}
              onClick={() => setTab(t.id)}
            >
              <span className="nav-icon">{t.icon}</span>
              {t.label}
            </button>
          ))}
        </nav>

        <details className="shortcuts">
          <summary>⌨ Keyboard shortcuts</summary>
          <ul>
            {SHORTCUTS.map(([keys, label]) => (
              <li key={keys}>
                <kbd>{keys}</kbd>
                <span>{label}</span>
              </li>
            ))}
          </ul>
        </details>

        <button type="button" className="side-close" onClick={() => invoke("close_settings")}>
          Hide this window
        </button>
      </aside>

      <div className="content">
        <header className="page-head">
          <h1>{page.title}</h1>
          <p>{page.sub}</p>
        </header>

        {error ? <p className="setup-error">{error}</p> : null}
        {note ? <p className="setup-note">{note}</p> : null}
        {prepLabel ? (
          <p className="setup-note working">
            <span className="spinner" /> {prepLabel}
          </p>
        ) : null}

      {tab === "session" ? (
        <main className="setup-body">
          {localSetup && !(localSetup.modelReady && localSetup.running && view.answerEngine === "local") ? (
            <section className="card">
              <h2>
                <span className="step">⚡</span>
                Free AI on this laptop
                <span className="pill warn">
                  {localSetup.busy ? "setting up" : localSetup.modelReady ? "not in use" : "not installed"}
                </span>
              </h2>
              <p className="muted">
                Runs the answers on your own laptop: free, no limits, and nothing leaves your
                computer.{" "}
                {localSetup.installed
                  ? "Needs a one-time download of about 3.3 GB."
                  : "Needs a one-time download of about 5 GB."}{" "}
                {localSetup.busy
                  ? "It has started — press Cancel if you are on mobile data."
                  : "Best done on Wi-Fi."}
              </p>
              {localSetup.modelReady && localSetup.running ? (
                <p className="muted">
                  It is installed, but answers still come from Gemini. Switch to save your
                  Gemini limit.
                </p>
              ) : localSetup.installed && localSetup.modelReady ? (
                <p className="muted">Everything is installed — it just needs starting.</p>
              ) : null}
              {localProgress ? (
                <div className="progress">
                  <p className="muted">
                    {localProgress.stage}
                    {localProgress.total
                      ? ` — ${gb(localProgress.done)} of ${gb(localProgress.total)} GB`
                      : "…"}
                  </p>
                  {localProgress.total ? (
                    <div className="bar-track">
                      <div
                        className="bar-fill"
                        style={{ width: `${Math.min(100, (localProgress.done / localProgress.total) * 100)}%` }}
                      />
                    </div>
                  ) : null}
                </div>
              ) : null}
              <div className="row">
                <button
                  type="button"
                  className="primary"
                  disabled={Boolean(busy) || localSetup.busy}
                  onClick={installLocal}
                >
                  {localSetup.busy
                    ? "Installing…"
                    : localSetup.modelReady && localSetup.running
                      ? "Use it"
                      : localSetup.installed && localSetup.modelReady
                        ? "Start it"
                        : "Install"}
                </button>
                {localSetup.busy ? (
                  <button type="button" className="ghost" onClick={cancelLocal}>
                    Cancel
                  </button>
                ) : null}
              </div>
            </section>
          ) : null}

          <section className="card">
            <h2>
              <span className={`step ${view.company?.card ? "done" : ""}`}>
                {view.company?.card ? "✓" : "1"}
              </span>
              Which company is it?
            </h2>
            <p className="muted">
              Add their website and the app reads it for you — so "why do you want to join
              us?" gets a real answer about what they build.
            </p>
            <div className="row">
              <input
                value={companyName}
                placeholder="Company name"
                onChange={(e) => setCompanyName(e.target.value)}
              />
              <input
                value={companyRole}
                placeholder="Role, e.g. Backend Engineer"
                onChange={(e) => setCompanyRole(e.target.value)}
              />
            </div>
            <div className="row">
              <input
                value={sessionSite}
                placeholder="Company website, e.g. razorpay.com"
                spellCheck={false}
                onChange={(e) => setSessionSite(e.target.value)}
              />
            </div>
            <textarea
              rows={4}
              value={sessionJob}
              placeholder="Paste the job posting (optional if the website is enough)"
              onChange={(e) => setSessionJob(e.target.value)}
            />
            <div className="row">
              <button
                type="button"
                className="primary"
                disabled={Boolean(busy) || (!sessionSite.trim() && sessionJob.trim().length < 40)}
                onClick={readCompany}
              >
                {busy === "company-read" ? "Reading…" : view.company?.card ? "Read again" : "Read company"}
              </button>
            </div>
            {view.company?.card ? <pre className="brief">{view.company.card}</pre> : null}
          </section>

          <section className="card">
            <h2>
              <span className={`step ${profile.card ? "done" : ""}`}>{profile.card ? "✓" : "2"}</span>
              Your resume
            </h2>
            {profile.card ? (
              <p className="muted">
                Using {profile.resumeName || "your resume"}
                {profile.name ? ` — ${profile.name}` : ""}
                {profile.headline ? `, ${profile.headline}` : ""}. You can change it under My resume.
              </p>
            ) : (
              <>
                <p className="muted">
                  Paste your resume so answers use your real experience. (Have a PDF? Upload it
                  under My resume.)
                </p>
                <textarea
                  rows={5}
                  value={resumePaste}
                  placeholder="Paste your whole resume as text"
                  onChange={(e) => setResumePaste(e.target.value)}
                />
                <div className="row">
                  <button
                    type="button"
                    className="primary"
                    disabled={Boolean(busy) || resumePaste.trim().length < 80}
                    onClick={importPastedResume}
                  >
                    {busy === "resume-text" ? "Reading…" : "Read resume"}
                  </button>
                </div>
              </>
            )}
          </section>

          <section className="card">
            <h2>
              <span className={`step ${projectsReady ? "done" : ""}`}>{projectsReady ? "✓" : "3"}</span>
              Projects you may be asked about
            </h2>
            <p className="muted">
              Add a GitHub link and the app reads your code, then prepares answers to questions
              like "why did you use a cache here?". In the notes, say what you built yourself.
            </p>
            {projects.map((p, i) => (
              <div key={i} className="project">
                <div className="row">
                  <input
                    value={p.name}
                    placeholder="Project name"
                    onChange={(e) => editProject(i, "name", e.target.value)}
                  />
                  <input
                    value={p.repo}
                    placeholder="GitHub link (optional)"
                    spellCheck={false}
                    onChange={(e) => editProject(i, "repo", e.target.value)}
                  />
                </div>
                <textarea
                  rows={3}
                  value={p.notes}
                  placeholder="What does it do? Which parts did you build? Why did you choose that tech?"
                  onChange={(e) => editProject(i, "notes", e.target.value)}
                />
                <div className="row">
                  <button
                    type="button"
                    disabled={Boolean(busy) || (!p.repo.trim() && p.notes.trim().length < 40)}
                    onClick={() => analyzeProject(i)}
                  >
                    {busy === "analyze" ? "Reading…" : p.qa?.length ? "Read again" : "Read project"}
                  </button>
                  {p.qa?.length ? (
                    <button
                      type="button"
                      className="ghost"
                      onClick={() => setOpenProject(openProject === i ? -1 : i)}
                    >
                      {openProject === i ? "Hide answers" : `See ${p.qa.length} ready answers`}
                    </button>
                  ) : null}
                  <button
                    type="button"
                    className="ghost"
                    disabled={Boolean(busy)}
                    onClick={() => setProjects(projects.filter((_, at) => at !== i))}
                  >
                    Remove
                  </button>
                </div>
                {openProject === i && p.qa?.length ? (
                  <div className="prepared">
                    {p.brief ? <pre className="brief">{p.brief}</pre> : null}
                    {p.qa.map((qa, n) => (
                      <div key={n} className="qa">
                        <strong>{qa.q}</strong>
                        <p>{qa.a}</p>
                      </div>
                    ))}
                  </div>
                ) : null}
              </div>
            ))}
            <div className="row">
              <button
                type="button"
                className="ghost"
                disabled={Boolean(busy)}
                onClick={() => setProjects([...projects, { ...blankProject }])}
              >
                + Add a project
              </button>
            </div>
          </section>

          <section className="card start">
            <h2>
              <span className="step">4</span>
              Start
            </h2>
            <p className="muted">
              The app writes your answers to the questions almost every interview asks — about
              yourself, why this company, your strengths — and keeps them ready.
              {view.answerEngine === "local" && projects.some((p) => !p.qa?.length)
                ? " Reading each new project takes about half a minute."
                : ""}
            </p>
            {view.prepQa?.length ? (
              <p className="muted">
                ✓ {view.prepQa.length} {view.prepQa.length === 1 ? "answer" : "answers"} ready (prepared {view.preparedAt}).
              </p>
            ) : null}
            <div className="row">
              <button
                type="button"
                className="primary"
                disabled={Boolean(busy)}
                onClick={() => startSession(true)}
              >
                {busy === "prepare" ? "Preparing…" : "Prepare my answers and start"}
              </button>
              <button
                type="button"
                className="ghost"
                disabled={Boolean(busy)}
                onClick={() => startSession(false)}
              >
                Skip and start now
              </button>
            </div>
          </section>
        </main>
      ) : null}

      {tab === "key" ? (
        <main className="setup-body">
          <section className="card">
            <h2>
              Google Gemini key
              <span className={view.geminiConfigured ? "pill ok" : "pill warn"}>
                {view.geminiConfigured ? "ready" : "needed"}
              </span>
            </h2>
            <p className="muted">
              Free from Google, and it takes about a minute: open Google AI Studio, sign in, press
              "Create API key", and paste it here. It is used to read your resume and as a backup
              when the laptop AI is off.
            </p>
            <p className="muted">{sourceNote(view.geminiSource, view.geminiHint)}</p>
            <div className="row">
              <input
                type="password"
                value={geminiDraft}
                spellCheck={false}
                placeholder={
                  view.geminiConfigured ? "Paste a new key to replace it" : "Paste your key"
                }
                onChange={(e) => setGeminiDraft(e.target.value)}
                onKeyDown={(e) => e.key === "Enter" && saveGemini()}
              />
              <button
                type="button"
                className="primary"
                onClick={saveGemini}
                disabled={!geminiDraft.trim() || Boolean(busy)}
              >
                {busy === "gemini" ? "Checking…" : "Save"}
              </button>
            </div>
            <div className="row">
              <button
                type="button"
                className="link"
                onClick={() => invoke("open_url", { url: GEMINI_KEY_URL })}
              >
                Get a key from Google AI Studio
              </button>
              {view.geminiSource === "settings" ? (
                <button
                  type="button"
                  className="ghost"
                  disabled={Boolean(busy)}
                  onClick={() => run("clear-gemini", "clear_gemini_key")}
                >
                  Remove saved key
                </button>
              ) : null}
            </div>
          </section>

          <section className="card">
            <h2>
              Deepgram key<span className="pill">optional</span>
            </h2>
            <p className="muted">
              Another free service that turns the interviewer's voice into text. Using it for
              listening saves your Gemini limit for answers.{" "}
              {sourceNote(view.deepgramSource, view.deepgramHint)}
            </p>
            <div className="row">
              <input
                type="password"
                value={deepgramDraft}
                spellCheck={false}
                placeholder="Paste a Deepgram key"
                onChange={(e) => setDeepgramDraft(e.target.value)}
                onKeyDown={(e) => e.key === "Enter" && saveDeepgram()}
              />
              <button type="button" onClick={saveDeepgram} disabled={Boolean(busy)}>
                Save
              </button>
            </div>
            <button
              type="button"
              className="link"
              onClick={() => invoke("open_url", { url: DEEPGRAM_KEY_URL })}
            >
              Get a Deepgram key
            </button>
          </section>

          <section className="card">
            <h2>Answer engine</h2>
            <p className="muted">
              Who writes the answers and reads the screen. Local runs on your own GPU through
              Ollama: free, no quota, nothing leaves the laptop. If it is not running, answers
              fall back to Gemini when a key is set.
            </p>
            <div className="row">
              <select
                value={view.answerEngine || "gemini"}
                disabled={Boolean(busy)}
                onChange={(e) =>
                  run(
                    "engine",
                    "set_answer_engine",
                    { engine: e.target.value, model: localModel },
                    (next) => {
                      applyView(next);
                      setNote(e.target.value === "local" ? "Answers now come from the local model." : "Answers now come from Gemini.");
                    }
                  )
                }
              >
                <option value="gemini">Gemini (online)</option>
                <option value="local">Local model (Ollama)</option>
              </select>
            </div>
            {view.answerEngine === "local" ? (
              <>
                <div className="row">
                  <input
                    value={localModel}
                    spellCheck={false}
                    placeholder="qwen3-vl:4b-instruct"
                    onChange={(e) => setLocalModel(e.target.value)}
                  />
                  <button
                    type="button"
                    disabled={Boolean(busy)}
                    onClick={() =>
                      run(
                        "engine",
                        "set_answer_engine",
                        { engine: "local", model: localModel },
                        (next) => {
                          applyView(next);
                          setNote("Model saved.");
                        }
                      )
                    }
                  >
                    Save
                  </button>
                  <button type="button" className="ghost" disabled={Boolean(busy)} onClick={checkLocal}>
                    Check
                  </button>
                </div>
                {localStatus ? (
                  <p className="muted">
                    {!localStatus.running
                      ? "Ollama is not running — open the Ollama app."
                      : localStatus.installed
                        ? `Ready: ${localStatus.model} is installed.`
                        : `${localStatus.model} is not installed. Run: ollama pull ${localStatus.model}. Installed: ${localStatus.available.join(", ") || "none"}.`}
                  </p>
                ) : null}
              </>
            ) : null}
          </section>

          <section className="card">
            <h2>Transcription engine</h2>
            <p className="muted">
              This is a quota lever, not a quality one. Transcription runs non-stop for the
              whole interview; answers are a few dozen short requests. Moving speech to
              Deepgram leaves your Gemini budget for the part where the wait is visible.
            </p>
            <div className="row">
              <select
                value={view.transcribeEngine || "auto"}
                disabled={Boolean(busy)}
                onChange={(e) =>
                  run("engine", "set_transcribe_engine", { engine: e.target.value }, (next) => {
                    applyView(next);
                    setNote("Engine saved. Press Ctrl ⇧ L again to switch it over.");
                  })
                }
              >
                <option value="auto">Auto — Gemini, then Deepgram</option>
                <option value="gemini">Gemini only</option>
                <option value="deepgram">Deepgram first — saves Gemini quota</option>
              </select>
            </div>
            <p className="muted">
              Whichever you pick, a missing key falls through to the other engine rather than
              failing.
            </p>
          </section>

          <section className="card">
            <h2>Default coding language</h2>
            <p className="muted">
              Used when neither the interviewer nor your resume names one.
            </p>
            <div className="row">
              <input
                value={language}
                spellCheck={false}
                onChange={(e) => setLanguage(e.target.value)}
                onKeyDown={(e) => e.key === "Enter" && saveLanguage()}
              />
              <button type="button" onClick={saveLanguage} disabled={Boolean(busy)}>
                Save
              </button>
            </div>
            <p className="muted path">{view.configPath}</p>
          </section>
        </main>
      ) : null}

      {tab === "profile" ? (
        <main className="setup-body">
          <section className="card">
            <h2>Resume</h2>
            <p className="muted">
              PDF, .txt or .md. Gemini reads it once and distils the card below; the full text
              never rides along with an interview answer.
            </p>
            <div className="row">
              <input
                ref={fileInput}
                type="file"
                accept=".pdf,.txt,.md,.markdown"
                disabled={Boolean(busy)}
                onChange={(e) => importResume(e.target.files && e.target.files[0])}
              />
              {busy === "resume" ? <span className="muted">Reading…</span> : null}
            </div>
            {profile.resumeName ? (
              <p className="muted">
                {profile.resumeName} · imported {profile.importedAt}
              </p>
            ) : null}
            {profile.name || profile.headline ? (
              <p className="who">
                <strong>{profile.name}</strong>
                {profile.headline ? ` — ${profile.headline}` : ""}
              </p>
            ) : null}
          </section>

          <section className="card">
            <h2>
              Profile card
              <span className={hasCard ? "pill ok" : "pill warn"}>
                {hasCard ? "in use" : "empty"}
              </span>
            </h2>
            <p className="muted">
              This rides every answer, so keep it short. Edit it freely — extraction is a starting
              point, not the last word.
            </p>
            <textarea
              rows={8}
              value={card}
              onChange={(e) => setCard(e.target.value)}
              placeholder="Backend engineer, 4 years, Java/Spring. Owned the payments service at…"
            />
          </section>

          <section className="card">
            <h2>Facts</h2>
            <p className="muted">Anything the resume left out.</p>
            <ul className="facts">
              {facts.map((fact, i) => (
                <li key={`${i}-${fact}`}>
                  <span>{fact}</span>
                  <button
                    type="button"
                    className="ghost"
                    onClick={() => setFacts(facts.filter((_, j) => j !== i))}
                  >
                    Remove
                  </button>
                </li>
              ))}
              {facts.length === 0 ? <li className="muted">No facts yet.</li> : null}
            </ul>
            <div className="row">
              <input
                value={newFact}
                placeholder="Led the migration off Oracle in 2024"
                onChange={(e) => setNewFact(e.target.value)}
                onKeyDown={(e) => e.key === "Enter" && addFact()}
              />
              <button type="button" onClick={addFact} disabled={!newFact.trim()}>
                Add
              </button>
            </div>
          </section>

          <div className="row actions">
            <button
              type="button"
              className="primary"
              disabled={Boolean(busy)}
              onClick={() =>
                run("profile", "save_profile", { card, facts }, (next) => {
                  applyView(next);
                  setNote("Profile saved.");
                })
              }
            >
              {busy === "profile" ? "Saving…" : "Save profile"}
            </button>
            <button
              type="button"
              className="ghost"
              disabled={Boolean(busy)}
              onClick={() =>
                run("clear-profile", "clear_profile", undefined, (next) => {
                  storedProfile.current = "";
                  applyView(next);
                  setNote("Profile cleared.");
                })
              }
            >
              Clear profile
            </button>
          </div>
        </main>
      ) : null}

      {tab === "company" ? (
        <main className="setup-body">
          <section className="card">
            <h2>Job description</h2>
            <p className="muted">
              Paste the posting. Gemini distils it into the brief below, which rides every
              answer — so "why do you want to work here" names their actual product and stack
              instead of guessing.
            </p>
            <textarea
              className="jd"
              rows={7}
              value={jobDraft}
              placeholder="Paste the full job posting here…"
              disabled={Boolean(busy)}
              onChange={(e) => setJobDraft(e.target.value)}
            />
            <div className="row">
              <button
                type="button"
                className="primary"
                disabled={Boolean(busy) || jobDraft.trim().length < 40}
                onClick={importJob}
              >
                {busy === "job" ? "Reading…" : "Read posting"}
              </button>
            </div>
          </section>

          <section className="card">
            <h2>Brief</h2>
            <div className="row">
              <label htmlFor="co-name">Company</label>
              <input
                id="co-name"
                value={companyName}
                placeholder="Acme"
                onChange={(e) => setCompanyName(e.target.value)}
              />
              <label htmlFor="co-role">Role</label>
              <input
                id="co-role"
                value={companyRole}
                placeholder="Backend Engineer II"
                onChange={(e) => setCompanyRole(e.target.value)}
              />
            </div>
            <textarea
              rows={10}
              value={companyCard}
              placeholder="PRODUCT / STACK / RESPONSIBILITIES / REQUIREMENTS — or let the posting fill it."
              onChange={(e) => setCompanyCard(e.target.value)}
            />
          </section>

          <section className="card">
            <h2>Notes</h2>
            <p className="muted">
              Interviewer names, round format, anything the posting left out.
            </p>
            <ul className="facts">
              {notes.map((note, i) => (
                <li key={i}>
                  <span>{note}</span>
                  <button
                    type="button"
                    className="ghost"
                    onClick={() => setNotes(notes.filter((_, at) => at !== i))}
                  >
                    Remove
                  </button>
                </li>
              ))}
            </ul>
            <div className="row">
              <input
                value={newNote}
                placeholder="Second round is system design with the team lead"
                onChange={(e) => setNewNote(e.target.value)}
                onKeyDown={(e) => e.key === "Enter" && addNote()}
              />
              <button type="button" className="ghost" onClick={addNote}>
                Add
              </button>
            </div>
          </section>

          <div className="row">
            <button
              type="button"
              className="primary"
              disabled={Boolean(busy)}
              onClick={saveCompany}
            >
              {busy === "company" ? "Saving…" : "Save company"}
            </button>
            <button
              type="button"
              className="ghost"
              disabled={Boolean(busy)}
              onClick={clearCompany}
            >
              Clear company
            </button>
          </div>
        </main>
      ) : null}

      {tab === "screen" ? (
        <main className="setup-body">
          <section className="card">
            <h2>Read the screen</h2>
            <p className="muted">
              Press <kbd>Ctrl ⇧ E</kbd> during a live coding round. The app grabs your screen,
              and Gemini reads the problem statement, whatever code you have already written,
              and any failing test — then continues your code rather than starting over.
            </p>
            <p className="muted">
              The overlay itself never appears in the shot: it is excluded from capture, which
              is also what keeps it out of a screen share.
            </p>
          </section>

          <section className="card">
            <h2>Which screen</h2>
            <div className="row">
              <select
                value={view.screenMonitor || ""}
                disabled={Boolean(busy)}
                onChange={(e) =>
                  run("monitor", "set_screen_monitor", { monitor: e.target.value }, (next) => {
                    applyView(next);
                    setNote("Screen saved.");
                  })
                }
              >
                <option value="">Primary monitor</option>
                {monitors.map((m) => (
                  <option key={m.name} value={m.name}>
                    {m.name} — {m.width}×{m.height}
                    {m.isPrimary ? " (primary)" : ""}
                  </option>
                ))}
              </select>
            </div>
            {monitors.length === 0 ? (
              <p className="muted">Looking for monitors…</p>
            ) : null}
          </section>

          <section className="card">
            <h2>Automatic capture</h2>
            <label className="check">
              <input
                type="checkbox"
                checked={Boolean(view.screenAuto)}
                disabled={Boolean(busy)}
                onChange={(e) =>
                  run("auto", "set_screen_auto", { auto: e.target.checked }, (next) => {
                    applyView(next);
                    setNote(
                      e.target.checked
                        ? "Screenshots will ride every detected coding question."
                        : "Back to hotkey only."
                    );
                  })
                }
              />
              <span>Attach a screenshot whenever a coding question is detected</span>
            </label>
            <p className="muted">
              Off by default. Every image costs tokens against your own free quota, and plenty
              of coding questions ("what is the time complexity?") need no picture at all. The
              hotkey stays available either way.
            </p>
          </section>
        </main>
      ) : null}

      {tab === "coach" ? (
        <main className="setup-body chat">
          <div className="thread" ref={scroller}>
            {messages.length === 0 ? (
              <div className="starters">
                <p className="muted">
                  Not sure where to start? Pick one. When you like an answer, press "Save for
                  interview" and the app will use it for real.
                </p>
                {STARTERS.map((text) => (
                  <button
                    key={text}
                    type="button"
                    className="starter"
                    disabled={Boolean(busy)}
                    onClick={() => send(text)}
                  >
                    {text}
                  </button>
                ))}
              </div>
            ) : null}
            {messages.map((message, i) => (
              <div key={i} className={`turn ${message.role}`}>
                <p>{message.text}</p>
                {message.role === "assistant" ? (
                  <button
                    type="button"
                    className="ghost"
                    disabled={Boolean(busy)}
                    onClick={() =>
                      run("fact", "add_fact", { fact: message.text }, (next) => {
                        storedProfile.current = "";
                        applyView(next);
                        setNote("Saved to your facts.");
                      })
                    }
                  >
                    Save for interview
                  </button>
                ) : null}
              </div>
            ))}
            {busy === "chat" ? <div className="turn assistant muted">Thinking…</div> : null}
          </div>
          <div className="row composer">
            <input
              value={draft}
              placeholder="Ask the coach about your own experience…"
              onChange={(e) => setDraft(e.target.value)}
              onKeyDown={(e) => e.key === "Enter" && send()}
            />
            <button type="button" onClick={() => send()} disabled={!draft.trim() || Boolean(busy)}>
              Send
            </button>
          </div>
        </main>
      ) : null}
      </div>
    </div>
  );
}
