// T3.19 — what the screens say about speech models (FR-1.2): which entries are
// shown, which one is recommended, sizes, language names and failure texts.

import type { ModelInfo } from "./ipc";

export type SpeechEngine = ModelInfo["engine"];

/** Display order and names of the local engines. */
export const SPEECH_ENGINES: ReadonlyArray<{ engine: SpeechEngine; name: string }> = [
  { engine: "tinyasr", name: "TinyASR" },
  { engine: "whisper", name: "Whisper" },
];

/**
 * Only entries of a local speech engine are shown. The backend hides its
 * helper files (the voice detector); one that slips through is dropped here.
 */
export function speechModels(listed: readonly ModelInfo[]): ModelInfo[] {
  return listed.filter((model) => SPEECH_ENGINES.some(({ engine }) => engine === model.engine));
}

/** The first TinyASR model, installed or not, that understands `language`. */
export function packFor(models: readonly ModelInfo[], language: string): ModelInfo | undefined {
  return models.find((model) => model.engine === "tinyasr" && model.languages.includes(language));
}

/** The model a new user is offered: the first TinyASR pack with English. */
export function recommendedModel(models: readonly ModelInfo[]): ModelInfo | undefined {
  return packFor(models, "en");
}

/** Decimal units, as download sizes are quoted: "34 MB", "1.6 GB". */
export function formatSize(bytes: number): string {
  const megabytes = Math.round(bytes / 1_000_000);
  return megabytes < 1000 ? `${megabytes} MB` : `${(bytes / 1_000_000_000).toFixed(1)} GB`;
}

const languageNames = new Intl.DisplayNames(["en"], { type: "language" });

/** English name of a language code; the code itself when it has none. */
export function languageName(code: string): string {
  try {
    return languageNames.of(code) ?? code;
  } catch {
    // Not a well-formed language tag.
    return code;
  }
}

/**
 * The code of a failed command or `app:error`, or null when it carries none.
 * Backend messages can hold paths and URLs and are never shown (PRD §12 P-3).
 */
export function errorCode(error: unknown): string | null {
  const code = (error as { code?: unknown } | null)?.code;
  return typeof code === "string" ? code : null;
}

/** "Download failed (ASR-LOAD)", or just "Download failed" without a code. */
export function withCode(text: string, code: string | null): string {
  return code === null ? text : `${text} (${code})`;
}
