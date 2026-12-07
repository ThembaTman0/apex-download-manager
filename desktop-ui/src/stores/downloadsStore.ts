import { useMemo } from "react";
import { create } from "zustand";
import type {
  Category,
  DiskUsage,
  Download,
  NavItem,
  QueueMove,
  Settings,
  SpeedSample,
} from "@/types";
import { backend } from "@/services/backend";
import { categoryForType } from "@/lib/utils";

const SPEED_HISTORY_LENGTH = 120; // ~2 minutes at 1 sample/s

interface DownloadsState {
  downloads: Download[];
  selectedIds: Set<string>;
  searchQuery: string;
  activeNav: NavItem;
  settings: Settings | null;
  diskUsage: DiskUsage | null;
  speedHistory: SpeedSample[];
  addDialogOpen: boolean;
  videoDialogOpen: boolean;
  deleteDialogOpen: boolean;
  lastError: string | null;
  /** URL to pre-fill the Add dialog with (from clipboard toast). */
  pendingUrl: string | null;
  /** URL to pre-fill the Grab Video dialog with (from the extension). */
  pendingVideoUrl: string | null;
  /** Whether the extension sent site cookies with the grab (enables the
   *  "retry using your browser sign-in" fallback for gated videos). */
  pendingVideoHasCookies: boolean;
  /** URL the clipboard watcher spotted; shown as a toast. */
  clipboardUrl: string | null;
  scheduleTarget: Download | null;
  checksumTarget: Download | null;
  /** Download whose properties panel is open. */
  detailsId: string | null;
  statusFilter: "all" | "active" | "scheduled" | "completed" | "failed";
  categoryFilter: "all" | Category;
  /** Pending post-queue action ("sleep"/"hibernate"/"shutdown") awaiting countdown. */
  queueEmptyAction: string | null;

  init: () => Promise<void>;
  setSearchQuery: (q: string) => void;
  setActiveNav: (nav: NavItem) => void;
  setAddDialogOpen: (open: boolean) => void;
  setVideoDialogOpen: (open: boolean) => void;
  setDeleteDialogOpen: (open: boolean) => void;
  setLastError: (e: string | null) => void;
  setPendingUrl: (url: string | null) => void;
  setClipboardUrl: (url: string | null) => void;
  setScheduleTarget: (d: Download | null) => void;
  setChecksumTarget: (d: Download | null) => void;
  setDetailsId: (id: string | null) => void;
  /** Download whose address field Properties should open in edit mode. */
  urlEditId: string | null;
  /** Open Properties for `id` with the replace-address field ready. */
  editDownloadUrl: (id: string | null) => void;
  setStatusFilter: (
    f: "all" | "active" | "scheduled" | "completed" | "failed"
  ) => void;
  setCategoryFilter: (f: "all" | Category) => void;
  setQueueEmptyAction: (a: string | null) => void;
  scheduleDownload: (id: string, startAt: number | null) => Promise<void>;
  setDownloadSpeedLimit: (id: string, kbps: number) => Promise<void>;
  toggleSelect: (id: string) => void;
  selectOnly: (id: string) => void;
  selectAll: () => void;
  clearSelection: () => void;

  addDownload: (url: string, saveDir?: string, fileName?: string) => Promise<void>;
  addVideo: (
    url: string,
    title: string,
    ext: string,
    selector: string,
    saveDir?: string,
    subtitleLang?: string
  ) => Promise<string>;
  pauseDownload: (id: string) => Promise<void>;
  resumeDownload: (id: string) => Promise<void>;
  restartDownload: (id: string) => Promise<void>;
  moveInQueue: (id: string, direction: QueueMove) => Promise<void>;
  /** Point a download at a fresh address and resume it. Throws on rejection
   *  so the panel can show why inline instead of only in a toast. */
  setDownloadUrl: (id: string, url: string) => Promise<void>;
  removeDownloads: (ids: string[], deleteFile: boolean) => Promise<void>;
  pauseAll: () => Promise<void>;
  resumeAll: () => Promise<void>;
  /** Resume a selection in queue order (#75). */
  resumeDownloads: (ids: string[]) => Promise<void>;
  retryFailed: () => Promise<void>;
  /** Completed downloads whose file is gone (#33). */
  missingIds: string[];
  refreshMissing: () => Promise<void>;
  openFile: (id: string) => Promise<void>;
  showInFolder: (id: string) => Promise<void>;
  copyUrls: (ids: string[]) => Promise<void>;

  loadSettings: () => Promise<void>;
  saveSettings: (s: Settings) => Promise<void>;
  refreshDiskUsage: () => Promise<void>;
}

function sortDownloads(list: Download[]): Download[] {
  return [...list].sort((a, b) => b.createdAt.getTime() - a.createdAt.getTime());
}

let initialized = false;

export const useDownloadsStore = create<DownloadsState>((set, get) => ({
  downloads: [],
  selectedIds: new Set(),
  searchQuery: "",
  activeNav: "downloads",
  settings: null,
  diskUsage: null,
  speedHistory: [],
  addDialogOpen: false,
  videoDialogOpen: false,
  deleteDialogOpen: false,
  lastError: null,
  pendingUrl: null,
  pendingVideoUrl: null,
  pendingVideoHasCookies: false,
  clipboardUrl: null,
  scheduleTarget: null,
  checksumTarget: null,
  detailsId: null,
  urlEditId: null,
  statusFilter: "all",
  categoryFilter: "all",
  queueEmptyAction: null,

  init: async () => {
    if (initialized) return;
    initialized = true;
    try {
      const [downloads, settings, diskUsage] = await Promise.all([
        backend.listDownloads(),
        backend.getSettings(),
        backend.getDiskUsage().catch(() => null),
      ]);
      set({ downloads: sortDownloads(downloads), settings, diskUsage });
      get().refreshMissing();
      // Re-check when Apex regains focus, e.g. after deleting files in Explorer.
      window.addEventListener("focus", () => get().refreshMissing());
    } catch (e) {
      set({ lastError: String(e) });
    }

    await backend.onDownloadChanged((d) => {
      set((s) => {
        const exists = s.downloads.some((x) => x.id === d.id);
        const downloads = exists
          ? s.downloads.map((x) => (x.id === d.id ? d : x))
          : sortDownloads([d, ...s.downloads]);
        return { downloads };
      });
    });

    await backend.onDownloadRemoved((id) => {
      set((s) => ({
        downloads: s.downloads.filter((d) => d.id !== id),
        selectedIds: new Set([...s.selectedIds].filter((i) => i !== id)),
      }));
    });

    await backend.onClipboardUrl((url) => {
      // Ignore URLs we already track; don't interrupt an open dialog.
      const { downloads, addDialogOpen } = get();
      if (addDialogOpen || downloads.some((d) => d.url === url)) return;
      set({ clipboardUrl: url });
    });

    await backend.onHotkeyAddUrl(() => {
      // The backend already brought the window up. With no pending URL the
      // dialog pre-fills from the clipboard itself.
      if (get().addDialogOpen) return;
      set({ pendingUrl: null, clipboardUrl: null, addDialogOpen: true });
    });

    await backend.onGrabVideo(({ url, hasCookies }) => {
      // Re-fire while the dialog is up just refreshes the pre-fill; the
      // dialog effect keys on pendingVideoUrl.
      set({
        pendingVideoUrl: url,
        pendingVideoHasCookies: hasCookies,
        videoDialogOpen: true,
      });
    });

    await backend.onQueueEmpty((action) => {
      set({ queueEmptyAction: action });
    });

    // Sample aggregate speed once per second for the analytics chart.
    setInterval(() => {
      const { downloads } = get();
      const speed = downloads
        .filter((d) => d.status === "downloading")
        .reduce((a, d) => a + d.speedBytesPerSec, 0);
      set((s) => ({
        speedHistory: [
          ...s.speedHistory.slice(-(SPEED_HISTORY_LENGTH - 1)),
          { time: Date.now(), speed },
        ],
      }));
    }, 1000);

    // Disk usage changes slowly; refresh once a minute.
    setInterval(() => {
      get().refreshDiskUsage();
    }, 60_000);
  },

  setSearchQuery: (q) => set({ searchQuery: q, selectedIds: new Set() }),
  setActiveNav: (nav) => set({ activeNav: nav }),
  setAddDialogOpen: (open) =>
    set((s) => ({
      addDialogOpen: open,
      pendingUrl: open ? s.pendingUrl : null,
    })),
  setVideoDialogOpen: (open) =>
    set((s) => ({
      videoDialogOpen: open,
      pendingVideoUrl: open ? s.pendingVideoUrl : null,
      pendingVideoHasCookies: open ? s.pendingVideoHasCookies : false,
    })),
  setDeleteDialogOpen: (open) => set({ deleteDialogOpen: open }),
  setLastError: (e) => set({ lastError: e }),
  setPendingUrl: (url) => set({ pendingUrl: url }),
  setClipboardUrl: (url) => set({ clipboardUrl: url }),
  setScheduleTarget: (d) => set({ scheduleTarget: d }),
  setChecksumTarget: (d) => set({ checksumTarget: d }),
  setDetailsId: (id) => set({ detailsId: id }),
  editDownloadUrl: (id) =>
    set(id ? { detailsId: id, urlEditId: id } : { urlEditId: null }),
  setStatusFilter: (f) => set({ statusFilter: f, selectedIds: new Set() }),
  setCategoryFilter: (f) => set({ categoryFilter: f, selectedIds: new Set() }),
  setQueueEmptyAction: (a) => set({ queueEmptyAction: a }),

  scheduleDownload: async (id, startAt) => {
    try {
      await backend.scheduleDownload(id, startAt);
    } catch (e) {
      set({ lastError: String(e) });
    }
  },

  moveInQueue: async (id, direction) => {
    try {
      await backend.moveInQueue(id, direction);
    } catch (e) {
      set({ lastError: String(e) });
    }
  },

  setDownloadUrl: async (id, url) => {
    // Deliberately not swallowed: the caller shows the reason next to the
    // field the user just typed into, which is where they are looking.
    await backend.setDownloadUrl(id, url);
  },

  setDownloadSpeedLimit: async (id, kbps) => {
    try {
      await backend.setDownloadSpeedLimit(id, kbps);
    } catch (e) {
      set({ lastError: String(e) });
    }
  },

  toggleSelect: (id) =>
    set((s) => {
      const next = new Set(s.selectedIds);
      if (next.has(id)) {
        next.delete(id);
      } else {
        next.add(id);
      }
      return { selectedIds: next };
    }),

  selectOnly: (id) => set({ selectedIds: new Set([id]) }),

  // Only what the current tab, type and search show (#38).
  selectAll: () =>
    set((s) => ({
      selectedIds: new Set(
        filterDownloads(s.downloads, { ...s, categoryRules: s.settings?.categoryRules }).map((d) => d.id)
      ),
    })),

  clearSelection: () => set({ selectedIds: new Set() }),

  addDownload: async (url, saveDir, fileName) => {
    const d = await backend.addDownload(url, saveDir, fileName);
    set((s) => ({
      downloads: s.downloads.some((x) => x.id === d.id)
        ? s.downloads.map((x) => (x.id === d.id ? d : x))
        : sortDownloads([d, ...s.downloads]),
    }));
  },

  addVideo: async (url, title, ext, selector, saveDir, subtitleLang) => {
    const d = await backend.addVideo(
      url,
      title,
      ext,
      selector,
      saveDir,
      subtitleLang
    );
    set((s) => ({
      downloads: s.downloads.some((x) => x.id === d.id)
        ? s.downloads.map((x) => (x.id === d.id ? d : x))
        : sortDownloads([d, ...s.downloads]),
    }));
    return d.id;
  },

  pauseDownload: async (id) => {
    try {
      await backend.pauseDownload(id);
    } catch (e) {
      set({ lastError: String(e) });
    }
  },

  resumeDownload: async (id) => {
    try {
      await backend.resumeDownload(id);
    } catch (e) {
      set({ lastError: String(e) });
    }
  },

  restartDownload: async (id) => {
    try {
      await backend.restartDownload(id);
    } catch (e) {
      set({ lastError: String(e) });
    }
  },

  removeDownloads: async (ids, deleteFile) => {
    for (const id of ids) {
      try {
        await backend.removeDownload(id, deleteFile);
      } catch (e) {
        set({ lastError: String(e) });
      }
    }
    set((s) => ({
      selectedIds: new Set([...s.selectedIds].filter((i) => !ids.includes(i))),
    }));
  },

  pauseAll: async () => {
    try {
      await backend.pauseAll();
    } catch (e) {
      set({ lastError: String(e) });
    }
  },

  resumeAll: async () => {
    try {
      await backend.resumeAll();
    } catch (e) {
      set({ lastError: String(e) });
    }
  },

  resumeDownloads: async (ids) => {
    if (ids.length === 0) return;
    try {
      await backend.resumeDownloads(ids);
    } catch (e) {
      set({ lastError: String(e) });
    }
  },

  missingIds: [],
  refreshMissing: async () => {
    try {
      set({ missingIds: await backend.missingFiles() });
    } catch {
      // best effort: no marker rather than a wrong one
    }
  },

  retryFailed: async () => {
    try {
      await backend.retryFailed();
    } catch (e) {
      set({ lastError: String(e) });
    }
  },

  openFile: async (id) => {
    try {
      await backend.openDownload(id);
    } catch (e) {
      set({ lastError: String(e) });
    }
  },

  showInFolder: async (id) => {
    try {
      await backend.showInFolder(id);
    } catch (e) {
      set({ lastError: String(e) });
    }
  },

  copyUrls: async (ids) => {
    const { downloads } = get();
    const urls = downloads
      .filter((d) => ids.includes(d.id))
      .map((d) => d.url)
      .join("\n");
    if (!urls) return;
    const { writeText } = await import("@tauri-apps/plugin-clipboard-manager");
    await writeText(urls);
  },

  loadSettings: async () => {
    try {
      set({ settings: await backend.getSettings() });
    } catch (e) {
      set({ lastError: String(e) });
    }
  },

  saveSettings: async (s) => {
    const saved = await backend.updateSettings(s);
    set({ settings: saved });
  },

  refreshDiskUsage: async () => {
    try {
      set({ diskUsage: await backend.getDiskUsage() });
    } catch {
      // non-critical
    }
  },
}));

export const useFilteredDownloads = (): Download[] => {
  const downloads = useDownloadsStore((s) => s.downloads);
  const searchQuery = useDownloadsStore((s) => s.searchQuery);
  const statusFilter = useDownloadsStore((s) => s.statusFilter);
  const categoryFilter = useDownloadsStore((s) => s.categoryFilter);
  const categoryRules = useDownloadsStore((s) => s.settings?.categoryRules);
  return useMemo(
    () => filterDownloads(downloads, { searchQuery, statusFilter, categoryFilter, categoryRules }),
    [downloads, searchQuery, statusFilter, categoryFilter, categoryRules]
  );
};

/** The rows the downloads list shows for the current tab, type and search.
 *  Shared by the table and selectAll, so "select all" can never reach a
 *  download the user can't see (#38). */
export function filterDownloads(
  downloads: Download[],
  f: Pick<DownloadsState, "searchQuery" | "statusFilter" | "categoryFilter"> & {
    categoryRules: Parameters<typeof categoryForType>[1];
  }
): Download[] {
  const { searchQuery, statusFilter, categoryFilter, categoryRules } = f;
  const q = searchQuery.toLowerCase();
  return downloads.filter((d) => {
    if (q && !d.name.toLowerCase().includes(q) && !d.url.toLowerCase().includes(q)) {
      return false;
    }
    if (statusFilter === "active") {
      const scheduledForLater =
        d.status === "queued" && d.startAt && d.startAt > Date.now();
      if (
        scheduledForLater ||
        !["downloading", "pausing", "queued", "merging", "paused"].includes(d.status)
      ) {
        return false;
      }
    }
    if (statusFilter === "completed" && d.status !== "completed") return false;
    if (statusFilter === "failed" && d.status !== "failed") return false;
    if (
      statusFilter === "scheduled" &&
      !(d.status === "queued" && d.startAt && d.startAt > Date.now())
    ) {
      return false;
    }
    if (
      categoryFilter !== "all" &&
      categoryForType(d.type, categoryRules) !== categoryFilter
    ) {
      return false;
    }
    return true;
  });
}
