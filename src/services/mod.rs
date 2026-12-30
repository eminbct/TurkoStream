pub mod audio_fx;
pub mod discord_rpc;
pub mod downloader;
pub mod fusion;
#[cfg(windows)]
pub mod gamepad;
pub mod media_controls;
pub mod media_info;
pub mod metadata;
pub mod hls_audio;
pub mod mkv_cues;
pub mod motion;
#[cfg(test)]
mod motion_frc_test;
pub mod opensubtitles;
pub mod playback;
pub mod playlist;
pub mod secret_store;
pub mod settings;
pub mod silero;
pub mod smartskip;
pub mod stream_caps;
pub mod sub_sync;
pub mod subtitle_extract;
pub mod translate;
pub mod tracks;
pub mod video;
pub mod vision;
