// T3.19 — compile-time frontend mirror of the model and speech-engine shapes.
//
// The Rust side serializes `ModelInfo` (ipc/commands.rs) and the settings
// `asr` section (store/settings.rs); nothing in Vitest crosses that bridge, so
// these shapes are pinned as a TypeScript contract. A mismatch fails
// `pnpm typecheck` (tsc -b), which is where this file goes red and green.
//
// CONTRACT FOR THE IMPLEMENTER (src/lib/ipc.ts)
//   ModelInfo gains        engine: "whisper" | "tinyasr";  languages: string[]
//                          downloading: boolean (always sent: a download of
//                          the model is running, started from any window)
//   Settings["asr"] gains  localEngine: "tinyasr" | "whisper"
//   updateSettings accepts a nested partial patch ({ asr: { localEngine } }),
//   because `update_settings` deep-merges; a full `asr` object must not be
//   required from callers.
// The voice-detector manifest entries (engine "vad") never reach the frontend.

import { describe, expect, it } from "vitest";

import type { ModelInfo, Settings, updateSettings } from "./ipc";

type Equal<Left, Right> =
  (<Value>() => Value extends Left ? 1 : 2) extends <
    Value,
  >() => Value extends Right ? 1 : 2
    ? true
    : false;
type Assert<Condition extends true> = Condition;
type SettingsPatch = Parameters<typeof updateSettings>[0];

const modelInfoContract: Assert<
  Equal<
    ModelInfo,
    {
      id: string;
      label: string;
      sizeBytes: number;
      installed: boolean;
      path?: string;
      engine: "whisper" | "tinyasr";
      languages: string[];
      downloading: boolean;
    }
  >
> = true;

const asrSettingsContract: Assert<
  Equal<
    Settings["asr"],
    {
      localEngine: "tinyasr" | "whisper";
      localModel: string;
      effectiveLocalModel: string | null;
      cloudProvider: string;
      language: string;
    }
  >
> = true;

// The exact patches the Settings window sends.
const localEnginePatch: SettingsPatch = { asr: { localEngine: "whisper" } };
const languagePatch: SettingsPatch = { asr: { language: "es" } };
const modePatch: SettingsPatch = { mode: "local" };

const TINYASR_PACK: ModelInfo = {
  id: "tinyasr-en-es-it-pt",
  label: "TinyASR Multilingual",
  sizeBytes: 34_138_702,
  installed: false,
  engine: "tinyasr",
  languages: ["en", "es", "it", "pt"],
  downloading: false,
};

describe("T3.19 model and speech-engine TypeScript contract", () => {
  it("t3_19_model_info_carries_engine_languages_and_downloading", () => {
    expect(modelInfoContract).toBe(true);
    expect(Object.keys(TINYASR_PACK).sort()).toEqual([
      "downloading",
      "engine",
      "id",
      "installed",
      "label",
      "languages",
      "sizeBytes",
    ]);
  });

  it("t3_19_settings_asr_carries_the_local_engine_and_accepts_nested_patches", () => {
    expect(asrSettingsContract).toBe(true);
    expect(localEnginePatch).toEqual({ asr: { localEngine: "whisper" } });
    expect(languagePatch).toEqual({ asr: { language: "es" } });
    expect(modePatch).toEqual({ mode: "local" });
  });

  it("t3_19_model_info_rejects_the_voice_detector_engine_at_compile_time", () => {
    const hidden: ModelInfo = {
      ...TINYASR_PACK,
      // @ts-expect-error "vad" entries are filtered by the backend and are not a ModelInfo engine.
      engine: "vad",
    };
    expect(hidden.id).toBe(TINYASR_PACK.id);
  });

  it("t3_19_model_info_requires_downloading_at_compile_time", () => {
    const { downloading: _downloading, ...withoutFlag } = TINYASR_PACK;
    // @ts-expect-error the backend always sends `downloading`.
    const incomplete: ModelInfo = withoutFlag;
    expect(incomplete.id).toBe(TINYASR_PACK.id);
  });

  it("t3_19_settings_reject_an_unknown_local_engine_at_compile_time", () => {
    const patch: SettingsPatch = {
      // @ts-expect-error only "tinyasr" and "whisper" are local engines.
      asr: { localEngine: "vosk" },
    };
    expect(patch).toBeDefined();
  });
});
