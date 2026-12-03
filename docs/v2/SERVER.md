# chirp-server (spike)

Status: first step, 2026-12-02. A headless Linux program that runs Chirp's own
speech recognizer. It is groundwork for a possible server mode (speech
recognition on a machine with a graphics card, a thin client elsewhere sending
audio and receiving text). Nothing here changes the Windows app or its scope;
see "Non-goals" in [DIRECTION.md](DIRECTION.md).

## What it is today

`server/` is a separate Cargo package with one binary, `chirp-server`. It does
not use Tauri, a window, a microphone or any Windows API. It compiles two of the
app's files by path, so there is one recognizer, not two:

- `src-tauri/src/asr.rs`: builds the sherpa-onnx Parakeet TDT recognizer and
  decodes audio, including the dropped-segment recovery and the long-recording
  chunking the app uses for the final transcript.
- `src-tauri/src/cleanup.rs`: spoken commands ("comma", "new line", ...).

It runs the app's final-transcript path: the complete recording through
`asr::transcribe_recording`, then `cleanup::spoken_text`. It uses the same CPU
model (Parakeet TDT 0.6B v3 int8), greedy decoding and thread count (cores
clamped to 1..=6, or `CHIRP_ASR_THREADS`), and warms up on one second of
silence, as the app does.

Commands:

```bash
chirp-server transcribe <file.wav> [--model-dir DIR]
chirp-server serve --listen 127.0.0.1:PORT [--model-dir DIR]
```

- `transcribe` prints the text on stdout, and model load, warmup, audio length
  and recognition time on stderr.
- `serve` loads the model once and answers `POST /transcribe` with a WAV body:
  `{"text": "...", "audio_seconds": N, "recognition_ms": N}`. Errors are
  `{"error": "..."}` with status 400, 404, 405 or 413. It only listens on a
  loopback address and handles one request at a time.

Audio must be 16 kHz WAV (integer or float; several channels are averaged).
There is no resampling yet.

## Build

Linux x86_64 with Rust (rustup) and a C/C++ toolchain:

```bash
cd server
cargo build --release
```

By default sherpa-onnx is linked statically (CPU only), so the binary has no
extra shared libraries. The `sherpa-onnx-sys` build script downloads the
prebuilt archive `sherpa-onnx-v1.12.36-linux-x64-static-lib.tar.bz2` from the
sherpa-onnx GitHub releases. Offline, put that archive in a directory and set
`SHERPA_ONNX_ARCHIVE_DIR` to it.

Tests (the moved recognizer helpers and the spoken-commands pass):

```bash
cargo test --release
```

## Model

The model is the one the app downloads (`src-tauri/downloads.json`, group
`cpu`): `sherpa-onnx-nemo-parakeet-tdt-0.6b-v3-int8.tar.bz2` from the
sherpa-onnx `asr-models` release. Extract it anywhere and pass the directory
holding `encoder.int8.onnx`, `decoder.int8.onnx`, `joiner.int8.onnx` and
`tokens.txt` with `--model-dir` or `CHIRP_ASR_MODEL_DIR`. Without either, the
server looks where the app keeps it:
`$XDG_CONFIG_HOME/com.chirp.app/models/sherpa/sherpa-onnx-nemo-parakeet-tdt-0.6b-v3-int8`
(`$CHIRP_MODELS_DIR` replaces `.../com.chirp.app/models`).

## Example

```bash
chirp-server transcribe sample.wav --model-dir ~/models/parakeet-int8
chirp-server serve --listen 127.0.0.1:8765 --model-dir ~/models/parakeet-int8 &
curl --data-binary @sample.wav http://127.0.0.1:8765/transcribe
```

## CUDA (not built yet)

The Windows app's GPU path (`engine.rs`, `downloads.json` groups `cuda` and
`fp32`) uses the sherpa-onnx CUDA 12 / cuDNN 9 build, NVIDIA's cuBLAS, cuDNN,
CUDA runtime and cuFFT libraries, and the FP32 Parakeet model with the `cuda`
provider and four threads. A Linux CUDA build of `chirp-server` would need the
same pieces for Linux:

- sherpa-onnx `sherpa-onnx-v1.12.36-cuda-12.x-cudnn-9.x-linux-x64-gpu.tar.bz2`
  (shared libraries, including onnxruntime with its CUDA provider), linked with
  `cargo build --release --no-default-features --features shared` and
  `SHERPA_ONNX_LIB_DIR` pointing at its `lib` directory;
- at run time: an NVIDIA driver, CUDA 12 runtime, cuBLAS, cuFFT and cuDNN 9
  libraries on the library path (Linux builds of the wheels the app pins, or the
  distribution's CUDA packages);
- the FP32 model (group `fp32` in `downloads.json`) and a `--provider cuda`
  option, which `asr::create_recognizer` already accepts.

This has not been tried.

## Not there yet

- Streaming audio from a client; any protocol beyond one WAV per request.
- Authentication, TLS, listening beyond loopback, concurrent requests.
- Resampling (non-16 kHz input), VAD and speculative prefixes.
- Snippets, Words, the router and cloud cleanup. Words only feed the cleanup
  model's dictionary, so they never sit between recognition and text.
- CUDA, a model download command, packaging and a service unit.
