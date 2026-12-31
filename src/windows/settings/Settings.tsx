// T3.2 — Settings window: dual-engine mode selection (FR-1.1).
// T3.19 — local engine, dictation language and the speech-models panel.
//
// The remaining tabs arrive with their owning tasks (T4/T5/T6); this slice
// makes the §8.3 `mode`, `asr.localEngine` and `asr.language` keys reachable.

import { useEffect, useRef, useState } from "react";
import { getSettings, updateSettings, type Settings, type SettingsPatch } from "../../lib/ipc";
import { languageName, packFor, SPEECH_ENGINES, type SpeechEngine } from "../../lib/models";
import { useModelDownload, type ModelDownloads } from "../../lib/useModelDownload";
import { ModelsPanel } from "./Models";

const MODES = ["auto", "local", "cloud"] as const;
const AUTO_LANGUAGE = "auto";

/** The settings this window edits, each saved on its own. */
const FIELDS = {
  mode: {
    name: "Mode",
    fallback: "auto",
    patch: (mode: string): SettingsPatch => ({ mode }),
    // Answers from older backends and test doubles can lack whole sections.
    read: (settings: Partial<Settings>) => settings.mode,
  },
  localEngine: {
    name: "Local engine",
    fallback: "tinyasr",
    patch: (localEngine: string): SettingsPatch => ({ asr: { localEngine: localEngine as SpeechEngine } }),
    read: (settings: Partial<Settings>) => settings.asr?.localEngine,
  },
  language: {
    name: "Language",
    fallback: AUTO_LANGUAGE,
    patch: (language: string): SettingsPatch => ({ asr: { language } }),
    read: (settings: Partial<Settings>) => settings.asr?.language,
  },
} as const;

type Field = keyof typeof FIELDS;
type Values = Record<Field, string>;

const FIELD_NAMES = Object.keys(FIELDS) as Field[];
const readValues = (settings: Partial<Settings>, fallback: (field: Field) => string) =>
  Object.fromEntries(
    FIELD_NAMES.map((field) => [field, FIELDS[field].read(settings) ?? fallback(field)]),
  ) as Values;
const DEFAULTS = readValues({}, (field) => FIELDS[field].fallback);

export function Settings({ get = getSettings, save = updateSettings }: {
  get?: () => Promise<Settings>;
  // Method syntax: callers may pass a handler typed for a narrower patch.
  save?(patch: SettingsPatch): Promise<Settings>;
}) {
  const [values, setValues] = useState<Values>(DEFAULTS);
  const [error, setError] = useState<string | null>(null);
  // The values last known to be stored, which a failed save falls back to.
  const persisted = useRef<Values>(DEFAULTS);
  const latestChange = useRef<Record<Field, number>>({ mode: 0, localEngine: 0, language: 0 });
  // Saves run one at a time, so the store ends up with the last choice made.
  const saving = useRef(Promise.resolve());
  const downloads = useModelDownload();

  useEffect(() => {
    let active = true;
    get()
      .then((s) => {
        if (!active) return;
        persisted.current = readValues(s, (field) => FIELDS[field].fallback);
        setValues(persisted.current);
      })
      .catch(() => {
        if (active) setError("Settings could not be loaded.");
      });
    return () => {
      active = false;
    };
  }, [get]);

  const change = (field: Field, next: string) => {
    const { name, patch, read } = FIELDS[field];
    const changeId = ++latestChange.current[field];
    const show = (value: string) => setValues((shown) => ({ ...shown, [field]: value }));
    show(next);
    saving.current = saving.current
      .then(async () => save(patch(next)))
      .then(
        (settings) => {
          persisted.current = { ...persisted.current, [field]: read(settings) ?? next };
          // A newer choice is still on its way to the store; leave it shown.
          if (changeId !== latestChange.current[field]) return;
          show(persisted.current[field]);
          setError(null);
        },
        () => {
          if (changeId !== latestChange.current[field]) return;
          show(persisted.current[field]);
          setError(`${name} change could not be saved.`);
        },
      );
  };

  const models = downloads.models ?? [];
  const languages = [
    ...new Set([AUTO_LANGUAGE, ...models.flatMap((model) => model.languages), values.language]),
  ];

  return (
    <div data-testid="window-settings" className="h-full w-full overflow-y-auto p-4">
      <h1 className="mb-4 text-lg font-semibold">Settings</h1>
      {error && (
        // Keep messages non-sensitive (PRD §12 P-3).
        <p role="alert" data-testid="settings-error" className="mb-3 text-sm text-red-400">
          {error}
        </p>
      )}
      {/* Each label is a sibling of its control, so its name is the label text alone. */}
      <div className="space-y-3">
        <div className="flex items-center gap-3 text-sm">
          <label htmlFor="mode-select">Engine mode</label>
          <select
            id="mode-select"
            data-testid="mode-select"
            value={values.mode}
            onChange={(e) => change("mode", e.target.value)}
          >
            {MODES.map((m) => (
              <option key={m} value={m}>
                {m}
              </option>
            ))}
          </select>
        </div>
        <div className="flex items-center gap-3 text-sm">
          <label htmlFor="local-engine-select">Local engine</label>
          <select
            id="local-engine-select"
            value={values.localEngine}
            onChange={(e) => change("localEngine", e.target.value)}
          >
            {SPEECH_ENGINES.map(({ engine, name }) => (
              <option key={engine} value={engine}>
                {name}
              </option>
            ))}
          </select>
        </div>
        <div className="flex items-center gap-3 text-sm">
          <label htmlFor="language-select">Language</label>
          <select
            id="language-select"
            value={values.language}
            onChange={(e) => change("language", e.target.value)}
          >
            {languages.map((code) => (
              <option key={code} value={code}>
                {code === AUTO_LANGUAGE ? "Auto" : languageName(code)}
              </option>
            ))}
          </select>
        </div>
        {values.localEngine === "tinyasr" && (
          <LanguagePackNote language={values.language} downloads={downloads} />
        )}
      </div>
      <ModelsPanel downloads={downloads} />
    </div>
  );
}

/**
 * TinyASR only understands the languages of an installed pack and is never
 * opened in another language. Without a pack for the chosen language the
 * session runs on the configured Whisper model when that one is installed
 * (asr/engines.rs `installed_local_files`), and otherwise does not start
 * (ASR-NOMODEL): say so before it happens.
 */
function LanguagePackNote({ language, downloads }: { language: string; downloads: ModelDownloads }) {
  const { models, active } = downloads;
  // Unknown until the models are listed.
  if (models === null) return null;
  // "auto" is English for TinyASR; packs are keyed by the bare language.
  const code = language === AUTO_LANGUAGE ? "en" : language.toLowerCase().split(/[-_]/)[0]!;
  if (packFor(models.filter((model) => model.installed), code)) return null;
  const pack = packFor(models, code);
  const name = languageName(code);
  // True whichever of the two happens; which Whisper model is installed is
  // not this note's to work out.
  const meanwhile =
    "dictation falls back to the configured Whisper model if that is installed, and otherwise does not start.";

  return (
    <div role="note" aria-label="Language pack" className="flex items-center gap-3 rounded-lg border p-3 text-sm">
      {pack ? (
        <>
          <p>
            {name} dictation with TinyASR needs a language pack, which must be downloaded first. Until then{" "}
            {meanwhile}
          </p>
          {active?.id !== pack.id && (
            <button
              type="button"
              className="flex-none rounded border px-2 py-1 text-xs disabled:opacity-50"
              disabled={active !== null}
              onClick={() => downloads.start(pack.id)}
            >
              Download {pack.label}
            </button>
          )}
        </>
      ) : (
        <p>
          There is no TinyASR language pack for {name}: {meanwhile} Choose another language, or use the Whisper
          engine.
        </p>
      )}
    </div>
  );
}
