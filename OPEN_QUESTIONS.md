# OPEN_QUESTIONS.md — WhisperSpree

Entry format: PRD §16.4. Standing resolutions are read at session start.

## Q1 — Private repo vs macOS CI minutes (status: RESOLVED)
Task: T0.0   PRD: §17.5 / LOOP §6
Context: CI must run on a GitHub-hosted macOS runner for every PR (now `macos-15`; originally `macos-14`, which GitHub retired on 2026-11-02). The GitHub repo (Muminur/whisperspree) is private; macOS Actions minutes bill at 10× on private repos (free tier ≈ 200 effective macOS-minutes/month). A full M0–M6 delivery will exceed that quota.
Options: A) make the repo public (free standard-runner minutes) B) stay private and accept quota/billing C) stay private with maximal caching, accept risk of CI stalls.
Chosen (conservative): B/C — repo stays private per owner's setup; CI caching maximized. Marker: none (process, not code).
Note (2026-07-22): server-side branch protection on `main` returned 403 (free plan + private repo). PR-only merges are enforced by process (merger agent) until the repo goes public or the plan is upgraded.
Resolution: 2026-07-23 — first CI run was blocked by the billing/spending limit (macOS jobs never started). Owner chose to make the repo PUBLIC **temporarily**: revert to PRIVATE after v0.1.0 delivery (owner instruction, 2026-07-23; tracked as a post-R6 step). Visibility flipped, branch protection enabled on main (required check: the GATE job; force-pushes and deletions blocked), CI re-run.

## Q5 — CI Node version: LOOP §6 says Node 20, pnpm 11 needs ≥22.13 (status: RESOLVED)
Task: T0.1   PRD: §4.1 / §17.5 (PLANNING §6: "Node.js 20+")
Context: The repo's pinned package manager was `pnpm@11.15.1` (node>=22.13) while LOOP/PRD allows Node 20+, so CI on Node 20 could fail at toolchain setup.
Options: A) CI matrix Node 22 LTS (PRD "20+" permits it) B) downgrade pnpm to 10 (risks lockfile/toolchain drift vs the dev machine).
Chosen (conservative): A was used for early bootstrap stability, then corrected by T0.5 remediation to keep Node at 20+ with an engine-compatible pnpm 10.x path for CI.
Resolution: `packageManager` is now `pnpm@10.34.0`, `.github/workflows/ci.yml` pins `pnpm/action-setup` to `10.34.0`, and CI runs Node 20.

## Q6 — §14 has no explicit `recoverable` column; mapping derived (status: RESOLVED)
Task: T0.2   PRD: §14 / §9.2 (`app:error {recoverable}`)
Context: The `app:error` event carries `recoverable: bool`, but the §14 matrix has no recoverable column. Derived from the §14 rule ("recoverable errors never crash the session task") plus each row's Recovery column: a code is recoverable when the session continues/degrades without user unblocking.
Options: A) all errors recoverable B) per-row derivation.
Chosen (conservative): B — recoverable:true = MIC-DEV, ASR-SLOW, NET-STREAM, LLM-AUTH, LLM-TIMEOUT, LLM-VERIFY, INJ-FAIL, DB-IO, SEC-FIELD, AX-PERM (continues via clipboard_only); recoverable:false = MIC-PERM, HK-PERM, ASR-NOMODEL, ASR-LOAD. Marker: // PRD-QUESTION(Q6) at the mapping in error.rs.
Resolution: pinned by tests error::recoverable_flag_matches_matrix; revisit only if a later PRD version adds the column.
Note (T3.19): `ASR-SLOW` from the tinyasr engine ends the session (state `error`, then `idle`; nothing is typed) although the code is flagged recoverable. For Whisper the flag fits: the session continues and the next one uses a smaller tier. The flag is per code, not per engine, so for tinyasr it reads as "the next dictation can be tried", not "this one continues". See Q24.

## Q7 — Tracing bootstrap placement vs the 85% coverage gate (status: RESOLVED)
Task: T0.2   PRD: §11 / §12 P-3 / §15.2
Context: §11 has no dedicated logging module. init_tracing() installs a global subscriber, spawns the appender worker thread, and touches the real FS — headless-untestable bootstrap glue. Housed in error.rs it drags the file to 84% and fails the 85% gate.
Options: A) bootstrap fns live in lib.rs (already in the sanctioned coverage-ignore set as GUI/bootstrap glue) B) padding tests in error.rs C) threshold carve-out.
Chosen (conservative): A — init_tracing/log_dir are private fns in lib.rs; error.rs keeps the pure, fully-tested logic (taxonomy, redact(), RedactingWriter). Marker: comment at the fns in lib.rs.
Resolution: standing rule — headless-untestable bootstrap lives in the ignored bootstrap files; the coverage gate stays at 85 with no carve-outs for logic files.

## Q2 — PRD cites §17.6 for CI; the CI spec is §17.5 (status: RESOLVED)
Task: T0.1   PRD: §15.3 / §17.5
Context: The §15.3 T0.1 row says "CI workflow §17.6" but §17 has no .6 — the CI spec is §17.5. TASKS.md T0.1 already says §17.5.
Options: A) treat as typo, follow §17.5 B) assume a missing section.
Chosen (conservative): A — follow §17.5. Marker: none needed (docs-only typo).
Resolution: §17.5 is the CI spec; PRD reference is a typo.

## Q3 — HUD click-through / non-activating depth at scaffold time (status: RESOLVED)
Task: T0.1   PRD: FR-5.2 / §9.3
Context: FR-5.2 requires the HUD to be click-through except its buttons and never steal focus. Tauri window config offers declarative `focusable:false`/`transparent`/`alwaysOnTop`/`visibleOnAllWorkspaces`, but true click-through (ignore-mouse-events with per-element exceptions) needs native NSWindow calls.
Options: A) native NSWindow work in T0.1 B) declarative flags in T0.1, native click-through in T2.4 behind the §9.3 macOS module.
Chosen (conservative): B — T0.1 sets the declarative flags only; T2.4 (HUD feature task) owns native click-through. Marker: // PRD-QUESTION(Q3) in tauri.conf.json comment is impossible (JSON) — recorded here instead.
Resolution: R0 must not fail T0.1 for missing native click-through; T2.4 acceptance covers it.

## Q4 — Keychain access in tests (status: RESOLVED)
Task: T0.3   PRD: §4.2 / §12 P-3 / PRD §17.3
Context: `keyring` hits the real macOS keychain, which can prompt or fail headless — CI cannot grant that permission. Keychain is an OS-permission surface under PRD §17.3.
Options: A) real keychain in tests B) `KeyStore` trait with in-memory double by default; real keyring impl exercised only by an `#[ignore]` opt-in test.
Chosen (conservative): B. Marker: // PRD-QUESTION(Q4) at the KeyStore trait definition.
Resolution: standing test strategy for all keychain-touching code.

## Q8 — §14 has no code for settings-file/keychain I/O or invalid settings patches (status: RESOLVED)
Task: T0.3   PRD: §14 / §8.3 / §9.1 / §12 P-3
Context: T0.3 raises three error paths the closed 14-code §14 matrix does not name: (a) settings.json read/write I/O failure, (b) keychain set/get/delete failure, (c) `update_settings` receiving an out-of-range or malformed value. `DB-IO` is described as "sqlite failure"; `SEC-FIELD` is "secure input active" — neither is an obvious fit, and adding a 15th code would break the pinned §14 code test.
Options: A) invent a new `SET-IO` / `KEY-IO` code B) map (a)+(b) to `DB-IO` by broadening it to "local persistence"; treat (c) as validation, not an error.
Chosen (conservative): B — (a)+(b) → `DB-IO` (the only local-persistence-failure code; its recovery column "non-blocking toast" fits; recoverable=true per Q6). (c) is not an error: `validate()` clamps numerics and drops invalid enums/accelerators, keeping the prior valid value, and `update_settings` returns the resulting `Settings` — mirrors §8.3 "unknown fields preserved on rewrite". A bad patch never corrupts the file — but note `validate()` alone does NOT achieve that: it guards enums and numeric floors, not field *types*, so `update()` must additionally prove the merged value round-trips (`serde_json::from_value`) **before** `atomic_write` touches disk. Without that guard a patch like `{"version":"notanumber"}` is persisted and then permanently breaks every later `get_settings` with `DB-IO`. Marker: `// PRD-QUESTION(Q8)` at the `DbIo` map helper in `store/mod.rs` (a+b) and at `validate()` in `store/settings.rs` (c).
Resolution: pinned by tests `settings::settings_write_io_failure_maps_db_io`, `keychain::keystore_failure_maps_db_io`, `settings::validate_clamps_timeout_ms`, `settings::validate_rejects_invalid_hotkey_keeps_previous`, and — for the no-corruption invariant specifically — `settings::update_type_invalid_patch_does_not_corrupt_file` / `settings::update_type_invalid_nested_patch_does_not_corrupt_file`; revisit if a later PRD version adds a persistence/validation code.

## Q16 — Normative §11 ownership paths versus incremental implementation modules (status: RESOLVED)
Task: R0   PRD: §11
Context: The first implementation slices landed before the normative §11 paths were fully materialized. R0 requires those paths to be real, not merely documented exceptions.
Chosen resolution: the session coordinator is owned by `pipeline/session.rs`; capture bridge helpers remain in their dedicated sibling modules. HUD and onboarding are directory-based with `Hud.tsx`, `LevelMeter.tsx`, `Ticker.tsx`, `QuickMenu.tsx`, `Onboarding.tsx`, and `steps/PermissionStep.tsx`; compatibility index modules preserve existing imports. This is a behavior-neutral structural refactor covered by the existing feature tests.
Note (T3.10): `pipeline/session.rs` still owns the coordinator and its state machine. The loop that drives a session moved out of its macOS-only block into the portable `pipeline/session_runtime.rs`, and recognizer selection moved to `asr/engines.rs`, so both are compiled and tested on every host. `MacSessionRuntime` only supplies the frontmost-window probe.

## Q17 — State and network module ownership versus the §11 digest (status: RESOLVED)
Task: R0   PRD: §11
Context: The IPC skeleton initially kept `IpcState` beside its command adapters in `ipc/commands.rs`, while the network guard remained a small policy boundary under `network/`.
Chosen resolution: `IpcState` is now defined in the normative top-level `state.rs`; `ipc/commands.rs` re-exports it only for compatibility. `network/guard.rs` remains the dedicated network-policy boundary used by model-download/provider tests. The state move is behavior-neutral and does not duplicate the dependency graph.

## Q18 — Internal illegal transitions and the closed §14 wire taxonomy (status: RESOLVED)
Task: R0   PRD: §5.2 / §14
Context: §5.2 requires a distinct internal `IllegalTransition` state-machine error, while §14 exposes no public state-transition code. Returning an invented wire code would violate the closed taxonomy and changing DB-IO would break the pinned 14-code contract.
Chosen conservative resolution: retain `Error::IllegalTransition` as an internal diagnostic variant and map it to the existing recoverable `DB-IO` wire code at the API boundary, preserving the detailed redacted message for logs/tests. This is a compatibility mapping, not a claim that the underlying failure is SQLite; a future PRD error-code addition should replace it. Marker: `// PRD-QUESTION(Q18)` at `Error::code()`.

## Q9 — §11 does not enumerate the four lookup-table stores (status: RESOLVED)
Task: T0.4   PRD: §11 / §8.1
Context: §11's condensed store list names only `db.rs`, `settings.rs`, `keychain.rs`, `history.rs`, but §8.1 defines seven tables — `dictionary_entries`, `snippets`, `custom_prompts` and `app_rules` have no file assigned. A separate top-level `src-tauri/src/dictionary.rs` (FR-3.1 glossary/stoplist logic) is planned for T5.1 and is a DIFFERENT module from the `dictionary_entries` CRUD store; identically-named modules would invite confusion.
Options: A) fold all four into `history.rs` or a single `lookups.rs` B) one file per table under `store/`, mirroring the `settings.rs`/`keychain.rs` precedent.
Chosen (conservative): B — `store/dictionary_entries.rs`, `store/snippets.rs`, `store/custom_prompts.rs`, `store/app_rules.rs`. Deliberately `dictionary_entries.rs`, not `dictionary.rs`, to keep it distinct from the future FR-3.1 module. All live under `store::` so `cargo test store::` still filters correctly. Marker: none (layout choice, recorded here).
Resolution: revisit only if a later PRD version enumerates §11 fully.

## Q10 — §8.1 leaves the schema_version bump policy undefined (status: RESOLVED)
Task: T0.4   PRD: §8.1
Context: §8.1 makes `schema_version` a TABLE seeded by `0001_init.sql` itself (`INSERT INTO schema_version VALUES (1)`), and states migrations are forward-only files applied when numbered `> schema_version`. It never says how the version is bumped for `NNNN > 1`, and the table has no PRIMARY KEY or single-row constraint, so nothing prevents multiple rows accumulating.
Options: A) each migration file self-seeds its own version (as `0001` does) B) the runner owns the bump after applying each file.
Chosen (conservative): B — the runner sets the version after each applied file, inside the same transaction. For `0001` this is redundant-but-idempotent since the file self-seeds. The runner always reads `SELECT MAX(version)`, never `SELECT version`, so a multi-row table cannot silently break version detection. A DB whose version exceeds the highest known migration is left untouched and returns Ok (forward-compatible: a newer app wrote it), never downgraded. Marker: `// PRD-QUESTION(Q10)` at the migration runner.
Resolution: pinned by tests `db::migrate_applies_and_sets_version_1`, `db::migrate_is_idempotent`, `db::migrate_future_version_left_untouched`. Future migration authors must NOT self-seed a version row.

## Q11 — §8.1 does not define what retentionDays = 0 means (status: RESOLVED)
Task: T0.4   PRD: §8.1 / §8.3
Context: §8.1's retention job deletes dictations older than `history.retentionDays`. §8.3 defaults it to 30 and validation clamps the floor to 0, but neither section says whether 0 means "retain nothing" (delete everything immediately) or "retention disabled".
Options: A) 0 = delete all history B) 0 = retention disabled, no-op.
Chosen (conservative): B — `retention_sweep` returns immediately with no deletions when `retention_days == 0`. Destroying a user's entire history on an off-by-one or an unset field is unrecoverable; declining to delete is not. Marker: `// PRD-QUESTION(Q11)` at `retention_sweep`.
Resolution: pinned by test `history::retention_days_zero_is_noop`; revisit if the PRD later defines 0 explicitly or the UI offers a "keep nothing" option.

## Q12 — `PRAGMA journal_mode` cannot run inside a transaction, so migration text is filtered (status: RESOLVED)
Task: T0.4   PRD: §8.1
Context: §8.1's `0001_init.sql` begins with `PRAGMA journal_mode = WAL;` and `PRAGMA foreign_keys = ON;`, but the §8.1 migration policy requires each migration to be applied inside a transaction. SQLite refuses `journal_mode` changes inside an open transaction ("cannot change into wal mode from within a transaction"), so executing the file's raw text in a transaction fails on migration 1 every time. Neither §8.1 nor the T0.4 plan anticipated this.
Options: A) run migrations outside a transaction (loses atomicity — a partially-applied migration would persist) B) keep the transaction and filter PRAGMA lines out of the *executed* text, leaving the on-disk `.sql` byte-identical to §8.1.
Chosen (conservative): B — atomicity of migrations matters more than executing two statements that `db::open` already applies per-connection. The on-disk migration file stays byte-identical to §8.1 for spec fidelity; only the in-memory text is filtered. Nothing is lost: `journal_mode`/`foreign_keys` are applied by `db::open` on every connection, which is strictly stronger than relying on the migration (which runs only once, on a fresh DB). Marker: `// PRD-QUESTION(Q12)` at the filter helper in `store/db.rs`.
Resolution: **Standing rule for future migration authors** — a migration file must not depend on a PRAGMA taking effect, because PRAGMA lines are stripped before execution. In particular the common SQLite table-rebuild pattern that wraps work in `PRAGMA foreign_keys=OFF` … `PRAGMA foreign_keys=ON` would be silently defeated. The filter therefore accepts ONLY `journal_mode` and `foreign_keys` and returns an error for any other PRAGMA, so a future migration relying on one fails loudly at apply time instead of corrupting data silently.

## Q13 — Which registered T0.5 commands become functional in the IPC skeleton? (status: RESOLVED)
Task: T0.5   PRD: §8.3 / §9.1 / §15.3
Context: T0.5 registers every §9.1 command and permits unimplemented commands to return `TODO`. T0.3 explicitly deferred only the thin Tauri wrappers for its completed settings/key commands to T0.5, while T0.4 deferred command registration for its stores. The later frozen task table, however, assigns the public behavior for custom prompts/rules to T4.2, dictionary to T5.1, snippets to T5.2, history/export to T6.1, and audio URLs to T6.2. §9.1 does not yet define those families' add/update payloads, ID/timestamp ownership, missing-ID errors, safe export destination behavior, or audio asset-scope/path semantics.
Options: A) make every command with any backing store functional in T0.5, inventing the missing public behavior B) make only the fully specified T0.3 settings/keychain handoff functional now and retain explicit `TODO` stubs for later-owned command families.
Chosen (conservative): B — T0.5 implements real adapters for `get_settings`, `update_settings`, `set_api_key`, `has_api_key`, and `delete_api_key`. `update_settings` persists and returns the validated settings now; live side effects whose managers do not exist yet (for example hotkey re-registration) remain with their owning later tasks. T0.4-backed history, dictionary, snippet, custom-prompt, app-rule, export, and audio-URL commands remain registered `TODO` stubs until T4.2/T5.1/T5.2/T6.1/T6.2 supplies their complete contracts and security boundaries. Marker: `// PRD-QUESTION(Q13)` beside the deferred command group in `ipc/commands.rs`.
Resolution: pin the five functional adapters with real Tauri command-dispatch tests over a temporary settings directory and the sanctioned keychain double; keep deterministic tests that every deferred command still returns its named `TODO` error. Revisit only if the frozen PRD supplies the missing payload/error/path contracts or reassigns the later task ownership.

## Q14 — Gated-audio source offsets at the ASR trait boundary (status: OPEN)
Task: T1.4   PRD: §8.2 / §9.3
Context: `SpeechRecognizer::feed(&[f32])` receives only confirmed speech samples, while §8.2 word timings are offsets from the original utterance start. The trait has no source offset or suppressed-silence duration, so the local engine can guarantee monotonic gated-stream offsets but cannot yet reconstruct exact wall-clock offsets across VAD gaps.
Chosen conservative interim: keep the normative trait unchanged; T1.5 must supply endpoint/source-timeline context around the local-only endpoint control before replay-accurate timings are claimed. T1.6 owns the real-model golden; no network or model loading is introduced here. Marker: `// PRD-QUESTION(Q14)` at the eventual session/timeline adapter.
Note (T3.18): still open. Pauses inside an utterance are now fed to the recognizer, and after a cloud-to-local fallback the local word timings in the final transcript are shifted to the point where the local engine took over. Both narrow the error, but the silence dropped between utterances is still not on the timeline.

## Q15 — Production construction of the R1 dictation runtime (status: OPEN)
Task: R1   PRD: §5.2, §5.4, §9.1–§9.3, §11
Context: the control boundary now has a real macOS `MacSessionRuntime`, CPAL capture/session-task/VAD/ASR composition, verified model resolution, and a Tauri AppHandle-backed §9.2 event sink. Deterministic tests cover each boundary and the full Rust suite is green. The remaining uncertainty is the live desktop bootstrap: opening a physical device with granted permissions, propagating every coordinator transition through the same sink, and validating release-to-injection behavior on macOS hardware. The non-macOS fallback remains intentionally unavailable.
Options: A) invent a macOS context/model/capture factory now B) retain the testable runtime-injection seam and assign the missing adapters to their owning feature tasks.
Chosen interim: retain `IpcState::with_runtime` as the deterministic injection seam while the macOS factory is exercised under real permissions. `IpcState::new` now selects `MacSessionRuntime` on macOS, installs the AppHandle event sink during Tauri setup, and keeps `UnavailableDictationRuntime` only for unsupported targets. Physical-device permission/bootstrap validation remains an R1/QA responsibility; no network or model download is introduced by startup.
Note (T3.18): still open. The session loop no longer depends on macOS: `tests/session_runtime.rs` runs whole sessions (start, live decoding, release, fallback, cancel, failure) through the real VAD, settings store, model manager and engine selection, with doubles only for the microphone, the Whisper model, the websocket and the target app. The microphone now opens after the engine is ready, and every session that ends, fails or is cancelled publishes Idle. What remains needs macOS hardware: the CPAL device under granted permissions, the Metal decoder, the live Deepgram stream, native insertion, and the hotkey listener's recovery once Input Monitoring is granted.

## Q19 — Default local engine is tinyasr, not Whisper (status: RESOLVED)
Task: T3.19   PRD: §8.3 / FR-1.1
Context: The §8.3 settings defaults table has no `asr.localEngine` key and its local path is Whisper (`asr.localModel: "small"`). T3.19 adds a second on-device engine, tinyasr, and a setting `asr.localEngine: "tinyasr" | "whisper"`.
Options: A) keep Whisper as the local default and make tinyasr opt-in B) make tinyasr the default and keep Whisper selectable.
Chosen: B, on the owner's instruction of 2026-12-31. This is a deliberate deviation from the §8.3 defaults table. The default is `"tinyasr"`; a settings file written before the key existed reads as `"tinyasr"` with no settings version bump; an unknown value is dropped and the previous valid one kept. `asr.localModel` is unchanged and is used only when the local engine is Whisper. The engine's wire value and HUD badge stay `"local"` for both local engines, because the history table's CHECK constraint and the contract tests pin that value. Marker: none (recorded here).
Resolution: pinned by tests `the_default_local_engine_is_tinyasr`, `existing_settings_without_local_engine_read_as_tinyasr`, `local_engine_whisper_round_trips` and `an_unknown_local_engine_is_rejected_or_ignored` in `store/settings.rs`. Revisit if the PRD is revised to name the engine, or if the macOS run (Q24) shows tinyasr is not fit to be the default. Consequence to weigh when revisiting: an existing user who had only a Whisper model installed keeps dictating through the cross-engine fallback (Q20), with a warning in the log, until a tinyasr pack is downloaded.

## Q20 — `mode` stays "auto"; fallback between the two local engines (status: RESOLVED)
Task: T3.19   PRD: §8.3 / FR-1.1 / EC-1.1 / §14
Context: With two local engines, three things needed a rule: what `mode: "auto"` means, what happens when the configured local engine has no model installed but the other one has, and which engine takes over when the cloud stream drops.
Options: A) change the default `mode` to `"local"` now that a small local model exists B) keep `"auto"` (cloud when a Deepgram key is stored, otherwise local). For a missing model: C) fail with `ASR-NOMODEL` whenever the configured engine has nothing installed D) use the other local engine if it is installed.
Chosen: B and D. `mode` keeps its §8.3 default `"auto"`. When the configured local engine has nothing installed that can serve the session and the other local engine has, the other one is used and a warning is logged; `ASR-NOMODEL` is raised only when neither can serve it. The EC-1.1 cloud-to-local fallback goes through the same selection, so it lands on tinyasr by default. The recognizer is loaded before the microphone opens. Marker: none (recorded here).
Resolution: specified by the T3.19 section of `src-tauri/tests/session_runtime.rs`. Revisit D if a silent change of engine proves confusing: the HUD badge says `"local"` for both engines, so the only trace of the fallback is the log line.

## Q21 — "auto" language means English for tinyasr (status: OPEN)
Task: T3.19   PRD: §8.3 (`asr.language`) / FR-1.1
Context: tinyasr takes exactly one language when a session starts and cannot switch inside a session. The §8.3 default for `asr.language` is `"auto"`, which Whisper and Deepgram resolve by detecting the language. The tinyasr library ships a separate language-identification model (`tinylid`), which is not integrated.
Options: A) integrate `tinylid` and detect the language before each session (another model download, added start latency) B) map `"auto"` to the system language C) map `"auto"` to English D) refuse `"auto"` for tinyasr.
Chosen (conservative interim): C — `asr/tiny_models.rs::normalize_lang` lower-cases the setting, drops a region tag (`en-US`, `en_US` → `en`) and reads `"auto"` as `"en"`. A language that no installed pack lists is never served by another language's pack: the session falls back to Whisper if a Whisper model is installed (Q20) and otherwise fails with `ASR-NOMODEL` before the microphone opens. The Settings window shows a note when the chosen language has no installed pack. Marker: none (recorded here).
Note: a user who leaves the language on `"auto"` and speaks Spanish gets English recognition with no error. Options A and B remain open for the owner.

## Q22 — No automatic model download and nothing bundled (status: RESOLVED)
Task: T3.19   PRD: FR-1.2 / FR-5.4 / §12
Context: tinyasr is the default local engine (Q19), but a fresh install has no model. The pack is small (about 34 MB with the voice-activity model), which makes bundling it or fetching it on first run practical.
Options: A) bundle the pack in the app B) download it automatically on first run C) download only on an explicit user action.
Chosen: C. Nothing is fetched at startup or during dictation, and no model is in the app bundle. The onboarding window has a "Download speech model" step that can be skipped, and the Settings window has a speech-models panel; each download starts from a button. Until a model is installed, local dictation fails with `ASR-NOMODEL`. Marker: none (recorded here).
Resolution: revisit for the packaged release. Bundling would remove the first-run failure and the network dependency, at the cost of installer size and of shipping (not only linking to) the model files, which changes what THIRD_PARTY_NOTICES.md must cover. Onboarding still does not open by itself, so a new user is not led to the download step.

## Q23 — Only one tinyasr pack is in the manifest (status: OPEN)
Task: T3.19   PRD: FR-1.2
Context: `src-tauri/resources/model_manifest.json` lists one tinyasr pack, `en-es-it-pt` (English, Spanish, Italian, Portuguese). The pinned Hugging Face revision lists 38 `.tzf.gz` pack files. Every manifest entry needs four values the app enforces: the size and SHA-256 of the download and of the unpacked file. Only this pack's values were collected and checked.
Options: A) add all packs now with sums taken from the host's metadata B) add packs one at a time, each downloaded and hashed locally first.
Chosen (conservative interim): B, with one pack done. Any other language needs the Whisper engine or the cloud engine. Marker: none (recorded here).
Note: adding a pack is a manifest-only change (`engine`, `file`, `base_url`, `gzip`, sizes, sums, `languages`, `requires: ["silero-vad"]`), plus its acknowledgement in THIRD_PARTY_NOTICES.md where upstream names one. The Settings language selector is built from the languages of the listed packs, so it grows with the manifest.

## Q24 — tinyasr gives a slow session up but has no automatic downgrade, and has not run on macOS (status: OPEN)
Task: T3.19   PRD: FR-1.1.b(7) / §14 `ASR-SLOW`
Context: The Whisper engine counts slow decodes, reports `ASR-SLOW` after two in a row and selects a smaller installed tier for the next session. tinyasr has one model size per pack, so there is nothing smaller to select. The tinyasr engine ends the session with `ASR-SLOW` in two cases: more than 60 s of audio is waiting for the model, or the final step takes longer than 5 s plus twice the audio still queued (at most 125 s). The session then ends in `error` and `idle` and nothing is typed; the next dictation starts as usual. There is no automatic downgrade and no switch to another engine. On the Windows x86_64 development machine a 30 ms push could block for 100–570 ms and the final step took 0.2–1.3 s, which is why the model runs on its own thread. No measurement exists for macOS or Apple silicon: the real model has been run only on Windows x86_64 so far.
Options: A) no slow path B) end the session with `ASR-SLOW` when the model falls too far behind or does not finish, without a downgrade C) on a slow machine, switch the next session to the cloud engine or a Whisper tier.
Chosen (conservative interim): B, with the two bounds above (`TinyLimits::default` in `src-tauri/src/asr/tinyasr.rs`). Marker: none (recorded here).
Note: the bounds come from the Windows measurements; they need the macOS run. Still to decide: whether a machine that hits `ASR-SLOW` repeatedly should get C, and whether the lost dictation should be offered again instead of being dropped.

## Q25 — tinyasr word timings are on the gated timeline, with injected silence (status: OPEN)
Task: T3.19   PRD: §8.2 / §9.3
Context: Same root as Q14. The voice gate drops silent frames and reports their length through `endpoint_silence(ms)`. tinyasr loses text when silence is simply removed, so the engine feeds it that many zero samples in place of the dropped frames. Word timings from tinyasr are therefore offsets into the audio the engine was given: speech frames plus the injected silence. Within an utterance this is close to wall-clock time, closer than a stream with the silence removed, but it is still not the original microphone timeline that §8.2 describes.
Chosen (conservative interim): report the timings as the library gives them, converted to milliseconds, and claim no more than Q14 does. Marker: none (recorded here; Q14 owns the marker for the timeline adapter).
Note: resolves together with Q14. Nothing reads word timings yet (history is not recorded).

## Q26 — tinyasr output is not deterministic, and can lose a self-correction (status: OPEN)
Task: T3.19   PRD: §17.1 / §17.3
Context: With the real model, the same audio does not always give the same text. Punctuation and capitals vary with trailing silence, and on the long fixture (`fixtures/f2_long.wav`, "…the quarterly report, actually no wait, the monthly report…") some runs drop or garble the self-correction phrase. This was seen with the library called directly, so it is a limit of the model, not of the engine adapter. The short fixtures were stable: `f1_short` 0 word errors in 8, `f3_es` 2 in 11 (the brand name), on a Windows x86_64 development machine.
Options: A) assert exact strings B) assert word-error-rate thresholds and leave the long fixture out of the tinyasr golden C) add the long fixture with a loose threshold.
Chosen (conservative interim): B. `src-tauri/tests/tinyasr_golden.rs` (opt-in, never run in CI) checks `f1_short` at 0.15 and `f3_es` at 0.25. It has no case that pins the text of `f2_long` alone, but `tinyasr_golden_a_replayed_utterance_keeps_the_words_of_the_live_run` feeds `f2_long` between two `f1_short` clips and requires a word error rate of at most 0.30 for the replayed run, and within 0.10 of the run without the voice gate. The Whisper golden still covers `f2_long` by itself. Marker: none (recorded here).
Note: a garbled self-correction matters for the LLM cleanup step once it is connected, because that step is meant to resolve "actually no wait" phrases and cannot if the words are missing. Decide whether C is wanted, and what threshold is acceptable, after the macOS run.

## Q27 — How to pin and update a young upstream (status: OPEN)
Task: T3.19   PRD: §4
Context: The tinyasr repository was created on 2026-11-09 and has no tags. Its only published release is `tinyasr 0.1.0` on crates.io (2026-12-16), which is GPL-3.0-or-later and an older API than the Apache-2.0 source on GitHub; the vendored `Cargo.toml` carries the same version number. The app vendors the GitHub source at commit `c2e03f26442ab2e4b9e14c3919a85eede2f86d84` (2026-12-29) and pins the model files to Hugging Face revision `0b8ad96c026b90e3d47e20fa2b3d7b0c87a68239`. The model file format follows the library version, so the two pins belong together.
Options: A) stay on this commit until there is a reason to move B) follow upstream on a schedule C) switch to a crates.io release once one is published under Apache-2.0 with the current API.
Chosen (conservative interim): A. Rules already recorded in `src-tauri/vendor/tinyasr/VENDORED.md` and `docs/DEPENDENCIES.md`: update only by vendoring a reviewed commit whose licence is still Apache-2.0, re-verify every file by SHA-256, and bump the model revision and its four checksums in the same change. Marker: none (recorded here).
Note: nobody is watching upstream for fixes or for a licence change. Decide who does, and whether C is acceptable when it becomes possible.
Note (memory): the app keeps a loaded pack in a cache that is never emptied while it runs. An installed pack is loaded a few seconds after launch (about 60 MB) whenever tinyasr is the engine a local session would use, in every mode, because it is also the fallback for a lost cloud stream. It stays loaded after the pack is deleted in Settings and after the local engine is switched to Whisper, until the app quits. Decide whether the cache should be released in those two cases, and whether `cloud` mode should load the pack only when the fallback is needed.

## Q28 — Vendored tinyasr files trip the repository secret scanner (status: OPEN)
Task: T3.19   PRD: §12 / repository policy
Context: The secret scanner in `scripts/repo_policy.py` has a rule for a credential-like word followed by a colon or equals sign and a value. Two lines of the unmodified vendored source match its `token` rule with nothing secret in them: a doc comment at `src-tauri/vendor/tinyasr/src/model.rs:1127` and a constant declaration at `src-tauri/vendor/tinyasr/src/text.rs:26`. The vendored files must stay byte-identical to upstream (Q27), so rewording them is not an option.
Options: A) edit the vendored lines B) exclude the vendor directory from the scan C) add exact-blob entries for the two files to the exceptions manifest `.repo-policy-secret-exceptions.json`.
Chosen (conservative interim): none taken; C is the fitting route, and it is the owner's to approve. The manifest accepts only reviewed entries (path, mode, blob id, rule); `scripts/approve_benign_staged_patterns.sh` refuses self-issued approvals by design. Marker: none (recorded here).
Note: until the two entries are approved and merged, the scan of a push that contains these files is expected to report them. Any later re-vendoring changes the blob ids and needs new entries.

## Q29 — The project's own licence is undecided; the GPL build must never be substituted (status: OPEN)
Task: T3.19   PRD: §4
Context: The repository has no licence file. T3.19 adds the first vendored third-party source (tinyasr, Apache-2.0) and model files under Apache-2.0 and MIT that the app downloads. `THIRD_PARTY_NOTICES.md` covers those components only. The crates.io release `tinyasr 0.1.0` is GPL-3.0-or-later; linking it would put the whole app under GPL terms.
Options: A) decide the project licence now B) leave it open until the packaged release.
Chosen (conservative interim): B, with one standing rule that does not wait for the decision: `tinyasr` is only ever the path dependency at `src-tauri/vendor/tinyasr`. A change that replaces it with a registry or git dependency of the same name must be rejected in review unless the licence of that exact release has been checked. Marker: comment at the `tinyasr` line in `src-tauri/Cargo.toml`.
Note: before any release, the owner needs to choose the licence and a complete third-party inventory (every Rust crate and npm package, whisper.cpp, the Whisper model files) must replace the partial notices file.
