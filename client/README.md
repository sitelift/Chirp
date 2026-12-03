# chirp-client

Chirp's thin Linux client. Press, talk, release: it records the default
microphone, streams the audio to a Chirp server (the speech pipeline running
on a machine with a graphics card), and pastes the text that comes back into
the window you were in. It is one small static program meant to be run by a
desktop shell, which draws the pill from what the client prints.

The server protocol is in [docs/v2/PROTOCOL.md](../docs/v2/PROTOCOL.md).

## What it needs on the machine

- **PipeWire's `pw-record`** for the microphone (`pipewire-bin` on Debian,
  `pipewire` on Arch, Fedora and most others).
- **`wl-copy` / `wl-paste`** from wl-clipboard for the clipboard.
- **Hyprland's `hyprctl`** to read the focused window and send the paste
  shortcut. Without Hyprland the text is left on the clipboard and the final
  event says `"pasted":false`.

No audio or TLS libraries: the binary is self-contained.

## Build

```bash
rustup target add x86_64-unknown-linux-musl
cargo build --release --target x86_64-unknown-linux-musl
# target/x86_64-unknown-linux-musl/release/chirp-client
```

The result is one static binary of about 1.9 MB, using about 1.5 MB of
memory idle and 1.8 MB while recording. rustls' crypto (ring) compiles a
little C; `.cargo/config.toml` points the musl target at the system `cc`, so
no musl toolchain is needed. A plain `cargo build --release` gives the usual
glibc binary instead.
`cargo test` runs everything without a microphone or network: an in-process
mock server stands in for the real one.

## Run

```bash
chirp-client run --server ws://tower.example:8765/dictate
```

| Option | |
|---|---|
| `--server <url>` | The server's dictation endpoint, `ws://` or `wss://`. Required. |
| `--file <wav>` | Play a WAV at real-time speed instead of recording the microphone; its end counts as `stop`. For tests. |
| `--no-paste` | Leave the clipboard alone and paste nothing; the text is only in the `final` event. |

To try it without a server, run the mock (it answers every dictation with a
fixed text) and type commands:

```bash
cargo run --example mock_server -- --listen 127.0.0.1:8765
chirp-client run --server ws://127.0.0.1:8765/dictate --no-paste
start
stop
```

## Commands (standard input, one per line)

| Command | |
|---|---|
| `start` | Start a dictation: recording begins at once. Ignored while one is running. |
| `stop` | The key was released: finish and paste. |
| `cancel` | Throw the dictation away, in any state. |
| `quit` | Cancel what is running and exit. The end of input does the same. |

## Events (standard output, one JSON object per line)

```json
{"event":"state","state":"connecting"}
{"event":"level","rms":0.42,"peak":0.57}
{"event":"partial","stable":"Hello","tentative":" the"}
{"event":"final","text":"Hello there.","pasted":true,"ms":{"release_to_text":140,"release_to_pasted":162}}
{"event":"state","state":"error","message":"The server doesn't answer."}
```

- `state`: `idle` (printed at startup and after every dictation),
  `connecting`, `recording` (the server is ready), `processing` (released,
  waiting for the text), `done`, `error`. `message` comes only with `error`
  and is one short sentence for a person. Every dictation ends in `idle`,
  whatever happened; a failed dictation never ends the process.
- `level`: about 30 a second from the moment recording starts until release.
  Computed like Chirp's microphone meter: `rms` is the RMS of the last 1/30 s
  scaled by 6 and capped at 1; `peak` holds the highest level and falls back
  gradually.
- `partial`: the server's live transcript, passed through.
- `final`: the text, whether it was pasted (never when it is empty), and
  milliseconds from release to the text and to the paste shortcut
  (`release_to_pasted` is `null` when nothing was pasted). Then `done`, then
  `idle`.

Timeouts: no `ready` within 5 s of `start`, or no `final` within 10 s of
`stop`, ends the dictation with an `error`.

## How it works

- **Recording:** `pw-record --raw --rate 16000 --channels 1 --format s16
  --latency 20ms -P '{ application.name = "Chirp" }' -` as a child process,
  reading raw samples from its standard output. It follows the system's
  default microphone and starts the moment `start` arrives; audio recorded
  while connecting is buffered and sent first. On `stop` it gets SIGINT so
  it flushes its last samples. Audio is only ever kept in memory.
- **Context:** `hyprctl activewindow -j` at `start` gives the window class,
  title and address. The class decides the `kind` sent to the server and the
  paste shortcut. Password managers and private browser windows send no
  title.
- **Paste:** while the server works, the current clipboard is saved
  (`wl-paste`). The text goes on the clipboard with `wl-copy`, then Hyprland
  sends the paste shortcut to the window that was focused at `start`
  (`CTRL SHIFT` + `V` for terminals, `CTRL` + `V` elsewhere):

  ```bash
  # Hyprland with a Lua config (0.55 and later): dispatch arguments are Lua
  hyprctl dispatch 'hl.dsp.send_shortcut({ mods = "CTRL", key = "V", window = "address:0x..." })'
  # Hyprland with a hyprlang config
  hyprctl dispatch sendshortcut "CTRL, V, address:0x..."
  ```

  The client tries the form that worked last time first, then the other.
  800 ms later the previous clipboard is put back, unless something else was
  copied meanwhile. If the shortcut can't be sent, the text stays on the
  clipboard and `final` says `"pasted":false`.

## Source layout

| File | |
|---|---|
| `src/main.rs` | Arguments, the stdin/stdout loop. |
| `src/controller.rs` | Commands; one dictation at a time. |
| `src/session.rs` | One dictation: record, connect, stream, finish, paste; timeouts and errors. |
| `src/audio.rs` | `pw-record` and `--file` sources, WAV loading. |
| `src/levels.rs` | The level meter. |
| `src/protocol.rs` | Protocol messages. |
| `src/context.rs` | Window class to kind, privacy, paste shortcut. |
| `src/desktop.rs` | Hyprland and wl-clipboard. |
| `src/events.rs` | The events printed for the shell. |
| `tests/` | End-to-end tests against the mock server (`tests/support/mock.rs`). |
| `examples/mock_server.rs` | The mock as a standalone program. |
