import { useEffect, useRef, useState } from "react";
import { AnimatePresence, motion } from "framer-motion";
import { AlertTriangle, X } from "lucide-react";
import { Sidebar } from "@/components/layout/Sidebar";
import { TopBar } from "@/components/layout/TopBar";
import { Toolbar } from "@/components/layout/Toolbar";
import { StatusBar } from "@/components/layout/StatusBar";
import { AddUrlDialog } from "@/components/dialogs/AddUrlDialog";
import { GrabVideoDialog } from "@/components/dialogs/GrabVideoDialog";
import { DeleteDialog } from "@/components/dialogs/DeleteDialog";
import { ChecksumDialog } from "@/components/dialogs/ChecksumDialog";
import { ScheduleDialog } from "@/components/dialogs/ScheduleDialog";
import { WelcomeDialog } from "@/components/dialogs/WelcomeDialog";
import { CommandPalette } from "@/components/dialogs/CommandPalette";
import { ClipboardToast, QueueActionToast } from "@/components/ui/Toasts";
import { DashboardPage } from "@/pages/Dashboard";
import { DownloadsPage } from "@/pages/Downloads";
import { SettingsPage } from "@/pages/Settings";
import { backend } from "@/services/backend";
import { useDownloadsStore } from "@/stores/downloadsStore";

// WebKitGTK only shows a transparent window when the compositor plays along
// (KDE often doesn't), and then the rounded corners sit on opaque squares.
// Square corners are the native look on Linux anyway.
const ROUNDED_WINDOW = !navigator.userAgent.includes("Linux");

/** Window zoom levels for Ctrl + / Ctrl -, remembered across restarts. */
const ZOOM_STEPS = [0.8, 0.9, 1, 1.1, 1.25, 1.5];
const ZOOM_KEY = "apex-zoom";

/** How long the error toast stays once you've had it in view: time to read
 *  it (about 5 words a second plus a beat), between 8 and 15 seconds. */
function errorToastMs(message: string): number {
  const words = message.trim().split(/\s+/).length;
  return Math.min(15_000, Math.max(8_000, 7_000 + words * 200));
}

const pageMap: Record<string, React.ReactNode> = {
  dashboard: <DashboardPage />,
  downloads: <DownloadsPage />,
  settings: <SettingsPage />,
};

export default function App() {
  const activeNav = useDownloadsStore((s) => s.activeNav);
  const init = useDownloadsStore((s) => s.init);
  const lastError = useDownloadsStore((s) => s.lastError);
  const setLastError = useDownloadsStore((s) => s.setLastError);
  // The error toast hides itself once you've had time to read it. Time only
  // counts while Apex is in front and neither the pointer nor the keyboard
  // focus is on the toast, so an error raised in the background still waits
  // for you, and one you're reading never vanishes under you.
  const [errorHovered, setErrorHovered] = useState(false);
  const [errorFocused, setErrorFocused] = useState(false);
  const errorHeldRef = useRef(false);
  errorHeldRef.current = errorHovered || errorFocused;
  useEffect(() => {
    // A toast that vanished under the pointer or focus fires no leave/blur.
    setErrorHovered(false);
    setErrorFocused(false);
    if (!lastError) return;
    const limit = errorToastMs(lastError);
    let seen = 0;
    const t = setInterval(() => {
      if (document.hasFocus() && !document.hidden && !errorHeldRef.current) {
        seen += 500;
        if (seen >= limit) setLastError(null);
      }
    }, 500);
    return () => clearInterval(t);
  }, [lastError, setLastError]);
  // Ctrl + / Ctrl - zoom the whole window, Ctrl 0 resets; remembered.
  useEffect(() => {
    const apply = (z: number) =>
      import("@tauri-apps/api/webview")
        .then(({ getCurrentWebview }) => getCurrentWebview().setZoom(z))
        .catch(() => {});
    const saved = Number(localStorage.getItem(ZOOM_KEY));
    let level = ZOOM_STEPS.includes(saved) ? saved : 1;
    if (level !== 1) apply(level);
    const onKey = (e: KeyboardEvent) => {
      if (!(e.ctrlKey || e.metaKey) || e.altKey) return;
      const i = ZOOM_STEPS.indexOf(level);
      let next = level;
      if (e.key === "=" || e.key === "+") next = ZOOM_STEPS[Math.min(i + 1, ZOOM_STEPS.length - 1)];
      else if (e.key === "-" || e.key === "_") next = ZOOM_STEPS[Math.max(i - 1, 0)];
      else if (e.key === "0") next = 1;
      else return;
      e.preventDefault();
      if (next === level) return;
      level = next;
      localStorage.setItem(ZOOM_KEY, String(level));
      apply(level);
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, []);
  const [updateVersion, setUpdateVersion] = useState<string | null>(null);
  const [updateNote, setUpdateNote] = useState<string | null>(null);
  const [updateBusy, setUpdateBusy] = useState(false);

  useEffect(() => {
    init();
  }, [init]);

  // The window is created hidden (tauri.conf.json visible:false) so
  // WebView2's opaque-white first paint never flashes through the
  // transparent, rounded-corner window before this dark theme is up.
  // Two rAFs guarantee the browser has actually painted this frame
  // before we tell Rust to reveal it. WebKitGTK (Linux) runs no rAF
  // callbacks for a window that isn't shown, so there a hidden window
  // would wait forever; the timer reveals it anyway. Revealing twice is
  // harmless, and on Windows the rAFs win long before the timer.
  useEffect(() => {
    let sent = false;
    const reveal = () => {
      if (sent) return;
      sent = true;
      backend.signalFrontendReady();
    };
    requestAnimationFrame(() => requestAnimationFrame(reveal));
    const t = setTimeout(reveal, 500);
    return () => clearTimeout(t);
  }, []);

  // Quiet update check shortly after launch, then every 6 hours - Apex is
  // tray-resident and can run for weeks, so a launch-only check would leave
  // long-running instances permanently behind. (No-op in dev / offline.)
  useEffect(() => {
    const quietCheck = async () => {
      try {
        if (!(await backend.updaterEnabled())) return;
        const { check } = await import("@tauri-apps/plugin-updater");
        const update = await check();
        if (update) {
          setUpdateVersion(update.version);
          // latest.json `notes` = full release notes; the first content
          // line is the one-line teaser shown in the toast.
          const teaser = (update.body ?? "")
            .split("\n")
            .map((l) => l.replace(/^[#>\s*-]+/, "").trim())
            .find((l) => l.length > 0);
          setUpdateNote(teaser ?? null);
        }
      } catch {
        // unsigned dev build or no network - ignore
      }
    };
    const t = setTimeout(quietCheck, 10_000);
    const i = setInterval(quietCheck, 6 * 3_600_000);
    return () => {
      clearTimeout(t);
      clearInterval(i);
    };
  }, []);

  const installUpdate = async () => {
    setUpdateBusy(true);
    try {
      const { check } = await import("@tauri-apps/plugin-updater");
      const update = await check();
      if (update) {
        await update.downloadAndInstall();
        const { relaunch } = await import("@tauri-apps/plugin-process");
        await relaunch();
      }
      setUpdateVersion(null);
    } catch (e) {
      setLastError(String(e));
      setUpdateBusy(false);
    }
  };

  // Keyboard shortcuts: Del delete · Space pause/resume · Ctrl+A select all
  // · Enter open · Esc clear selection / close panel.
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      const t = e.target as HTMLElement;
      if (
        t instanceof HTMLInputElement ||
        t instanceof HTMLTextAreaElement ||
        t instanceof HTMLSelectElement ||
        t.isContentEditable ||
        // An open right-click menu has the keyboard: Space there picks an
        // item and must not also pause the selected download.
        t.closest?.('[role="menu"]')
      ) {
        return;
      }
      const s = useDownloadsStore.getState();
      if (
        s.addDialogOpen ||
        s.videoDialogOpen ||
        s.deleteDialogOpen ||
        s.checksumTarget ||
        s.scheduleTarget
      ) {
        return;
      }
      const selected = s.downloads.filter((d) => s.selectedIds.has(d.id));

      if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "n") {
        e.preventDefault();
        s.setAddDialogOpen(true);
      } else if (
        (e.ctrlKey || e.metaKey) &&
        e.key.toLowerCase() === "f" &&
        s.activeNav !== "downloads"
      ) {
        e.preventDefault();
        s.setActiveNav("downloads");
        setTimeout(() => window.dispatchEvent(new Event("apex:focus-search")), 80);
      } else if (e.key === "Delete" && selected.length > 0) {
        s.setDeleteDialogOpen(true);
      } else if (e.key === " " && selected.length > 0) {
        e.preventDefault();
        const toResume: string[] = [];
        for (const d of selected) {
          if (d.status === "downloading" || d.status === "queued") {
            s.pauseDownload(d.id);
          } else if (d.status === "paused" || d.status === "failed") {
            toResume.push(d.id);
          }
        }
        // One call, so the engine starts them in queue order (#75).
        void s.resumeDownloads(toResume);
      } else if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "a") {
        e.preventDefault();
        s.selectAll();
      } else if (e.key === "Enter" && selected.length === 1 && selected[0].status === "completed") {
        s.openFile(selected[0].id);
      } else if (e.key === "Escape") {
        s.clearSelection();
        s.setDetailsId(null);
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, []);

  // Drop a URL anywhere on the window to start a download.
  useEffect(() => {
    const onDragOver = (e: DragEvent) => e.preventDefault();
    const onDrop = (e: DragEvent) => {
      e.preventDefault();
      const text =
        e.dataTransfer?.getData("text/uri-list") ||
        e.dataTransfer?.getData("text/plain") ||
        "";
      const url = text.split(/[\r\n]/).find((l) => /^https?:\/\/\S+$/i.test(l.trim()));
      if (url) {
        const s = useDownloadsStore.getState();
        s.setPendingUrl(url.trim());
        s.setAddDialogOpen(true);
      }
    };
    window.addEventListener("dragover", onDragOver);
    window.addEventListener("drop", onDrop);
    return () => {
      window.removeEventListener("dragover", onDragOver);
      window.removeEventListener("drop", onDrop);
    };
  }, []);

  return (
    <div className={`flex flex-col h-screen bg-bg overflow-hidden ${ROUNDED_WINDOW ? "rounded-[10px]" : ""}`}>
      <TopBar />
      <div className="flex flex-1 overflow-hidden">
        {/* Sidebar column */}
        <div className="flex flex-col h-full bg-surface border-r border-white/[0.06] w-56 shrink-0">
          <Sidebar />
        </div>

        {/* Main content */}
        <main className="flex flex-col flex-1 overflow-hidden">
          {activeNav === "downloads" && <Toolbar />}
          {/* Enter-only fade on page switch. An AnimatePresence mode="wait"
              crossfade here wedged under React 19 StrictMode (the exit's
              completion was swallowed, leaving the old page stuck at
              opacity 0), so pages swap instantly and fade in. */}
          <motion.div
            key={activeNav}
            initial={{ opacity: 0 }}
            animate={{ opacity: 1 }}
            transition={{ duration: 0.12 }}
            className="flex flex-col flex-1 overflow-hidden"
          >
            {pageMap[activeNav]}
          </motion.div>
        </main>
      </div>
      <StatusBar />

      <AddUrlDialog />
      <GrabVideoDialog />
      <DeleteDialog />
      <ChecksumDialog />
      <ScheduleDialog />
      <WelcomeDialog />
      <CommandPalette />
      <ClipboardToast />
      <QueueActionToast />

      {/* Update-available toast */}
      <AnimatePresence>
        {updateVersion && (
          <motion.div
            role="status"
            aria-live="polite"
            initial={{ opacity: 0, y: 20 }}
            animate={{ opacity: 1, y: 0 }}
            exit={{ opacity: 0, y: 20 }}
            className="fixed bottom-10 left-1/2 -translate-x-1/2 z-50 rounded-xl bg-raised border border-accent/30 shadow-2xl shadow-black/50 px-4 py-3 flex items-center gap-3"
          >
            <div className="flex flex-col gap-0.5 min-w-0 max-w-72">
              <p className="text-xs text-ink-mid">
                Apex v{updateVersion} is available.
                <button
                  onClick={() =>
                    import("@tauri-apps/plugin-opener").then(({ openUrl }) =>
                      openUrl(
                        `https://github.com/ThembaTman0/apex-download-manager-releases/releases/tag/v${updateVersion}`,
                      ),
                    )
                  }
                  className="ml-1.5 text-accent hover:underline"
                >
                  What's new →
                </button>
              </p>
              {updateNote && (
                <p className="text-[11px] text-ink-muted truncate" title={updateNote}>
                  {updateNote}
                </p>
              )}
            </div>
            <button
              onClick={installUpdate}
              disabled={updateBusy}
              className="px-3 py-1.5 rounded-lg bg-accent hover:bg-accent-hover text-on-accent text-xs font-semibold disabled:opacity-60 transition-colors"
            >
              {updateBusy ? "Installing…" : "Install & Restart"}
            </button>
            <button
              onClick={() => setUpdateVersion(null)}
              aria-label="Dismiss update notification"
              className="text-ink-muted hover:text-ink transition-colors"
            >
              <X className="w-3.5 h-3.5" />
            </button>
          </motion.div>
        )}
      </AnimatePresence>

      {/* Error toast */}
      <AnimatePresence>
        {lastError && (
          <motion.div
            role="alert"
            initial={{ opacity: 0, y: 20 }}
            animate={{ opacity: 1, y: 0 }}
            exit={{ opacity: 0, y: 20 }}
            onMouseEnter={() => setErrorHovered(true)}
            onMouseLeave={() => setErrorHovered(false)}
            onFocus={() => setErrorFocused(true)}
            onBlur={() => setErrorFocused(false)}
            className="fixed bottom-16 right-10 z-50 max-w-sm rounded-xl bg-raised border border-error/30 shadow-2xl shadow-black/50 px-4 py-3 flex items-start gap-2.5"
          >
            <AlertTriangle className="w-4 h-4 text-error-soft shrink-0 mt-0.5" />
            <p className="text-xs text-ink-mid break-words flex-1">{lastError}</p>
            <button
              onClick={() => setLastError(null)}
              aria-label="Dismiss error"
              className="p-1.5 -m-1.5 rounded-md text-ink-muted hover:text-ink hover:bg-white/[0.06] transition-colors shrink-0"
            >
              <X className="w-3.5 h-3.5" />
            </button>
          </motion.div>
        )}
      </AnimatePresence>
    </div>
  );
}
