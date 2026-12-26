pub mod audio;
pub mod cpal_io;
pub mod model;
pub mod pipewire_io;
pub mod providers;
pub mod realtime;
pub mod standby;

pub use audio::{
    Aec3Processor, AudioError, AudioGates, AudioIo, AudioPipeline, AudioResampler,
    FRAME_24K_SAMPLES, FRAME_48K_SAMPLES, FRAME_DURATION_MS, INTERNAL_SAMPLE_RATE, NullAudioIo,
    PlaybackRingBuffer, REALTIME_SAMPLE_RATE, f32_to_pcm16_le, pcm16_le_to_f32,
};
pub use cpal_io::{CpalAudioIo, open_audio_with_fallback, open_default_audio_or_null};
pub use model::{
    ModelEvent, RealtimeModel, RealtimeSession, SessionConfig, SessionUpdateSupport,
};
pub use pipewire_io::PipeWireCatAudioIo;
pub use providers::{
    ElevenLabsRealtimeModel, ElevenLabsRealtimeSession, ElevenLabsUsageMetadata, GeminiLiveModel,
    GeminiLiveSession, GeminiUsageMetadata, OpenAiRealtimeModel, OpenAiRealtimeSession,
    parse_elevenlabs_usage_metadata, parse_gemini_usage_metadata,
};
pub use realtime::{
    ClientSecret, DEFAULT_ELEVENLABS_API_BASE_URL, DEFAULT_GEMINI_API_BASE_URL,
    DEFAULT_OPENAI_API_BASE_URL, ProviderEndpointConfig, VoiceError,
};
pub use standby::{
    DEFAULT_IDLE_SLEEP_MS, FrameRingBuffer, IdleActivityTracker, LocalSpeechDetector,
    PRE_ROLL_FRAMES, SILENCE_TAIL_FRAMES, StandbyQueues, WAKE_AUDIO_MAX_FRAMES,
    WAKE_RETRY_COOLDOWN_MS, WakeReason, compute_rms,
};
