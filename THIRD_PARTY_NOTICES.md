# Third-party notices

This file covers the components added with the tinyasr speech engine: the
vendored tinyasr library, the tinyasr model files and the Silero VAD model. It
is not a complete inventory of the third-party software in WhisperSpree.
Listing every Rust crate and npm package the app is built from is a release
task that has not been done yet.

WhisperSpree's own licence is still to be decided (see the README).

## tinyasr (library)

| | |
|---|---|
| Component | tinyasr, a streaming speech-recognition library |
| Source | https://github.com/dkaraush/tinyasr |
| Version | commit `c2e03f26442ab2e4b9e14c3919a85eede2f86d84` (2026-12-29) |
| Licence | Apache License, Version 2.0 |
| How it is used | Source vendored without changes in `src-tauri/vendor/tinyasr` and compiled into the app |

Copyright the tinyasr authors.

The upstream repository has no `NOTICE` file, and its `LICENSE` leaves the
copyright line of the Apache appendix unfilled, so no more specific copyright
statement is available to reproduce here.

Licensed under the Apache License, Version 2.0 (the "License"); you may not use
this software except in compliance with the License. A copy of the License is
in [`src-tauri/vendor/tinyasr/LICENSE`](src-tauri/vendor/tinyasr/LICENSE) and
at http://www.apache.org/licenses/LICENSE-2.0.

Unless required by applicable law or agreed to in writing, software distributed
under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR
CONDITIONS OF ANY KIND, either express or implied. See the License for the
specific language governing permissions and limitations under the License.

The files are unmodified. How the copy was verified against upstream is
recorded in
[`src-tauri/vendor/tinyasr/VENDORED.md`](src-tauri/vendor/tinyasr/VENDORED.md).

The release of the same name on crates.io (`tinyasr 0.1.0`) is a different
build under GPL-3.0-or-later. WhisperSpree does not use it.

## tinyasr model files

| | |
|---|---|
| Component | tinyasr model pack `en-es-it-pt` (file `en-es-it-pt.tzf`): English, Spanish, Italian, Portuguese |
| Source | https://huggingface.co/TelegramMessenger/TinyASR |
| Version | revision `0b8ad96c026b90e3d47e20fa2b3d7b0c87a68239` |
| Licence | Apache License, Version 2.0, as stated on the model card at that revision |
| How it is used | Not bundled. Downloaded to the user's computer at run time, only when the user presses a download button |

Copyright the tinyasr authors.

Licensed under the Apache License, Version 2.0. A copy of the License is at
http://www.apache.org/licenses/LICENSE-2.0.

Training data attribution, from the upstream README:

> Models were trained primarily on [YODAS v3](https://huggingface.co/datasets/espnet/yodas3)
> (ESPnet, [CC BY 3.0](https://creativecommons.org/licenses/by/3.0/)), a corpus
> of Creative Commons-licensed YouTube audio; see the dataset card for
> per-source attribution.

Only the `en-es-it-pt` pack is offered by the app. Upstream publishes packs for
other languages, some with their own acknowledgements; add those here when a
pack is added to `src-tauri/resources/model_manifest.json`.

## Silero VAD

| | |
|---|---|
| Component | Silero VAD, a voice-activity detection model (file `silero_vad.onnx`) |
| Source | https://github.com/snakers4/silero-vad |
| Obtained from | https://huggingface.co/TelegramMessenger/TinyASR at revision `0b8ad96c026b90e3d47e20fa2b3d7b0c87a68239`, next to the tinyasr packs |
| Licence | MIT |
| How it is used | Not bundled. Downloaded at run time together with the first tinyasr pack, only when the user presses a download button |

```text
MIT License

Copyright (c) 2020-present Silero Team

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```
