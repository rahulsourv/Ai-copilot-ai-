import React from "react";
import ReactDOM from "react-dom/client";
import App from "./App";
import Setup from "./Setup";
import "./App.css";

// Both windows load the same bundle; the label decides which one this is.
// Outside Tauri (plain `vite dev`) there is no label, so fall back to the
// overlay.
function currentLabel() {
  try {
    return window.__TAURI_INTERNALS__.metadata.currentWindow.label;
  } catch {
    return "main";
  }
}

async function start() {
  // In a plain browser under `vite dev`, stand in for the Tauri runtime so the
  // UI can be worked on without a native build. Compiled out of production.
  if (import.meta.env.DEV && !window.__TAURI_INTERNALS__) {
    await import("./dev/tauriMock.js");
  }

  const Root = currentLabel() === "setup" ? Setup : App;
  ReactDOM.createRoot(document.getElementById("root")).render(
    <React.StrictMode>
      <Root />
    </React.StrictMode>
  );
}

start();
