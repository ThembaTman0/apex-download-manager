import { useEffect, useMemo, useReducer, useRef, useState } from "react";
import {
  useReactTable,
  getCoreRowModel,
  getSortedRowModel,
  getFilteredRowModel,
  flexRender,
  createColumnHelper,
  type SortingState,
} from "@tanstack/react-table";
import { useVirtualizer } from "@tanstack/react-virtual";
import * as ContextMenu from "@radix-ui/react-context-menu";
import {
  CalendarClock,
  ChevronUp,
  ChevronDown,
  ChevronsUp,
  ChevronsDown,
  Copy,
  ExternalLink,
  FileDown,
  FileVideo,
  FileArchive,
  FileImage,
  File,
  FolderOpen,
  Info,
  Link2,
  Pause,
  Play,
  RotateCcw,
  ShieldAlert,
  ShieldCheck,
  Trash2,
} from "lucide-react";
import { cn } from "@/lib/utils";
import { formatBytes, formatSpeed, formatETA } from "@/lib/utils";
import { useDownloadsStore, useFilteredDownloads } from "@/stores/downloadsStore";
import { StatusBadge } from "./StatusBadge";
import { ProgressCell } from "./ProgressCell";
import type { Download } from "@/types";
import { Checkbox } from "@/components/ui/Checkbox";

const helper = createColumnHelper<Download>();

const typeIcon = (type: string) => {
  const t = type.toUpperCase();
  const cls = "w-4 h-4 text-ink-muted";
  if (["MKV", "MP4", "AVI", "MOV", "WEBM"].includes(t)) return <FileVideo className={cls} />;
  if (["ZIP", "RAR", "7Z", "TAR", "GZ"].includes(t)) return <FileArchive className={cls} />;
  if (["PNG", "JPG", "JPEG", "GIF", "WEBP"].includes(t)) return <FileImage className={cls} />;
  if (["ISO", "EXE", "MSI", "DMG", "DEB", "RPM", "APPIMAGE"].includes(t)) return <FileDown className={cls} />;
  return <File className={cls} />;
};

const ROW_HEIGHT = 37;

export function DownloadsTable() {
  const filtered = useFilteredDownloads();
  const { selectedIds, toggleSelect, selectAll, clearSelection } = useDownloadsStore();
  const allDownloads = useDownloadsStore((s) => s.downloads);
  // Queue positions come from the whole list, not the filtered view: a search
  // that hides half the queue must not renumber what is left.
  const queuePositions = useMemo(() => {
    const waiting = allDownloads
      .filter((d) => d.status === "queued")
      .sort(
        (a, b) =>
          (a.queueOrder ?? a.createdAt.getTime()) -
          (b.queueOrder ?? b.createdAt.getTime())
      );
    return new Map(waiting.map((d, i) => [d.id, i]));
  }, [allDownloads]);
  const queueLength = queuePositions.size;
  const [sorting, setSorting] = useState<SortingState>([]);
  const scrollRef = useRef<HTMLDivElement>(null);
  // Anchor of the last keyboard move, so ↑/↓ continue from where the user was.
  const keyboardAnchor = useRef<string | null>(null);

  const allSelected = filtered.length > 0 && filtered.every((d) => selectedIds.has(d.id));

  const columns = useMemo(
    () => [
      helper.display({
        id: "select",
        size: 40,
        header: () => (
          <Checkbox
            checked={allSelected}
            onChange={allSelected ? clearSelection : selectAll}
            aria-label={allSelected ? "Deselect all downloads" : "Select all downloads"}
            size="sm"
          />
        ),
        cell: ({ row }) => (
          <Checkbox
            checked={selectedIds.has(row.original.id)}
            onChange={() => toggleSelect(row.original.id)}
            onClick={(e) => e.stopPropagation()}
            aria-label={`Select ${row.original.name}`}
            size="sm"
          />
        ),
      }),
      helper.display({
        id: "icon",
        size: 36,
        header: () => null,
        cell: ({ row }) => typeIcon(row.original.type),
      }),
      helper.accessor("name", {
        header: "Name",
        size: 280,
        cell: (info) => (
          <span className="flex items-center gap-1.5 max-w-[260px]">
            {info.row.original.url.startsWith("http://") && (
              <ShieldAlert
                className="w-3.5 h-3.5 text-warning/80 shrink-0"
                aria-label="Insecure connection (HTTP)"
              />
            )}
            <span
              className="text-sm text-ink font-medium truncate"
              title={info.row.original.error ?? info.getValue()}
            >
              {info.getValue()}
            </span>
          </span>
        ),
      }),
      helper.accessor("type", {
        header: "Type",
        size: 80, // fits APPIMAGE
        cell: (info) => (
          <span className="text-xs text-ink-muted font-mono">{info.getValue()}</span>
        ),
      }),
      helper.accessor("sizeBytes", {
        header: "Size",
        size: 80,
        cell: (info) => (
          <span className="text-xs text-ink-muted tabular-nums">
            {info.getValue() > 0 ? formatBytes(info.getValue()) : "-"}
          </span>
        ),
      }),
      helper.display({
        id: "progress",
        header: "Progress",
        size: 160,
        cell: ({ row }) => (
          <ProgressCell
            progress={row.original.progress}
            status={row.original.status}
            segments={row.original.segmentStates}
          />
        ),
      }),
      helper.accessor("speedBytesPerSec", {
        header: "Speed",
        size: 90,
        cell: (info) => (
          <span className="text-xs tabular-nums text-info">
            {info.getValue() > 0 ? formatSpeed(info.getValue()) : "-"}
          </span>
        ),
      }),
      helper.accessor("etaSeconds", {
        header: "ETA",
        size: 70,
        cell: (info) => (
          <span className="text-xs tabular-nums text-ink-muted">{formatETA(info.getValue())}</span>
        ),
      }),
      helper.accessor("status", {
        header: "Status",
        size: 110,
        cell: (info) => {
          const d = info.row.original;
          if (d.status === "queued" && d.startAt && d.startAt > Date.now()) {
            return (
              <span
                className="inline-flex items-center gap-1.5 text-[11px] text-ink-mid"
                title={new Date(d.startAt).toLocaleString()}
              >
                <CalendarClock className="w-3 h-3 text-ink-muted" />
                Scheduled
              </span>
            );
          }
          const pos = queuePositions.get(d.id);
          if (pos !== undefined) {
            return (
              <span
                className="inline-flex items-center gap-1.5 text-[11px] text-ink-mid"
                title={`Position ${pos + 1} of ${queueLength} in the queue`}
              >
                <span className="w-1.5 h-1.5 rounded-full shrink-0 bg-ink-dim" />
                Queued
                <span className="text-ink-faint tabular-nums">#{pos + 1}</span>
              </span>
            );
          }
          return <StatusBadge status={info.getValue()} id={info.row.original.id} />;
        },
      }),
      helper.accessor("modifiedAt", {
        header: "Modified",
        size: 90,
        cell: (info) => (
          <span className="text-xs tabular-nums text-ink-muted">
            {info.getValue().toLocaleDateString()}
          </span>
        ),
      }),
    ],
    [
      allSelected,
      selectedIds,
      toggleSelect,
      selectAll,
      clearSelection,
      queuePositions,
      queueLength,
    ]
  );

  const table = useReactTable({
    data: filtered,
    columns,
    // Stable ids: the default (array index) shifts whenever the list
    // changes, which re-keys every cell and remounts it - restarting each
    // progress bar's animation from 0 on every update.
    getRowId: (d) => d.id,
    state: { sorting },
    onSortingChange: setSorting,
    getCoreRowModel: getCoreRowModel(),
    getSortedRowModel: getSortedRowModel(),
    getFilteredRowModel: getFilteredRowModel(),
  });

  const rows = table.getRowModel().rows;

  // Rows are windowed so a multi-thousand-item history stays smooth.
  const virtualizer = useVirtualizer({
    count: rows.length,
    getScrollElement: () => scrollRef.current,
    estimateSize: () => ROW_HEIGHT,
    overscan: 12,
    // The scroller mounts inside an animated page transition and the
    // ResizeObserver's first callback can lag, which would flash an empty
    // table. A generous assumed rect makes the first paint render rows;
    // the observer corrects the window once it fires.
    initialRect: { width: 1200, height: 900 },
  });

  // React 19 + StrictMode can swallow the rerender triggered by the
  // virtualizer's first ResizeObserver callback, leaving the tbody empty
  // until the next unrelated state change. Nudge one repaint after the
  // observer has settled; harmless when everything already rendered.
  const [, forceRender] = useReducer((x: number) => x + 1, 0);
  useEffect(() => {
    virtualizer.measure();
    const raf = requestAnimationFrame(() => forceRender());
    const t = setTimeout(forceRender, 150);
    return () => {
      cancelAnimationFrame(raf);
      clearTimeout(t);
    };
  }, [virtualizer]);

  // ↑/↓ move the selection through the visible (sorted + filtered) order;
  // Shift extends, Home/End jump. Complements the global shortcuts in App.
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (!["ArrowDown", "ArrowUp", "Home", "End"].includes(e.key)) return;
      if (e.ctrlKey || e.metaKey || e.altKey) return;
      const t = e.target as HTMLElement;
      if (
        t instanceof HTMLInputElement ||
        t instanceof HTMLTextAreaElement ||
        t instanceof HTMLSelectElement ||
        t.isContentEditable ||
        // The arrows move inside an open right-click menu, not in the list.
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
      const order = rows.map((r) => r.original.id);
      if (order.length === 0) return;
      e.preventDefault();

      const anchorId =
        keyboardAnchor.current && s.selectedIds.has(keyboardAnchor.current)
          ? keyboardAnchor.current
          : order.find((id) => s.selectedIds.has(id)) ?? null;
      const anchorIdx = anchorId ? order.indexOf(anchorId) : -1;

      let nextIdx: number;
      if (e.key === "Home") nextIdx = 0;
      else if (e.key === "End") nextIdx = order.length - 1;
      else if (anchorIdx === -1) nextIdx = e.key === "ArrowDown" ? 0 : order.length - 1;
      else if (e.key === "ArrowDown") nextIdx = Math.min(order.length - 1, anchorIdx + 1);
      else nextIdx = Math.max(0, anchorIdx - 1);

      const nextId = order[nextIdx];
      keyboardAnchor.current = nextId;
      if (e.shiftKey && anchorIdx !== -1) {
        if (!s.selectedIds.has(nextId)) s.toggleSelect(nextId);
      } else {
        s.selectOnly(nextId);
      }
      if (s.detailsId) s.setDetailsId(nextId);
      virtualizer.scrollToIndex(nextIdx, { align: "auto" });
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [rows, virtualizer]);

  // A plain click toggles one row; Shift+click adds every row between the
  // last clicked (or arrow-keyed) row and this one, in the visible order.
  const onRowClick = (id: string, shift: boolean) => {
    const s = useDownloadsStore.getState();
    const order = rows.map((r) => r.original.id);
    const from = keyboardAnchor.current ? order.indexOf(keyboardAnchor.current) : -1;
    const to = order.indexOf(id);
    if (shift && from !== -1 && to !== -1) {
      const next = new Set(s.selectedIds);
      const [lo, hi] = from < to ? [from, to] : [to, from];
      for (let i = lo; i <= hi; i++) next.add(order[i]);
      useDownloadsStore.setState({ selectedIds: next });
    } else {
      s.toggleSelect(id);
    }
    keyboardAnchor.current = id;
  };

  const virtualRows = virtualizer.getVirtualItems();
  const paddingTop = virtualRows.length > 0 ? virtualRows[0].start : 0;
  const paddingBottom =
    virtualRows.length > 0
      ? virtualizer.getTotalSize() - virtualRows[virtualRows.length - 1].end
      : 0;

  return (
    <div ref={scrollRef} className="flex-1 overflow-auto">
      <table className="w-full border-collapse table-fixed">
        <thead className="sticky top-0 z-10">
          <tr className="bg-surface/95 backdrop-blur-sm border-b border-white/[0.06]">
            {table.getFlatHeaders().map((header) => (
              <th
                key={header.id}
                scope="col"
                style={{ width: header.getSize() }}
                aria-sort={
                  header.column.getIsSorted() === "asc"
                    ? "ascending"
                    : header.column.getIsSorted() === "desc"
                      ? "descending"
                      : undefined
                }
                className="px-3 py-2 text-left text-[11px] font-medium text-ink-muted whitespace-nowrap"
              >
                {header.column.getCanSort() ? (
                  <button
                    onClick={header.column.getToggleSortingHandler()}
                    className="flex items-center gap-1 hover:text-ink transition-colors"
                  >
                    {flexRender(header.column.columnDef.header, header.getContext())}
                    {header.column.getIsSorted() === "asc" ? (
                      <ChevronUp className="w-3 h-3" />
                    ) : header.column.getIsSorted() === "desc" ? (
                      <ChevronDown className="w-3 h-3" />
                    ) : null}
                  </button>
                ) : (
                  flexRender(header.column.columnDef.header, header.getContext())
                )}
              </th>
            ))}
          </tr>
        </thead>
        <tbody>
          {paddingTop > 0 && (
            <tr aria-hidden="true">
              <td style={{ height: paddingTop, padding: 0 }} colSpan={columns.length} />
            </tr>
          )}
          {virtualRows.map((vRow) => {
            const row = rows[vRow.index];
            return (
              <TableRow
                key={row.original.id}
                row={row}
                selected={selectedIds.has(row.original.id)}
                measureRef={virtualizer.measureElement}
                index={vRow.index}
                queuePos={queuePositions.get(row.original.id)}
                queueLength={queueLength}
                onRowClick={onRowClick}
              />
            );
          })}
          {paddingBottom > 0 && (
            <tr aria-hidden="true">
              <td style={{ height: paddingBottom, padding: 0 }} colSpan={columns.length} />
            </tr>
          )}
        </tbody>
      </table>
      {filtered.length === 0 && (
        <div className="flex flex-col items-center justify-center h-48 text-ink-muted">
          <FileDown className="w-10 h-10 mb-3 opacity-20" />
          <p className="text-sm font-medium">No downloads yet</p>
          <p className="text-xs text-ink-faint mt-1">Click “Add URL” to start one</p>
        </div>
      )}
    </div>
  );
}

interface RowProps {
  row: { original: Download; getVisibleCells: () => any[] };
  selected: boolean;
  measureRef: (el: HTMLTableRowElement | null) => void;
  index: number;
  /** Zero-based place in the queue; undefined when the row is not waiting. */
  queuePos?: number;
  queueLength: number;
  onRowClick: (id: string, shift: boolean) => void;
}

function TableRow({
  row,
  selected,
  measureRef,
  index,
  queuePos,
  queueLength,
  onRowClick,
}: RowProps) {
  const d = row.original;
  const {
    pauseDownload,
    resumeDownload,
    restartDownload,
    openFile,
    showInFolder,
    copyUrls,
    removeDownloads,
    setChecksumTarget,
    setScheduleTarget,
    setDetailsId,
    editDownloadUrl,
    moveInQueue,
  } = useDownloadsStore();
  // Finished, but the file was moved or deleted since (#33): offer getting it
  // back instead of opening or deleting a file that isn't there.
  const missing = useDownloadsStore(
    (s) => d.status === "completed" && s.missingIds.includes(d.id)
  );

  const canPause = d.status === "downloading" || d.status === "queued";
  const canResume = d.status === "paused" || d.status === "failed";
  const canSchedule = d.status !== "completed" && d.status !== "merging";
  // Same rule as the replace button in Properties: not while it's running.
  const canRefreshUrl =
    d.status !== "completed" &&
    d.status !== "downloading" &&
    d.status !== "pausing" &&
    d.status !== "merging";

  return (
    <ContextMenu.Root>
      <ContextMenu.Trigger asChild>
        <tr
          ref={measureRef}
          data-index={index}
          aria-selected={selected}
          onClick={(e) => onRowClick(d.id, e.shiftKey)}
          // Shift+click would otherwise also highlight the text in between.
          onMouseDown={(e) => {
            if (e.shiftKey) e.preventDefault();
          }}
          onDoubleClick={() => {
            if (d.status === "completed") openFile(d.id);
            else setDetailsId(d.id);
          }}
          className={cn(
            "border-b border-white/[0.04] cursor-pointer transition-colors group",
            selected ? "bg-white/[0.05]" : "hover:bg-white/[0.025]"
          )}
        >
          {row.getVisibleCells().map((cell: any) => (
            <td
              key={cell.id}
              style={{ width: cell.column.getSize() }}
              className="px-3 py-2 overflow-hidden"
            >
              {flexRender(cell.column.columnDef.cell, cell.getContext())}
            </td>
          ))}
        </tr>
      </ContextMenu.Trigger>
      <ContextMenu.Portal>
        <ContextMenu.Content
          // Leave focus where the chosen action put it (e.g. the address
          // field Refresh Address opens) instead of returning it to the row.
          onCloseAutoFocus={(e) => e.preventDefault()}
          className="z-50 min-w-[190px] rounded-xl bg-raised border border-white/[0.08] shadow-2xl shadow-black/50 p-1.5 text-sm">
          {missing ? (
            <MenuItem
              icon={RotateCcw}
              label="Download Again"
              onSelect={() => restartDownload(d.id)}
            />
          ) : (
            <MenuItem
              icon={ExternalLink}
              label="Open"
              disabled={d.status !== "completed"}
              onSelect={() => openFile(d.id)}
            />
          )}
          <MenuItem
            icon={FolderOpen}
            label="Show in Folder"
            onSelect={() => showInFolder(d.id)}
          />
          <MenuItem icon={Copy} label="Copy URL" onSelect={() => copyUrls([d.id])} />
          <MenuItem icon={Info} label="Properties" onSelect={() => setDetailsId(d.id)} />
          {canRefreshUrl && (
            <MenuItem
              icon={Link2}
              label="Refresh Address…"
              onSelect={() => editDownloadUrl(d.id)}
            />
          )}
          {d.status === "completed" && (
            <MenuItem
              icon={ShieldCheck}
              label="Verify Checksum…"
              onSelect={() => setChecksumTarget(d)}
            />
          )}
          <Separator />
          {queuePos !== undefined && queueLength > 1 && (
            <>
              <MenuItem
                icon={ChevronsUp}
                label="Move to Top"
                disabled={queuePos === 0}
                onSelect={() => moveInQueue(d.id, "top")}
              />
              <MenuItem
                icon={ChevronUp}
                label="Move Up"
                disabled={queuePos === 0}
                onSelect={() => moveInQueue(d.id, "up")}
              />
              <MenuItem
                icon={ChevronDown}
                label="Move Down"
                disabled={queuePos === queueLength - 1}
                onSelect={() => moveInQueue(d.id, "down")}
              />
              <MenuItem
                icon={ChevronsDown}
                label="Move to Bottom"
                disabled={queuePos === queueLength - 1}
                onSelect={() => moveInQueue(d.id, "bottom")}
              />
              <Separator />
            </>
          )}
          {canSchedule && (
            <MenuItem
              icon={CalendarClock}
              label="Schedule…"
              onSelect={() => setScheduleTarget(d)}
            />
          )}
          {canPause && (
            <MenuItem icon={Pause} label="Pause" onSelect={() => pauseDownload(d.id)} />
          )}
          {canResume && (
            <MenuItem icon={Play} label="Resume" onSelect={() => resumeDownload(d.id)} />
          )}
          {!missing && (
          <MenuItem
            icon={RotateCcw}
            label="Restart"
            onSelect={async () => {
              // Restart throws the downloaded data away: easy to hit by
              // accident in this menu, so ask when there's something to lose.
              if (d.status !== "completed" && d.downloadedBytes > 0) {
                const ok = await confirmRestart(d.name, d.downloadedBytes);
                if (!ok) return;
              }
              restartDownload(d.id);
            }}
          />
          )}
          <Separator />
          <MenuItem
            icon={Trash2}
            label={missing ? "Remove from List" : "Remove"}
            danger
            onSelect={() => removeDownloads([d.id], false)}
          />
          {!missing && (
            <MenuItem
              icon={Trash2}
              label="Remove + Delete File"
              danger
              onSelect={() => removeDownloads([d.id], true)}
            />
          )}
        </ContextMenu.Content>
      </ContextMenu.Portal>
    </ContextMenu.Root>
  );
}

function Separator() {
  return <ContextMenu.Separator className="h-px bg-white/[0.06] my-1" />;
}

function MenuItem({
  icon: Icon,
  label,
  danger,
  disabled,
  onSelect,
}: {
  icon: React.ElementType;
  label: string;
  danger?: boolean;
  disabled?: boolean;
  onSelect: () => void;
}) {
  return (
    <ContextMenu.Item
      disabled={disabled}
      onSelect={onSelect}
      className={cn(
        "flex items-center gap-2.5 px-2.5 py-1.5 rounded-lg outline-none cursor-pointer transition-colors",
        disabled
          ? "opacity-30 cursor-not-allowed"
          : danger
          ? "text-error-soft data-[highlighted]:bg-error/10"
          : "text-ink-mid data-[highlighted]:bg-white/[0.06] data-[highlighted]:text-ink"
      )}
    >
      <Icon className="w-3.5 h-3.5" />
      {label}
    </ContextMenu.Item>
  );
}

/** Ask before Restart discards a partial download. Native dialog in the app;
 *  the browser's confirm box in the demo build if the dialog plugin is absent. */
async function confirmRestart(name: string, bytes: number): Promise<boolean> {
  const message = `Restart "${name}"? The ${formatBytes(bytes)} already downloaded will be discarded and it will start again from the beginning.`;
  try {
    const { ask } = await import("@tauri-apps/plugin-dialog");
    return await ask(message, {
      title: "Restart download",
      kind: "warning",
      okLabel: "Restart",
      cancelLabel: "Keep progress",
    });
  } catch {
    return window.confirm(message);
  }
}
