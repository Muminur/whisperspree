<p align="center">
  <img src="docs/assets/banner.svg" alt="WhisperSpree: hold the right Option key, speak, and release to insert the text" width="100%">
</p>

# WhisperSpree

A macOS menu-bar app for system-wide push-to-talk dictation: hold a key, speak, release, and the text goes into the app you are using.

[![CI](https://github.com/Muminur/whisperspree/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/Muminur/whisperspree/actions/workflows/ci.yml)
[![Version 0.1.0](https://img.shields.io/badge/version-0.1.0-555555)](#versions)
![macOS 13+](https://img.shields.io/badge/macOS-13%2B-555555?logo=apple&logoColor=white)
![Tauri 2](https://img.shields.io/badge/Tauri-2-24C8DB?logo=tauri&logoColor=white)
![Rust 1.85+](https://img.shields.io/badge/Rust-1.85%2B-B7410E?logo=rust&logoColor=white)
![React 18](https://img.shields.io/badge/React-18-20232A?logo=react&logoColor=61DAFB)
![TypeScript](https://img.shields.io/badge/TypeScript-5-3178C6?logo=typescript&logoColor=white)
![Node.js 20](https://img.shields.io/badge/Node.js-20-339933?logo=nodedotjs&logoColor=white)

> [!WARNING]
> **v0.1.0 is in development and not ready for daily use.** There is no release or installer. The foundations and runtime slices are in the code, end-to-end dictation is still being stabilised, and a hardening pass is in progress.

Where it stands today:

- The app connects the hotkey, microphone capture, speech detection, a speech-to-text engine and text insertion.
- Speech is recognized by Deepgram in the cloud or on the Mac. The default on-device engine is tinyasr; Whisper is the optional second one. See [Speech engines](#speech-engines).
- The text it inserts is the raw transcript with spoken commands applied. The LLM cleanup step is written but not connected.
- Speech models are downloaded from the Settings window or the onboarding window, and only when you press a download button.
- No dictation history is recorded, and there is no screen for API keys.
- Validation on real hardware is still open (see Q15 in [OPEN_QUESTIONS.md](OPEN_QUESTIONS.md)).

**Contents:** [How it works](#how-it-works) · [Features](#features) · [Speech engines](#speech-engines) · [Tech stack](#tech-stack) · [Versions](#versions) · [Project structure](#project-structure) · [Getting started](#getting-started) · [Development](#development) · [Privacy and security](#privacy-and-security) · [Contributing](#contributing)

## How it works

### Modules

Solid arrows are connected in the running app. The dashed arrow leads to code that is written but not connected yet.

```mermaid
flowchart TD
    HK["Global hotkey (hotkey/)"] --> SM
    TRAY["Menu-bar menu (lib.rs)"] --> SM
    UI["React windows (src/)"] <-->|"commands and events (ipc/)"| SM
    STORE[("Settings, Keychain (store/), model files")] --> SM
    SM["Session pipeline (pipeline/)"] --> AUDIO["Capture and speech detection (audio/)"]
    AUDIO --> MODE["Engine choice (asr/)"]
    MODE -->|"cloud"| DG["Deepgram"]
    MODE -->|"local (default)"| TA["tinyasr"]
    MODE -->|"local (optional)"| WH["whisper.cpp"]
    DG --> TEXT["Transcript"]
    TA --> TEXT
    WH --> TEXT
    TEXT --> CMD["Voice commands (pipeline/)"]
    CMD --> INJ["Insert: type, paste or clipboard (inject/)"]
    CTX["Frontmost app check (context/)"] --> INJ
    INJ --> APP["Focused app"]
    TEXT -.-> LATER

    subgraph LATER["Written, not connected yet"]
        direction TB
        LLM["LLM cleanup (llm/)"] ~~~ STYLE["Per-app styles (context/)"]
        STYLE ~~~ DB[("SQLite history and lists (store/)")]
    end
```

### One push-to-talk dictation

Messages to the HUD are IPC events. A bare name such as `listening` is a `session:state` value.

```mermaid
sequenceDiagram
    autonumber
    actor U as You
    participant S as WhisperSpree
    participant M as Microphone
    participant A as Speech engine
    participant T as Focused app
    participant H as HUD

    U->>S: Hold right Option
    S->>T: Note frontmost app
    alt Local engine (tinyasr or Whisper)
        S->>A: Start (load the model)
        S->>M: Open input
    else Cloud engine (Deepgram)
        S->>M: Open input
        S->>A: Start (connect)
        Note over S,A: Speech during the connect waits in the capture queue
    end
    S-->>H: listening
    loop While the key is held
        M->>S: Audio
        S->>A: Speech frames
        S-->>H: audio:level
        A-->>S: Partial text (Deepgram and tinyasr)
        S-->>H: transcript:partial
    end
    U->>S: Release the key
    S-->>H: finalizing
    Note over S,M: Collect 300 ms tail
    S->>M: Close input
    alt Under 600 ms of speech
        S->>A: Abort
        S-->>H: cancelled
        Note over S,T: Nothing is inserted
    else Speech detected
        S->>A: Send tail, finalize
        A-->>S: Transcript
        S-->>H: transcript:final
        S-->>H: post_processing
        Note over S: No LLM call yet
        S->>T: Check target and secure field
        S-->>H: injecting
        S->>T: Type, paste or copy
        S-->>H: inject:done
    end
    S-->>H: idle
```

### Session states

```mermaid
stateDiagram-v2
    [*] --> Idle
    Idle --> Listening: HotkeyDown
    Listening --> Listening: HotkeyDown (no second session)
    Listening --> Finalizing: Release
    Listening --> Cancelled: Escape
    Finalizing --> Cancelled: Escape
    Listening --> Idle: Reset (no speech)
    Finalizing --> PostProcessing: Finalized
    PostProcessing --> Injecting: Processed
    Injecting --> Idle: InjectDone
    Cancelled --> Idle: Reset
    Listening --> Error: Failed
    Finalizing --> Error: Failed
    PostProcessing --> Error: Failed
    Injecting --> Error: Failed
    Error --> Idle: Reset
```

These are the `SessionState` and `SessionEvent` names in [`pipeline/session.rs`](src-tauri/src/pipeline/session.rs). `Reset` is also accepted from the other non-idle states. In `session:state` events the names are lower snake case, for example `post_processing`.

`Finalizing` to `Cancelled` is not a row of the transition table in that file. While the recognizer finishes, the HUD has been told `finalizing`, but the table is still in `Listening` and takes `Escape` from there.

## Features

| State | Meaning |
|---|---|
| Implemented | Connected in the app, with automated tests. Not yet signed off on real hardware. |
| In progress | Working parts exist, but the feature is incomplete, not connected to dictation, or not verified end to end. |
| Planned | Groundwork only, such as tables, storage code, stubs or placeholder windows. |

| Feature | State | Notes |
|---|---|---|
| Menu-bar app: single instance, tray menu, launch at login | Implemented | |
| Global hotkey: push-to-talk or toggle | Implemented | Hold right Option by default. Toggle mode (Ctrl+Option+Space) is chosen in `settings.json`. Esc cancels while listening, and also after the key is released while the dictation is still being finalized: nothing is typed then. |
| Microphone capture, 16 kHz resampling, speech detection | Implemented | WebRTC VAD |
| Text insertion | Implemented | By default types up to 200 characters and pastes longer text; in secure fields it only copies to the clipboard |
| Session state machine and events | Implemented | |
| Settings file and Keychain key storage | Implemented | |
| Onboarding: permission status and System Settings shortcuts | Implemented | Opened from the menu |
| Onboarding: speech-model download step | Implemented | Offers the tinyasr pack; downloads only when the button is pressed, and can be skipped |
| Local speech-to-text (tinyasr) | In progress | The default local engine. Needs its language pack (English, Spanish, Italian, Portuguese). Run with the real model on Windows x86_64 only so far |
| Local speech-to-text (whisper.cpp) | In progress | Optional local engine, chosen in Settings. Needs a Whisper model |
| Cloud speech-to-text (Deepgram) | In progress | Needs a key in the Keychain |
| Cloud-to-local fallback when the stream drops | In progress | After one reconnect attempt, continues on the configured local engine, tinyasr by default, or on the other local engine when only that one has an installed model |
| Model download, checksum, cancel and delete | Implemented | From the Settings window and onboarding. Compressed downloads are verified before and after unpacking |
| HUD overlay: state, level meter, engine badge | In progress | Shows live partial text from Deepgram and tinyasr; Whisper sends none |
| Settings window | In progress | Engine mode, local engine, language, and the speech-models panel |
| LLM cleanup, personas, 17 transform templates | In progress | Prompts, Anthropic client and output checks are written; dictation does not call them |
| Voice commands ("new line", "scratch that", "cancel dictation") | Implemented | On by default; `commands.enabled` in `settings.json` turns them off |
| Per-app writing styles | In progress | Rule matching written, not called |
| Dictation history | Planned | SQLite store and retention code exist; nothing is recorded and the window is a placeholder |
| Dictionary, snippets, custom prompts | Planned | Tables and store code; their commands return `TODO` |
| Language selection | In progress | Language selector in Settings (`asr.language`), passed to every engine. It lists `auto`, the tinyasr pack's languages and, if `settings.json` holds another value, that one; tinyasr takes one language per session and treats `auto` as English |
| Translation | Planned | Settings keys exist; dictation does not use them |
| Packaged releases | Planned | None published |

The UI and core share 42 typed commands and 10 events. 17 commands do real work; the other 25 are `TODO` stubs.

### Speech engines

| | Deepgram | tinyasr | Whisper (whisper.cpp) |
|---|---|---|---|
| Runs | In the cloud | On the Mac, on the CPU | On the Mac (Metal on Apple Silicon) |
| Role | Used in `cloud` mode, and in `auto` mode when a key is stored | Default local engine | Optional local engine |
| Needs | A Deepgram API key | One language pack, about 34 MB to download | One model, 78 MB (`tiny`) to 1.6 GB (`large-v3-turbo`) |
| Languages | Set by `asr.language` | English, Spanish, Italian and Portuguese in the one pack available today | Multilingual |
| Language per session | `asr.language` | One language; `auto` means English | `asr.language`, including `auto` |
| Live partial text in the HUD | Yes | Yes | No |

Limits of the tinyasr engine as it stands:

- **One pack.** The model manifest lists a single tinyasr pack, `en-es-it-pt`. Any other language needs Whisper or the cloud engine.
- **No language detection.** tinyasr is given one language when a session starts. With the language set to `auto` it uses English.
- **Output varies between runs.** The same recording can come back with different punctuation and capitals, and on longer recordings with different words.
- **Accuracy has been measured on two short clips only.** With the real model on this repository's fixtures, on a Windows development machine: the English clip (`fixtures/f1_short.wav`) had 0 word errors in 8 words, and the Spanish clip (`fixtures/f3_es.wav`) had 2 in 11, both in the brand name.
- **A model that stops answering ends the dictation.** When you release the key, tinyasr gets 5 seconds plus twice the audio it has not processed yet; after that, or with more than 60 seconds of audio waiting, the dictation ends with `ASR-SLOW` instead of hanging.
- **Where it has run.** Dictation itself runs only on macOS. As of 2026-12-31 the tinyasr engine has been run with the real model only on Windows x86_64, through the opt-in test below; a run on macOS and Apple silicon has not been done yet.

#### How an engine is chosen

The choice is made again at every key press, from the settings, the stored key and the installed models.

```mermaid
flowchart TD
    KEY["Key press"] --> MODE{"mode?"}
    MODE -->|"auto or cloud"| DGKEY{"Deepgram key stored?"}
    DGKEY -->|"yes"| CLOUD["Deepgram (cloud)"]
    DGKEY -->|"no, mode is cloud"| NOKEY["Fails: NET-STREAM"]
    DGKEY -->|"no, mode is auto"| LOCAL
    MODE -->|"local"| LOCAL
    LOCAL["Local session: the engine named by<br/>asr.localEngine (default tinyasr)"] --> HAS{"Model for<br/>this session?"}
    HAS -->|"yes"| MAIN["Use that engine"]
    HAS -->|"no"| OTHER{"Other engine<br/>has one?"}
    OTHER -->|"yes"| SWAP["Use the other engine<br/>and log a warning"]
    OTHER -->|"no"| NONE["Fails: ASR-NOMODEL,<br/>nothing is recorded"]
```

In `local` mode the Keychain is not read. Which model counts "for this session" is described under [Choosing the local engine and language](#choosing-the-local-engine-and-language). A model that is installed but cannot be loaded is an error (`ASR-LOAD`); the other engine is not tried then.

#### When the cloud stream drops

The Deepgram client reconnects once on its own. If the stream is lost again, the same utterance carries on with a local engine, and the text the cloud had already finalized is kept.

```mermaid
sequenceDiagram
    participant S as Session
    participant C as Deepgram
    participant L as Local engine
    participant H as HUD

    S->>C: Speech frames
    C-->>S: Final text for the first part
    Note over S,C: The stream fails
    C->>C: Reconnect once, resend up to 10 s
    C--xS: Lost for good (NET-STREAM)
    alt A local engine can serve the session
        S->>L: Load it, chosen as above
        S->>C: Retire it, keep its final text
        S->>L: Replay the rest of the speech, pauses included
        S-->>H: app:error and engine badge "local"
        S->>L: Live audio
    else No local model
        S-->>H: error, then idle
        Note over S,H: Nothing is inserted
    end
```

The replay holds at most the last 30 seconds of speech. The pauses are replayed with it, and tinyasr is given at most 15 seconds of silence for all of them together. The same takeover happens when the loss only shows after you release the key; if the local engine cannot finish the utterance either, the session ends with the cloud error.

#### Inside the tinyasr engine

The app hands audio to threads of the engine's own, and the vendored library runs a streaming pass and a full-context pass over it.

```mermaid
flowchart TD
    subgraph APP["App adapter: asr/tinyasr.rs"]
        IN["Speech from the pipeline,<br/>pauses as silence"] --> Q["Queue to the engine's own threads<br/>(at most 60 s of audio)"]
        Q --> SES["One library session over<br/>the verified, cached models"]
    end
    SES --> LIB
    subgraph LIB["Vendored library: vendor/tinyasr"]
        FR["40 ms frames"] --> STR["Streaming pass,<br/>chunk by chunk"]
        FR --> VAD["Silero VAD:<br/>speech or silence"]
        VAD --> RE["Re-decode of the open<br/>sentence with full context"]
        VAD --> EOT["End-of-turn check<br/>in a silence"]
        STR --> PART["Partial: words not final yet"]
        RE --> PART
        RE --> COM["Commit: final words"]
        EOT --> COM
    end
    PART --> HUD["transcript:partial"]
    COM --> SEG["transcript:segment, and the<br/>final transcript at release"]
```

The open sentence is decoded again at pauses and as new audio arrives, less often on a slow machine. Its words become final when the end-of-turn check says the speaker has finished, when the next sentence is under way, at a pause inside a very long sentence, and at release. The library runs on up to four CPU threads. It also contains language identification and paragraph formatting; the app loads neither.

## Tech stack

| Area | Technology |
|---|---|
| App shell | Tauri 2, with the single-instance, autostart, global-shortcut and opener plugins |
| Core | Rust (2021 edition), Tokio |
| Audio | cpal (capture), rubato (resampling), webrtc-vad (speech detection) |
| Speech-to-text | tinyasr (vendored source, no dependencies of its own); whisper.cpp through whisper-rs (Metal on Apple Silicon); Deepgram over tokio-tungstenite with rustls |
| Text cleanup (not connected) | Anthropic Messages API over reqwest |
| macOS integration | rdev, enigo, AppKit pasteboard through objc2, active-win-pos-rs |
| Storage | SQLite through rusqlite (bundled), macOS Keychain through keyring, JSON settings through serde |
| Errors and logs | thiserror, tracing, tracing-appender |
| UI | React 18, TypeScript, Vite, Tailwind CSS 4 |
| Tests | cargo test, cargo-llvm-cov, Vitest, Testing Library, Playwright |

[docs/DEPENDENCIES.md](docs/DEPENDENCIES.md) records why individual dependencies and CI actions were added, and which model files the app downloads at run time.

## Versions

The app is at version **0.1.0**, the same in [`package.json`](package.json), [`src-tauri/Cargo.toml`](src-tauri/Cargo.toml) and [`src-tauri/tauri.conf.json`](src-tauri/tauri.conf.json). No release has been published.

### Platform and toolchain

| Item | Version | Set in |
|---|---|---|
| macOS | 13.0 or later | `src-tauri/tauri.conf.json` |
| Rust | 1.85 or later; CI uses the current stable release | `src-tauri/Cargo.toml`, `.github/workflows/ci.yml` |
| Rust edition | 2021 for the app, 2024 for the vendored tinyasr crate | `src-tauri/Cargo.toml`, `src-tauri/vendor/tinyasr/Cargo.toml` |
| Node.js | 20 | `.github/workflows/ci.yml` |
| pnpm | 10.34.0 | `package.json`, `.github/workflows/ci.yml` |
| CI runner | `macos-15` | `.github/workflows/ci.yml`, `.github/workflows/pr-policy.yml` |

The repository has no `rust-toolchain` file.

### Main dependencies

These are the versions the lock files resolve to.

| Rust core ([`Cargo.lock`](src-tauri/Cargo.lock)) | Version |
|---|---|
| Tauri | 2.11.5 |
| Tauri plugins: single-instance, autostart, opener, global-shortcut | 2.4.3, 2.5.1, 2.5.4, 2.3.2 |
| Tokio | 1.53.1 |
| cpal, rubato, webrtc-vad | 0.15.3, 0.15.0, 0.4.0 |
| whisper-rs (with whisper-rs-sys) | 0.16.0 (0.15.0) |
| tinyasr (vendored) | 0.1.0, pinned by commit (below) |
| reqwest, tokio-tungstenite, rustls | 0.12.28, 0.24.0, 0.23.43 |
| rusqlite (with libsqlite3-sys) | 0.31.0 (0.28.0) |
| keyring | 3.6.3 |

| Interface and tooling ([`pnpm-lock.yaml`](pnpm-lock.yaml)) | Version |
|---|---|
| React, React DOM | 18.3.1 |
| TypeScript | 5.6.3 |
| Vite | 5.4.21 |
| Tailwind CSS | 4.3.3 |
| Tauri API, Tauri CLI | 2.11.1, 2.11.4 |
| Vitest and its V8 coverage provider | 3.2.7 |
| Testing Library for React | 16.3.2 |
| Playwright | 1.62.1 |

### Speech model and service pins

| What | Pinned to | Set in |
|---|---|---|
| tinyasr library | Commit `c2e03f26442ab2e4b9e14c3919a85eede2f86d84`, library API version 10 | [`VENDORED.md`](src-tauri/vendor/tinyasr/VENDORED.md) |
| tinyasr model files (`TelegramMessenger/TinyASR`) | Revision `0b8ad96c026b90e3d47e20fa2b3d7b0c87a68239`: the `en-es-it-pt` pack and `silero_vad.onnx`, each with its SHA-256 | [`model_manifest.json`](src-tauri/resources/model_manifest.json) |
| Whisper model files (`ggerganov/whisper.cpp`, `main` branch) | A SHA-256 each for `tiny`, `base`, `small`, `medium` and `large-v3-turbo` | [`model_manifest.json`](src-tauri/resources/model_manifest.json) |
| Deepgram | Model `nova-2` | [`asr/deepgram.rs`](src-tauri/src/asr/deepgram.rs) |

The tinyasr library and model revisions are updated together, because a model file from another revision may not load.

## Project structure

```text
whisperspree/
├── src-tauri/                  Rust core (Tauri app)
│   ├── src/
│   │   ├── lib.rs              startup: plugins, tray menu, logging, event bridge
│   │   ├── main.rs             launcher
│   │   ├── state.rs            state shared by the commands
│   │   ├── error.rs            error codes and log redaction
│   │   ├── hotkey/             global hotkey listener and rules
│   │   ├── pipeline/           state machine, session runtime, voice commands
│   │   ├── audio/              capture, resampling, buffers, speech detection
│   │   ├── asr/                Deepgram, tinyasr, local Whisper, model manager, engine choice
│   │   ├── llm/                prompts, Anthropic client, output checks
│   │   ├── context/            frontmost app and style rules
│   │   ├── inject/             typing, pasting, clipboard handling
│   │   ├── ipc/                commands and events
│   │   ├── store/              settings, Keychain, SQLite stores
│   │   ├── network/            HTTPS-only request guard
│   │   └── testutil/           test doubles and word-error-rate helpers
│   ├── tests/                  integration and contract tests
│   ├── migrations/             SQLite schema
│   ├── resources/              model manifest (tinyasr pack, Whisper models)
│   └── vendor/tinyasr/         vendored tinyasr source, unmodified
├── src/                        React and TypeScript windows
│   ├── windows/                hud, settings, history, onboarding, shared parts
│   └── lib/                    typed IPC client and browser mock
├── e2e/                        Playwright tests against the mock
├── fixtures/                   audio and transcripts for speech tests
├── scripts/                    repository policy, IPC sync, fixture generator
├── testutil/                   repository policy regression tests
├── docs/                       dependency notes and README assets
└── .github/workflows/          CI and pull request policy
```

## Getting started

WhisperSpree runs only on macOS, and for now you build it from source.

### Requirements

| Tool | Version | Notes |
|---|---|---|
| macOS | 13 or later | Whisper uses Metal on Apple Silicon and the CPU on Intel |
| Xcode Command Line Tools | | `xcode-select --install` |
| CMake | | Needed to build whisper.cpp |
| Rust | stable, 1.85 or later | Install with rustup. The vendored tinyasr crate uses the 2024 edition |
| Node.js | 20 | The version CI uses |
| pnpm | 10.34.0 | Pinned in `package.json`; `corepack enable` provides it |

### Build and run

```bash
git clone https://github.com/Muminur/whisperspree.git
cd whisperspree
corepack enable
pnpm install --frozen-lockfile
pnpm tauri dev
```

No window opens at launch; use the menu-bar icon. `pnpm tauri build` makes a release build with a `.dmg` target (no signing identity is configured).

### macOS permissions

| Permission | Used for |
|---|---|
| Microphone | Capturing speech during a session |
| Input Monitoring | The global push-to-talk key |
| Accessibility | Typing or pasting into other apps, and checking for secure fields |

Choose **Open Onboarding** in the menu to see each permission's status and jump to the matching System Settings pane. It does not open by itself.

### Set up a speech engine

The default mode is `auto`: cloud if a Deepgram key is stored, otherwise local. You can change it in the Settings window or the menu.

- **Local:** download a speech model. Nothing is downloaded until you press a download button, and no model ships with the app.
  - **Onboarding** (**Open Onboarding** in the menu) has a **Download speech model** step for the tinyasr pack. You can skip it.
  - **Settings** has a **Speech models** panel that lists the tinyasr pack and the Whisper models, with download, cancel and delete for each.
  - A download keeps running when its window is closed. A window opened meanwhile shows it as in progress and can cancel it. A model cannot be deleted while it is downloading.
- **Cloud:** store your Deepgram API key in the macOS Keychain as a generic password with service `whisperspree` and account `deepgram_api_key`.

#### The tinyasr pack

| | |
|---|---|
| Name | `en-es-it-pt`, shown as "TinyASR Multilingual" with its languages on the line below |
| Languages | English, Spanish, Italian, Portuguese |
| Download | About 34 MB: the pack (32.2 MB) and the voice-activity model it needs (1.9 MB), both gzip-compressed |
| On disk | About 39 MB: `en-es-it-pt.tzf` and `silero_vad.onnx` in `~/Library/Application Support/WhisperSpree/models/` |
| Source | The Hugging Face repository `TelegramMessenger/TinyASR`, at the pinned revision `0b8ad96c026b90e3d47e20fa2b3d7b0c87a68239` |
| Checks | The SHA-256 of each download and of each unpacked file must match [`model_manifest.json`](src-tauri/resources/model_manifest.json); the unpacked size is capped at the size the manifest records. A file that fails is deleted, not installed. Both installed files are hashed again every time the pack is loaded into memory: a file that was replaced or copied in by hand and does not match the manifest is refused, and dictation fails with `ASR-LOAD` |

Deleting the pack keeps the voice-activity model.

An installed pack is loaded into memory a few seconds after launch (about 60 MB), so that the first dictation does not wait for it. This happens whenever tinyasr is the engine a local session would use, also in `auto` and `cloud` mode, because the local engine takes over when the cloud stream is lost. The pack stays in memory until the app quits, also after it is deleted in Settings or the local engine is switched to Whisper.

#### From download to dictation

tinyasr and Whisper files are fetched the same way, and only after you press a download button.

```mermaid
flowchart TD
    BTN["Download button: every file to be<br/>written is reserved"] --> GET["Fetch over HTTPS into a .part file"]
    GET --> SUM["Check the SHA-256 of the download"]
    SUM -->|"gzip file"| UNPACK["Unpack, then check<br/>size and SHA-256 again"]
    SUM -->|"other file"| DONE["Rename into place: installed"]
    UNPACK --> DONE
    GET -.->|"cancel"| STOP["Temp files removed"]
    GET -.->|"error or 30 s of silence"| FAIL["Temp files removed,<br/>ASR-LOAD reported"]
    SUM -.->|"mismatch"| FAIL
    UNPACK -.->|"mismatch"| FAIL
    DONE --> LOAD["Load into memory<br/>(tinyasr files are hashed again)"]
    LOAD --> OK["Ready for dictation"]
    LOAD -.->|"mismatch or unreadable"| REFUSE["Refused: ASR-LOAD"]
```

A tinyasr pack brings the voice-activity file with it if that is missing, and the files are fetched one after another, each through these steps. A cancel at any point before the rename removes the temporary files. A server that sends clearly more than the expected size also fails the download.

#### Choosing the local engine and language

The Settings window has three selectors. Each is saved to `settings.json` when you change it.

| Selector | Setting | Values | Default |
|---|---|---|---|
| Engine mode | `mode` | `auto`, `local`, `cloud` | `auto` |
| Local engine | `asr.localEngine` | `tinyasr`, `whisper` | `tinyasr` |
| Language | `asr.language` | `auto`, and the languages of the listed tinyasr packs (today English, Spanish, Italian, Portuguese) | `auto` |

The Language selector offers those, plus the value already in `settings.json` if it is a different one. To dictate in another language with Whisper or Deepgram, set `asr.language` in `settings.json`.

How a local session picks its model:

- **tinyasr** uses the installed pack that lists the session's language. Region tags are dropped (`en-US` is `en`) and `auto` is English. With tinyasr as the local engine, if the Language selector names a language whose pack is not installed, Settings shows a note with a download button, or says that no pack exists for it; the note also says what dictation does meanwhile (the two points below).
- **Whisper** uses the model named by `asr.localModel` in `settings.json` (default `small`). There is no selector for it yet. If decoding takes more than 1.5 times as long as the audio twice in a row, Whisper reports `ASR-SLOW`. If a smaller model down to `base` is installed, the next one is saved as `asr.effectiveLocalModel` and used in its place for as long as that key is set.
- If the configured local engine has nothing installed that can serve the session and the other local engine has, the other one is used and a warning is written to the log. A tinyasr pack is never used for a language it does not list.
- If neither local engine can serve the session, dictation fails with `ASR-NOMODEL`. The model is loaded before the microphone opens, so nothing is recorded in that case.

A Whisper model file you copy into the models folder by hand is not checked by the app, so verify it against [`model_manifest.json`](src-tauri/resources/model_manifest.json) with `shasum -a 256`. The tinyasr files are checked: they are verified against the manifest SHA-256 each time they are loaded, and a hand-copied or replaced file that does not match fails with `ASR-LOAD`.

## Development

### The CI gate

[`ci.yml`](.github/workflows/ci.yml) runs on pull requests and on pushes to `main` and `v*` tags, using `macos-15` and Node 20. The diagram shows its jobs and the separate [pull request policy](.github/workflows/pr-policy.yml) workflow.

```mermaid
flowchart TD
    EV["Pull request, push to main, or v* tag"] --> GATE
    subgraph GATE["ci.yml: gate job on macos-15 with Node 20"]
        direction TB
        G1["Commit metadata and secret checks (not on pull requests)"] --> G2["Repository policy regression tests"]
        G2 --> G3["pnpm, Node, Rust stable and cargo-llvm-cov, then pnpm install"]
        G3 --> G4["Frontend: typecheck, tests, coverage of at least 85%"]
        G4 --> G5["Rust: fmt, clippy with -D warnings, tests, line coverage of at least 85%"]
        G5 --> G6["Hygiene checks"]
        G6 --> G7["Playwright end-to-end tests"]
    end
    GATE -->|"v* tags only"| BUILD["build job: pnpm tauri build (.dmg)"]
    EV --> SMOKE["live-smoke job: only reports<br/>whether a Deepgram secret is set"]
    PR["Pull request opened or updated"] --> POLICY["pr-policy.yml: secret scan and commit<br/>metadata check, run from the base commit"]
```

The frontend threshold applies to lines, branches, functions and statements. The Rust line coverage leaves out the OS glue files and the vendored tinyasr crate; the exact pattern is in the command below. To run the same checks locally:

```bash
rustup component add rustfmt clippy llvm-tools-preview
cargo install cargo-llvm-cov
pnpm install --frozen-lockfile

# Repository policy regression tests (needs python3)
PYTHONDONTWRITEBYTECODE=1 GIT_CONFIG_GLOBAL=/dev/null sh testutil/repo_policy/test_t0_0_remediation.sh

# Frontend
pnpm typecheck
pnpm test
pnpm exec vitest run --coverage      # 85% threshold

# Rust
cargo fmt --manifest-path src-tauri/Cargo.toml --check
cargo clippy --manifest-path src-tauri/Cargo.toml --all-targets -- -D warnings
cargo test --manifest-path src-tauri/Cargo.toml
cargo llvm-cov --manifest-path src-tauri/Cargo.toml --fail-under-lines 85 \
  --ignore-filename-regex '(^|/)(hotkey/|inject/macos|context/macos|audio/capture)|(^|/)(lib\.rs|main\.rs)$|(^|/)vendor/tinyasr/'

# Hygiene: each command should print nothing
grep -rnI --exclude-dir=target "danger_accept_invalid_certs" src-tauri/src src
grep -rn "std::process::Command" src-tauri/src
grep -rnE 'println!|eprintln!|dbg!' src-tauri/src
grep -rnE 'eval\(|new Function\(|dangerouslySetInnerHTML' src

# End to end (the tests drive your installed Google Chrome)
pnpm exec playwright install chromium
pnpm e2e
```

CI also does the following, which the commands above do not cover:

- The hygiene step checks tracked file names.
- The repository policy step adds `--tracked-only`, which reports the tests that read the local-only governance files as `SKIP`. Without the flag the suite runs in full and needs those files.
- On pushes, it scans commit metadata and checks for secrets. Pull requests get similar checks from [`pr-policy.yml`](.github/workflows/pr-policy.yml).
- On `v*` tags, a separate job runs `pnpm tauri build`.

### Opt-in tests

These are ignored by default.

```bash
# Accuracy on the fixtures with a real Whisper model
WHISPERSPREE_TEST_MODEL=/path/to/ggml-tiny.bin \
  cargo test --manifest-path src-tauri/Cargo.toml --test asr_golden -- --ignored

# Accuracy and live partials on the fixtures with the real tinyasr pack
WHISPERSPREE_TEST_TINYASR=/path/to/en-es-it-pt.tzf \
WHISPERSPREE_TEST_SILERO=/path/to/silero_vad.onnx \
  cargo test --manifest-path src-tauri/Cargo.toml --test tinyasr_golden -- --ignored

# Live Deepgram smoke test
WHISPERSPREE_LIVE_DG=1 WHISPERSPREE_DG_KEY=your-deepgram-key \
  cargo test --manifest-path src-tauri/Cargo.toml --test deepgram -- --ignored
```

Set `WHISPERSPREE_LOG=debug` for more detailed logs.

## Privacy and security

### What leaves your Mac

```mermaid
flowchart TD
    subgraph MAC["Your Mac"]
        MIC["Microphone"] --> VAD["Speech detection"]
        VAD -->|"local mode"| WH["tinyasr or whisper.cpp"]
        MODELS[("Model files")] --> WH
        WH --> TEXT["Transcript"]
        KEYS[("Keychain")]
        TEXT --> APP["Focused app"]
    end

    VAD -->|"cloud mode: audio"| DG["api.deepgram.com"]
    KEYS -->|"cloud mode: API key"| DG
    DG -->|"text"| TEXT
    HF["huggingface.co and its hf.co storage"] -->|"model download, only on request"| MODELS
    TEXT -.->|"not connected yet"| AN["api.anthropic.com"]
```

| During a dictation | Local mode | Cloud mode |
|---|---|---|
| Speech recognition | On your Mac | Deepgram |
| Audio sent off the Mac | None | Detected speech plus the 300 ms tail, over TLS |
| Network connections | None | `api.deepgram.com` |

To keep audio on your Mac, set the mode to `local`; `auto` uses the cloud whenever a Deepgram key is stored. Both local engines, tinyasr and Whisper, run entirely on the Mac.

If the cloud stream drops during a dictation, it is reopened once. If it is lost again, the session [continues on the configured local engine](#when-the-cloud-stream-drops) (tinyasr by default) when a model for it is installed, or on the other local engine when only that one has an installed model; from that point the audio stays on the Mac. With no local model installed the dictation ends with an error.

Model files are fetched only when you press a download button in Settings or onboarding. No model ships with the app, and starting the app or dictating never starts a download.

### Data on disk

App data lives in `~/Library/Application Support/WhisperSpree/`.

- **API keys** are kept in the macOS Keychain, not in app files. Fields that look like secrets are stripped from settings updates.
- **Settings** (`settings.json`) are written atomically with owner-only permissions.
- **Logs** (`logs/`) rotate daily, keep seven files, and redact saved API keys and common key, token and authorization header patterns.
- **Audio** is held in memory during a session. The current code does not write it to disk.
- **Speech models** (`models/`) are the files you downloaded. Deleting one in Settings removes its file; a tinyasr pack that was already loaded stays in memory until the app quits.
- **History** is not recorded: the app never opens the history database yet.

### Clipboard and secure fields

- After a paste, the previous clipboard text is restored, unless the clipboard changed in the meantime.
- When inserting into a normal field, an image or file on the clipboard is not overwritten; the text is typed instead.
- In a secure input field, or with no valid target app, nothing is typed or pasted. The text is placed on the clipboard, replacing what was there.

### Guard rails

- The web UI's content security policy limits it to app content and the Tauri IPC channel.
- Model downloads use HTTPS, are requested only from the model host (`huggingface.co`, `hf.co` and their subdomains), follow redirects only within those domains, and must match a pinned SHA-256 before they are installed. A compressed download is checked again after unpacking, against a second pinned SHA-256 and a size cap.
- The tinyasr pack is fetched from a pinned revision of its repository, not from a moving branch.
- CI fails if `danger_accept_invalid_certs` appears in the source, if the Rust core uses `std::process::Command` or print macros, or if the UI uses `eval` or `dangerouslySetInnerHTML`.
- There is no analytics or crash-reporting code.

## Contributing

- Name branches `milestone<N>/t<N>-<n>-<slug>`, for example `milestone3/t3-1-short-description`.
- `main` changes only through pull requests.
- Write [Conventional Commits](https://www.conventionalcommits.org/), for example `feat(asr): ...` or `fix(ci): ...`.
- Run the CI gate before opening a pull request.
- Record the reason for a new dependency in [docs/DEPENDENCIES.md](docs/DEPENDENCIES.md) and in the commit body.
- Design questions and the decisions taken on them are in [OPEN_QUESTIONS.md](OPEN_QUESTIONS.md).

## License

To be decided. The repository has no license file yet.

Third-party components added with the tinyasr engine, and the model files it downloads, are listed in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md). The vendored tinyasr source keeps its own Apache-2.0 licence in [`src-tauri/vendor/tinyasr/LICENSE`](src-tauri/vendor/tinyasr/LICENSE).
