//! Speech of the native brain, ported from `src/freefall/audio`: PCM16 mono
//! in, a transcript out.
//!
//! Speech models that run inside Python (parakeet, canary, in-process
//! whisper) are not here; `whisper-local`, a server on this computer's
//! loopback, is how speech stays on it.
//!
//! The early transcriber and the pipeline spawn local tasks: they run inside
//! a tokio `LocalSet`.

pub mod audio;
mod early;
mod pipeline;
mod stt;
mod task;
#[rustfmt::skip]
pub mod utterance;
mod vad;

pub use early::{EarlyTranscriber, early_enabled};
pub use pipeline::{Kind, VoiceEvent, VoicePipeline};
pub use stt::{Failed, SettingError, Stt, SttError, make_stt, voice_stays_local};
pub use utterance::{clean_transcript, heard_speech, is_stop};
pub use vad::{EnergyVad, VadEvent};
