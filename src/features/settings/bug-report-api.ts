import { api } from "@/lib/api";

export const MAX_DETAILS_LENGTH = 1000;

export const UNSAFE_DETAILS_MESSAGE =
  "Please remove any links, HTML, or database-like text from your description.";

// Client-side guard only; the backend must still validate and parameterize.
const UNSAFE_DETAILS =
  /(<\s*script|<\/\s*script|javascript\s*:|\bon\w+\s*=|\bunion\s+select\b|\bselect\b[\s\S]*\bfrom\b|'\s*or\s+['"\d]|--|\/\*|\*\/|;\s*(drop|delete|update|insert)\b|\$\{|<[^>]+>)/i;

export const REPORT_OPTIONS = [
  { value: "transfer-failed", label: "Transfer failed or stuck", hint: "A send or receive never finished." },
  { value: "app-crashed", label: "App crashed or froze", hint: "VilSend closed unexpectedly or stopped responding." },
  { value: "device", label: "Device not showing up", hint: "A device is missing or cannot be paired." },
  { value: "download", label: "Download or file problem", hint: "Saved files are missing, corrupt, or in the wrong place." },
  { value: "other", label: "Something else", hint: "Tell us what happened below." },
] as const;

export type ReportCategory = (typeof REPORT_OPTIONS)[number]["value"];

export function sanitizeDetails(value: string): string {
  // eslint-disable-next-line no-control-regex
  const cleaned = value.replace(/[\u0000-\u0008\u000B\u000C\u000E-\u001F\u007F]/g, "");
  return cleaned.slice(0, MAX_DETAILS_LENGTH);
}

export function isUnsafeDetails(value: string): boolean {
  return UNSAFE_DETAILS.test(value);
}

export async function submitBugReport(category: ReportCategory, details: string) {
  const { data } = await api.post<{ success?: boolean; message?: string; id?: string }>("/reports", {
    category,
    details,
  });
  return data;
}
