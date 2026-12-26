import { type ClassValue, clsx } from "clsx";
import { twMerge } from "tailwind-merge";

export function cn(...inputs: ClassValue[]) {
  return twMerge(clsx(inputs));
}

export function formatBytes(bytes: number): string {
  if (bytes === 0) return "0 B";
  const k = 1024;
  const sizes = ["B", "KB", "MB", "GB", "TB"];
  const i = Math.floor(Math.log(bytes) / Math.log(k));
  return `${parseFloat((bytes / Math.pow(k, i)).toFixed(1))} ${sizes[i]}`;
}

// Rounds down, so that 100% means finished: 99.6% is still downloading.
export function formatPercent(progress: number): string {
  return `${Math.floor(progress)}%`;
}

export function formatSpeed(bytesPerSec: number): string {
  return `${formatBytes(bytesPerSec)}/s`;
}

import type { Category, CategoryRule } from "@/types";

// Mirrors category_for_type in src-tauri/src/models.rs.
export function categoryForType(
  type: string,
  rules?: CategoryRule[]
): Category {
  const t = type.toUpperCase();
  // A rule the user wrote wins over the built-in table below, so the filter
  // chips agree with where the engine actually files things.
  const claimed = rules?.find((r) =>
    r.extensions.some((e) => e.trim().toUpperCase() === t)
  );
  if (claimed) return claimed.category;
  if (["MP4", "MKV", "AVI", "MOV", "WEBM", "WMV", "FLV", "M4V"].includes(t)) return "Video";
  if (["MP3", "FLAC", "WAV", "M4A", "AAC", "OGG", "WMA"].includes(t)) return "Music";
  if (["EXE", "MSI", "DMG", "PKG", "DEB", "RPM", "APK", "ISO", "IMG", "MSU", "APPIMAGE"].includes(t)) return "Programs";
  if (["ZIP", "RAR", "7Z", "TAR", "GZ", "BZ2", "XZ", "CAB"].includes(t)) return "Archives";
  if (["PDF", "DOC", "DOCX", "XLS", "XLSX", "PPT", "PPTX", "TXT", "EPUB", "CSV", "MD"].includes(t)) return "Documents";
  if (["JPG", "JPEG", "PNG", "GIF", "WEBP", "SVG", "BMP", "TIFF"].includes(t)) return "Images";
  return "Other";
}

// Errors that usually mean the address stopped working (signed links that
// expired, a session that ended) rather than a network problem. Matches
// both "server returned 403 Forbidden" and reqwest's "(410 Gone)" wording,
// and the engine's "The link opened a web page, not the file".
export function looksLikeExpiredLink(error: string | null | undefined): boolean {
  return !!error && /\b(401|403|404|410)\b|opened a web page/.test(error);
}

export function formatETA(seconds: number): string {
  if (seconds <= 0) return "--";
  if (seconds < 60) return `${seconds}s`;
  if (seconds < 3600) return `${Math.floor(seconds / 60)}m ${seconds % 60}s`;
  return `${Math.floor(seconds / 3600)}h ${Math.floor((seconds % 3600) / 60)}m`;
}
