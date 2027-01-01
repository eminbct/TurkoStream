use super::{sync, Pcm, Source};
use std::{future::Future, sync::Arc, time::Instant};

/// PCM at the video clock, 8 kHz mid/side, with any leading gap in seconds.
/// The cached path must never start a whole-stream network read.
pub(crate) trait PcmProvider: Sync {
    fn remote(&self) -> bool;
    fn identity(&self) -> (&str, String);
    fn pcm(&self, cached: bool, at: f64, len: f64, deadline: Instant)
        -> impl Future<Output = Result<Arc<Pcm>, String>> + Send;
}

pub(crate) struct Ffmpeg<'a> {
    pub source: &'a Source,
    pub reads: &'a sync::Reads,
    pub rendition: Option<Source>,
    pub clusters: Option<sync::Reads>,
}

impl PcmProvider for Ffmpeg<'_> {
    fn remote(&self) -> bool {
        self.source.ctx.is_http()
    }

    fn identity(&self) -> (&str, String) {
        (self.source.ctx.media_name(), self.source.track())
    }

    async fn pcm(&self, cached: bool, at: f64, len: f64, deadline: Instant) -> Result<Arc<Pcm>, String> {
        if cached {
            return self.reads.pcm_near(self.source, at, len, deadline).await;
        }
        if let Some(audio) = &self.rendition {
            // An isolated rendition is admitted on the text budget. Never
            // turn its failure into a video download under that budget.
            return self.reads.pcm(audio, at, len, deadline).await;
        }
        if let Some(clusters) = &self.clusters {
            if let Ok(pcm) = clusters.pcm_near(self.source, at, len, deadline).await {
                return Ok(pcm);
            }
        }
        self.reads.pcm(self.source, at, len, deadline).await
    }
}
