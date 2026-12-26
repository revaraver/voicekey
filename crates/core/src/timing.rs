//! One observer per engine run. Only counters and monotonic timestamps cross this boundary.
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

tokio::task_local! { static ACTIVE: Probe; }

#[derive(Clone, Default)]
pub struct Probe(Arc<Mutex<Snapshot>>);

#[derive(Clone, Default)]
pub struct Snapshot {
    pub first_frame: Option<Instant>,
    pub eof: Option<Instant>,
    pub audio_ms: u64,
    pub after_stop_audio_ms: u64,
    pub reads: u64,
    pub read_time: Duration,
    pub max_read: Duration,
    pub tail_reads: u64,
    pub tail_read_time: Duration,
    pub stopped: Option<Instant>,
    pub attempts: u32,
    pub asr_complete: Option<bool>,
    pub end_polls: Option<usize>,
    pub used_polished: Option<bool>,
}

impl Probe {
    pub async fn scope<F: Future>(&self, f: F) -> F::Output {
        ACTIVE.scope(self.clone(), f).await
    }

    pub fn current() -> Option<Self> {
        ACTIVE.try_with(Clone::clone).ok()
    }

    pub fn snapshot(&self) -> Snapshot {
        self.0.lock().unwrap().clone()
    }

    pub(crate) fn finalization(&self, recognized: bool, polls: usize, polished: bool) {
        let mut s = self.0.lock().unwrap();
        s.asr_complete = Some(recognized);
        s.end_polls = Some(polls);
        s.used_polished = Some(polished);
    }

    pub fn stop(&self, now: Instant) {
        self.0.lock().unwrap().stopped.get_or_insert(now);
    }

    // Observe consumption by the engine, not the microphone or the producer of the paced queue.
    pub fn consumed(&self, frame: Option<&[i16]>) {
        let mut s = self.0.lock().unwrap();
        if let Some(pcm) = frame {
            if s.first_frame.is_none() || s.eof.is_some() {
                s.attempts += 1;
                s.first_frame.get_or_insert_with(Instant::now);
                s.eof = None;
            }
            let ms = pcm.len() as u64 / 16;
            s.audio_ms += ms;
            if s.stopped.is_some() {
                s.after_stop_audio_ms += ms;
            }
        } else {
            s.eof.get_or_insert_with(Instant::now);
        }
    }

    pub(crate) fn socket_read(elapsed: Duration) {
        let _ = ACTIVE.try_with(|p| {
            let mut s = p.0.lock().unwrap();
            if s.eof.is_some() {
                s.tail_reads += 1;
                s.tail_read_time += elapsed;
            } else if s.first_frame.is_some() {
                // Time waiting for data, not a network RTT measurement. Exclude startup handshakes.
                s.reads += 1;
                s.read_time += elapsed;
                s.max_read = s.max_read.max(elapsed);
            }
        });
    }
}

pub async fn recv(audio: &mut crate::Audio) -> Option<Vec<i16>> {
    let frame = audio.recv().await;
    let _ = ACTIVE.try_with(|p| p.consumed(frame.as_deref()));
    frame
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn scoped_counts_do_not_mix_or_include_leading_silence() {
        let a = Probe::default();
        let b = Probe::default();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        tx.send(vec![0; 320]).unwrap();
        drop(tx);
        tokio::join!(a.scope(async {
            let mut paced = crate::audio::lead(rx);
            while paced.recv().await.is_some() {}
            Probe::socket_read(Duration::from_millis(7));
        }), b.scope(async {
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            tx.send(vec![0; 320]).unwrap();
            drop(tx);
            b.stop(Instant::now());
            recv(&mut rx).await.unwrap();
            Probe::socket_read(Duration::from_millis(11));
            assert!(recv(&mut rx).await.is_none());
        }));
        let (a, b) = (a.snapshot(), b.snapshot());
        assert_eq!((a.audio_ms, a.after_stop_audio_ms, a.reads, a.tail_reads), (20, 0, 0, 1));
        assert_eq!((b.audio_ms, b.after_stop_audio_ms, b.reads, b.tail_reads), (20, 20, 1, 0));
        assert_eq!(b.max_read.as_millis(), 11);
        assert!(a.eof.is_some() && b.eof.is_some() && Probe::current().is_none());
    }
}
