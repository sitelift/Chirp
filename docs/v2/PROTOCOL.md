# Dictation protocol

How a client streams live audio to `chirp-server` and gets text back. The
server side is described in [SERVER.md](SERVER.md).

One WebSocket connection per dictation at path `/dictate`:

1. Client sends text: `{"type":"start","sample_rate":16000,"format":"s16le","channels":1,"context":{"app":"<window class>","title":"<window title>","kind":"terminal"|"chat"|"email"|"code"|"other"}}`
2. Server answers text: `{"type":"ready"}`
3. Client sends binary messages: raw PCM, signed 16-bit little-endian, mono, 16 kHz, 20 to 60 ms each.
4. While audio arrives the server may send text: `{"type":"partial","stable":"...","tentative":"..."}` (`stable`: words that will not change; `tentative`: words that may).
5. Client sends text `{"type":"stop"}`, or `{"type":"cancel"}` (server sends nothing more and closes).
6. Server sends text `{"type":"final","text":"...","audio_seconds":N,"recognition_ms":N,"cleanup_ms":N}` and closes. On failure at any point: `{"type":"error","message":"<one plain sentence>"}` and closes.

Reject anything else (wrong sample rate, text where audio is expected, more than 5 minutes of audio) with an `error`.
