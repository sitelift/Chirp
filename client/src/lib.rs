//! chirp-client: Chirp's thin Linux client. It records the microphone,
//! streams it to a Chirp server over a WebSocket (docs/v2/PROTOCOL.md) and
//! pastes the text that comes back. The desktop shell runs it as a child
//! process and drives it over standard input and output (see README.md).
pub mod audio;
pub mod context;
pub mod controller;
pub mod desktop;
pub mod events;
pub mod levels;
pub mod protocol;
pub mod session;
