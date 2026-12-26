//! Local performance log. Never pass audio, transcript, clipboard, settings, window titles or raw errors to the writer.
use crate::settings::Channel;
use chrono::{Local, SecondsFormat};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use std::sync::LazyLock;
#[cfg(not(test))]
use std::sync::mpsc;
use std::time::{Duration, Instant};
use voicekey_core::timing::Probe;
use voicekey_core::util::now_ms;
#[cfg(not(test))]
use voicekey_core::util::data_file;

#[cfg(not(test))]
static LOG: LazyLock<mpsc::SyncSender<Value>> = LazyLock::new(|| {
    const LIMIT: u64 = 2 * 1024 * 1024;
    let (tx, rx) = mpsc::sync_channel::<Value>(256);
    let _ = std::thread::Builder::new().name("diagnostics".into()).spawn(move || {
        let path = data_file("voicekey.log");
        let started = Instant::now();
        let interval = Duration::from_secs(15 * 60);
        let mut next = started + interval;
        loop {
            let mut row = match rx.recv_timeout(next.saturating_duration_since(Instant::now())) {
                Ok(row) => row,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => json!({
                    "event":"resources", "time":Local::now().to_rfc3339_opts(SecondsFormat::Millis, false)
                }),
            };
            if matches!(row["event"].as_str(), Some("startup" | "start" | "resources")) {
                row["uptime_s"] = started.elapsed().as_secs().into();
                #[cfg(windows)]
                if let Some((private, resident, handles)) = voicekey_platform::process_memory() {
                    row["private_kib"] = (private / 1024).into();
                    row["working_set_kib"] = (resident / 1024).into();
                    row["handles"] = handles.into();
                }
            }
            if Instant::now() >= next { next = Instant::now() + interval; }
            let _ = append(&path, &row, LIMIT);
        }
    });
    tx
});

pub fn init() {
    log(json!({"event":"startup", "version":env!("CARGO_PKG_VERSION"), "schema":2}));
}

fn append(path: &Path, row: &Value, limit: u64) -> io::Result<()> {
    let mut bytes = serde_json::to_vec(row)?;
    bytes.push(b'\n');
    if path.metadata().is_ok_and(|m| m.len() + bytes.len() as u64 > limit) {
        fs::rename(path, path.with_extension("log.1"))?;
    }
    OpenOptions::new().create(true).append(true).open(path)?.write_all(&bytes)
}

#[cfg(test)]
thread_local! { static TEST_ROWS: std::cell::RefCell<Vec<Value>> = const { std::cell::RefCell::new(Vec::new()) }; }

fn log(mut row: Value) {
    row["time"] = Local::now().to_rfc3339_opts(SecondsFormat::Millis, false).into();
    #[cfg(test)]
    { TEST_ROWS.with(|rows| rows.borrow_mut().push(row)); }
    #[cfg(not(test))]
    let _ = LOG.try_send(row);
}

pub fn clock_ms() -> u64 {
    static CLOCK: LazyLock<Instant> = LazyLock::new(Instant::now);
    CLOCK.elapsed().as_millis() as u64
}

pub fn hotkey(status: &'static str) {
    log(json!({"event":"hotkey", "status":status}));
}

pub fn recorder_error() {
    log(json!({"event":"recorder_error"}));
}

fn ms(from: Instant, to: Instant) -> u64 {
    to.saturating_duration_since(from).as_millis() as u64
}

#[derive(Default)]
struct Run {
    probe: Probe,
    start: Option<Instant>,
    first: Option<Instant>,
    last: Option<Instant>,
    last_change: Option<Instant>,
    partials: usize,
    max_queue: Duration,
    max_handler: Duration,
    hud_samples: u32,
    hud_acks: u32,
    hud_last: Option<Instant>,
    hud_max: u64,
}

impl Run {
    fn report(&self, end: Instant, status: &'static str, chars: Option<usize>) -> Value {
        let s = self.probe.snapshot();
        let returned = matches!(status, "ok" | "empty" | "error");
        let since_start = |at| self.start.map(|start| ms(start, at));
        let since_stop = |at: Instant| s.stopped.and_then(|t| at.checked_duration_since(t)).map(|d| d.as_millis());
        json!({
            "event":"engine", "status":status, "chars":chars,
            "asr_complete":s.asr_complete, "end_polls":s.end_polls, "used_polished":s.used_polished,
            "audio_ms":s.audio_ms, "audio_after_stop_ms":s.stopped.map(|_| s.after_stop_audio_ms),
            "first_frame_ms":s.first_frame.and_then(since_start), "audio_passes":s.attempts,
            "partials":self.partials, "first_partial_ms":self.first.and_then(since_start),
            "last_partial_after_stop_ms":self.last.and_then(since_stop),
            "last_change_after_stop_ms":self.last_change.and_then(since_stop),
            "last_change_to_result_ms":self.last_change.filter(|_| returned).map(|t| ms(t,end)),
            "drain_ms":s.eof.and_then(since_stop), "eof_to_result_ms":s.eof.filter(|_| returned).map(|t| ms(t,end)),
            "stop_to_result_ms":since_stop(end).filter(|_| returned), "engine_ms":since_start(end),
            "stop_to_abort_ms":since_stop(end).filter(|_| !returned),
            "partial_queue_max_ms":self.max_queue.as_millis(), "partial_handler_max_ms":self.max_handler.as_millis(),
            "result_queue_ms":returned.then(|| end.elapsed().as_millis()),
            "hud_samples":self.hud_samples, "hud_acks":self.hud_acks,
            "hud_roundtrip_max_ms":(self.hud_acks>0).then_some(self.hud_max),
            "ws_reads":s.reads, "ws_wait_avg_ms":s.read_time.as_millis().checked_div(s.reads as u128),
            "ws_wait_max_ms":(s.reads>0).then(||s.max_read.as_millis()),
            "tail_ws_reads":s.tail_reads, "tail_ws_wait_ms":(s.tail_reads>0).then(||s.tail_read_time.as_millis())
        })
    }
}

#[derive(Default)]
pub struct Session {
    pub output: Output,
    started: Option<Instant>,
    runs: HashMap<(Channel, usize), Run>,
}

impl Session {
    pub fn begin(&mut self, mode: &'static str) {
        if mode != "resume" { self.output.id = now_ms(); }
        self.started = Some(Instant::now());
        self.output.stop = None;
        log(json!({"event":"start", "id":self.output.id, "mode":mode}));
    }

    pub fn engine(&mut self, ch: Channel, seg: usize) -> Probe {
        let run = Run { start:self.started, ..Default::default() };
        let probe = run.probe.clone();
        self.runs.insert((ch,seg), run);
        log(json!({"event":"engine_start", "id":self.output.id, "channel":ch, "segment":seg}));
        probe
    }

    pub fn changed(&mut self, ch: Channel, seg: usize, at: Instant) {
        if let Some(r) = self.runs.get_mut(&(ch, seg)) {
            r.last_change = Some(at);
        }
    }

    pub fn partial(&mut self, ch: Channel, seg: usize, at: Instant, received: Instant) {
        if let Some(r) = self.runs.get_mut(&(ch,seg)) {
            r.first.get_or_insert(at);
            r.last = Some(at);
            r.partials += 1;
            r.max_queue = r.max_queue.max(received.saturating_duration_since(at));
            r.max_handler = r.max_handler.max(received.elapsed());
        }
    }

    // Only the single-channel preview uses the HUD. Sample at most twice a second.
    pub fn hud_sample(&mut self) -> Option<(u64,u64)> {
        let run = self.runs.values_mut().next()?;
        if run.hud_last.is_some_and(|t| t.elapsed() < Duration::from_millis(500)) { return None; }
        run.hud_last = Some(Instant::now());
        run.hud_samples += 1;
        Some((self.output.id, clock_ms()))
    }

    pub fn hud_ack(&mut self, id: u64, elapsed: u64) {
        if id == self.output.id {
            if let Some(r) = self.runs.values_mut().next() {
                r.hud_acks += 1;
                r.hud_max = r.hud_max.max(elapsed);
                return;
            }
        }
        if elapsed >= 250 {
            log(json!({"event":"hud_late", "id":id, "roundtrip_ms":elapsed}));
        }
    }

    pub fn stop(&mut self, at: Instant) {
        self.output.stop = Some(at);
        for r in self.runs.values() { r.probe.stop(at); }
        log(json!({"event":"stop", "id":self.output.id, "record_ms":self.started.map(|t| ms(t,at))}));
    }

    pub fn finish(&mut self, ch: Channel, seg: usize, end: Instant, status: &'static str, chars: Option<usize>) {
        if let Some(r) = self.runs.remove(&(ch,seg)) {
            let mut row = r.report(end, status, chars);
            row["id"] = self.output.id.into();
            row["channel"] = ch.id().into();
            row["segment"] = seg.into();
            log(row);
        }
    }

    pub fn close(&mut self, reason: &'static str) {
        for (ch,seg) in self.runs.keys().copied().collect::<Vec<_>>() {
            self.finish(ch,seg,Instant::now(),reason,None);
        }
        log(json!({"event":"close", "id":self.output.id,"reason":reason}));
    }
}

#[derive(Default, Clone, Copy)]
pub struct Output {
    id: u64,
    stop: Option<Instant>,
}

impl Output {
    pub fn paste_issue(self, ch: Channel, reason: &'static str, backup: Option<bool>) {
        log(json!({"event":"paste_issue", "id":self.id, "channel":ch,
            "reason":reason, "backup_written":backup}));
    }
    pub fn delivery(self, ch: Channel, method: &'static str, chars: usize, ok: bool, started: Instant, focus: Option<Duration>, clipboard: Option<Duration>) {
        let end = Instant::now();
        log(json!({"event":"output", "id":self.id, "channel":ch, "method":method, "chars":chars,
            "delivery_check":(method != "stream_finish").then_some(ok), "focus_ms":focus.map(|d| d.as_millis()),
            "clipboard_ms":clipboard.map(|d| d.as_millis()), "output_ms":ms(started,end),
            "stop_to_output_ms":self.stop.map(|t| ms(t,end))}));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Channel::{Doubao, Wetype};

    fn rows() -> Vec<Value> {
        TEST_ROWS.with(|r| r.take())
    }

    #[test]
    fn trace_separates_backlog_finalization_and_output() {
        let mut session = Session::default();
        session.begin("single");
        let probe = session.engine(Wetype, 0);
        let frame = [0; 320];
        probe.consumed(Some(&frame));
        let (id, _) = session.hud_sample().unwrap();
        assert!(session.hud_sample().is_none());
        session.hud_ack(id, 32);
        let stop = Instant::now();
        session.stop(stop);
        probe.consumed(Some(&frame));
        session.changed(Wetype, 0, stop);
        session.partial(Wetype,0,stop,Instant::now());
        probe.consumed(None);
        let end = probe.snapshot().eof.unwrap() + Duration::from_millis(250);
        session.finish(Wetype,0,end,"ok",Some(5));
        session.output.delivery(Wetype,"paste",5,true,stop,Some(Duration::ZERO),Some(Duration::from_millis(4)));
        let log = rows();
        assert_eq!(log.len(),5);
        assert!(log.iter().all(|v| v["id"]==id && v["time"].is_string()));
        let e = &log[3];
        assert_eq!(e["audio_ms"],40);
        assert_eq!(e["audio_after_stop_ms"],20);
        assert_eq!(e["eof_to_result_ms"],250);
        assert_eq!(e["hud_roundtrip_max_ms"],32);
        assert_eq!(e["partials"],1);
        assert_eq!(e["last_change_after_stop_ms"], 0);
        assert!(e["ws_wait_avg_ms"].is_null());
        assert_eq!(log[4]["clipboard_ms"],4);
        assert_eq!(log[4]["method"],"paste");
    }

    #[test]
    fn separate_channels_resume_and_abort_do_not_invent_results() {
        let mut s = Session::default();
        s.begin("pick");
        let first = s.engine(Doubao,0);
        s.engine(Wetype,0);
        let stop = Instant::now();
        s.stop(stop);
        s.finish(Wetype,0,Instant::now(),"empty",Some(0));
        s.begin("resume");
        let second = s.engine(Doubao,1);
        s.stop(Instant::now());
        assert_eq!(first.snapshot().stopped,Some(stop));
        assert!(second.snapshot().stopped.is_some());
        s.close("timeout");
        s.finish(Doubao,1,Instant::now(),"ok",Some(999));
        let log = rows();
        let runs: Vec<_> = log.iter().filter(|v| v["event"]=="engine").collect();
        assert_eq!(runs.len(),3);
        assert_eq!(runs[0]["status"],"empty");
        for v in &runs[1..] {
            assert_eq!(v["channel"],"doubao");
            assert_eq!(v["status"],"timeout");
            assert!(v["stop_to_result_ms"].is_null() && v["drain_ms"].is_null());
        }
    }

    #[test]
    fn failed_and_cancelled_runs_have_no_fabricated_timings() {
        for status in ["error", "cancelled"] {
            let mut s = Session::default();
            s.begin("single");
            s.engine(Doubao, 0);
            if status == "error" {
                s.finish(Doubao, 0, Instant::now(), status, None);
            } else {
                s.close(status);
            }
            let log = rows();
            let report = &log[2];
            assert_eq!(report["status"], status);
            for key in ["chars", "first_frame_ms", "drain_ms", "stop_to_result_ms", "ws_wait_max_ms"] {
                assert!(report[key].is_null());
            }
        }
    }
    #[test]
    fn two_file_rotation_keeps_last_complete_rows() {
        let path = std::env::temp_dir().join(format!("voicekey-{}-{}.log",std::process::id(),now_ms()));
        for n in 1..=3 { append(&path,&json!({"n":n}),10).unwrap(); }
        let old = path.with_extension("log.1");
        for (file,n) in [(old,2),(path,3)] {
            let data = fs::read_to_string(&file).unwrap();
            assert!(data.ends_with('\n'));
            assert_eq!(serde_json::from_str::<Value>(&data).unwrap(),json!({"n":n}));
            fs::remove_file(file).unwrap();
        }
    }
}
