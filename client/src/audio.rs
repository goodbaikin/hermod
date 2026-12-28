//! Records the microphone and what the machine plays, cut into utterances.
//!
//! What the machine plays is taken out of the microphone before deciding whether somebody talks, so a video on the
//! speakers is not taken for speech.
use crate::pb::{Heard, Listen, RecordInput, Recording as State, Utterance, heard::Heard as Event, record_input::Input};
use anyhow::{Context, Result, bail, ensure};
use sonora::{AudioProcessing, StreamConfig, config::{Config, EchoCanceller, HighPassFilter}};
use std::{collections::{BTreeMap, VecDeque}, sync::{Arc, Mutex, atomic::{AtomicBool, Ordering}}, thread, time::{Duration, Instant}};
use tokio::sync::{mpsc, watch};
use tokio_stream::{Stream, StreamExt};
use tonic::Status;

const RATE: usize = 16_000;
/// Samples of 0.1 s, the unit of everything here.
const FRAME: usize = RATE / 10;
/// Frames between looks whether the default device is another one.
const CHECK_EVERY: usize = 20;
/// The microphone must not stay open for somebody who went away.
const ALONE: Duration = Duration::from_secs(60);
const OPEN: Duration = Duration::from_secs(5);
/// About half an hour of speech; the oldest goes first.
const MAX_UNREAD: usize = 64 << 20;

type Frame = Vec<f32>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Source { Microphone, Output }

/// An open device. Dropping it closes it.
trait Device {
    /// The next 0.1 s, silent when the device has nothing.
    fn read(&mut self) -> Result<Frame>;
    /// Whether the user has chosen another device since.
    fn replaced(&mut self) -> bool;
}
type Open = Arc<dyn Fn(Source) -> Result<Box<dyn Device>> + Send + Sync>;

/// Splits a stream of frames into utterances by loudness.
///
/// A frame counts as voice when it is well above the quiet moments of the last half minute. The level itself says
/// little: through a quiet microphone speech can be softer than another room's noise. In doubt a frame is kept: a
/// speech recogniser returns nothing for noise, but cannot bring back words it never got.
struct Segmenter {
    before: VecDeque<Frame>,
    recent: VecDeque<f32>,
    said: Vec<Frame>,
    levels: Vec<f32>,
    voiced: usize,
    silence: usize,
    cuts: usize,
    bar: f32,
}

const ABOVE_QUIET: f32 = 2.5;
const MIN_LEVEL: f32 = 0.0015;
/// Utterances of full length in a row, after which the sound is taken for the room's own.
const MAX_CUTS: usize = 3;
const BEFORE: usize = 5;
const END_SILENCE: usize = 10;
const MAX_FRAMES: usize = 200;
const MIN_SPEECH: usize = 2;

fn level(f: &[f32]) -> f32 { (f.iter().map(|s| s * s).sum::<f32>() / f.len().max(1) as f32).sqrt() }

impl Segmenter {
    // A few quiet frames to begin with, for a user who talks the moment the microphone opens.
    fn new() -> Self { Segmenter { before: VecDeque::new(), recent: [MIN_LEVEL; 5].into(), said: vec![], levels: vec![], voiced: 0, silence: 0, cuts: 0, bar: 0.0 } }

    fn talking(&self) -> bool { !self.said.is_empty() }

    /// `heard` decides, `keep` is what goes into the utterance.
    fn push(&mut self, heard: &[f32], keep: Frame) -> Option<Frame> {
        let l = level(heard);
        self.recent.push_back(l);
        if self.recent.len() > 300 { self.recent.pop_front(); }
        if !self.talking() || self.cuts >= MAX_CUTS { // else a long remark would raise the bar for itself
            let mut sorted: Vec<f32> = self.recent.iter().copied().collect();
            sorted.sort_by(f32::total_cmp);
            self.bar = MIN_LEVEL.max(ABOVE_QUIET * sorted[(sorted.len() - 1) / 10]);
        }
        let voiced = l > self.bar;
        if !self.talking() {
            if voiced {
                self.levels = vec![0.0; self.before.len()];
                self.said = self.before.drain(..).collect();
                self.said.push(keep);
                self.levels.push(l);
                (self.voiced, self.silence) = (1, 0);
            } else {
                self.before.push_back(keep);
                if self.before.len() > BEFORE { self.before.pop_front(); }
            }
            return None;
        }
        self.said.push(keep);
        self.levels.push(l);
        self.voiced += voiced as usize;
        self.silence = if voiced { 0 } else { self.silence + 1 };
        if self.silence >= END_SILENCE { return self.flush() }
        if self.said.len() < MAX_FRAMES { return None }
        // Somebody talks on and on: cut at the quietest moment of the last 3 s, not inside a word.
        let last = self.said.len() - 30;
        let cut = (last..self.said.len()).min_by(|a, b| self.levels[*a].total_cmp(&self.levels[*b])).unwrap();
        let rest = self.said.split_off(cut);
        self.levels.drain(..cut);
        self.voiced = MIN_SPEECH;
        self.cuts += 1;
        Some(std::mem::replace(&mut self.said, rest).concat())
    }

    /// Ends the utterance in progress; None if it was too short to be speech.
    fn flush(&mut self) -> Option<Frame> {
        let said = std::mem::take(&mut self.said);
        self.levels.clear();
        let speech = std::mem::take(&mut self.voiced) >= MIN_SPEECH;
        (self.silence, self.cuts) = (0, 0);
        self.before = said.iter().rev().take(BEFORE).rev().cloned().collect(); // the next words may begin softly in this pause
        (speech && !said.is_empty()).then(|| said.concat())
    }
}

/// Played frames on their way from the thread of the output to that of the microphone.
type Played = Arc<Mutex<VecDeque<Frame>>>;

/// Removes what the machine plays from microphone frames, with the canceller of WebRTC.
///
/// The result tells whether the user talks. It is not what gets transcribed: where both sound at once the canceller
/// also damages the voice, and speech recognisers read the original better.
///
/// It has to see a sound played before it sees the echo; the other way round it removes nothing, for as long as the
/// recording lasts. The two devices deliver on their own schedules, and the output slips whenever a video pauses or
/// resumes. So microphone frames wait for HOLD more, and played frames that pile up are dropped. While nothing plays
/// the microphone passes untouched.
struct Echo { played: Played, apm: AudioProcessing, history: VecDeque<Frame>, waited: VecDeque<usize>, held: VecDeque<Frame>, since_sound: usize }

const HOLD: usize = 3;
/// Frames for which more than one played frame must have waited: not a mere hiccup.
const STEADY: usize = 10;
const AUDIBLE: f32 = 1e-4;
/// Frames during which a sound may still echo.
const TAIL: usize = 10;

fn audible(f: &[f32]) -> bool { f.iter().any(|s| s.abs() > AUDIBLE) }

impl Echo {
    fn new(played: Played) -> Self {
        let config = Config { echo_canceller: Some(EchoCanceller::default()), high_pass_filter: Some(HighPassFilter::default()), ..Default::default() };
        let stream = StreamConfig::new(RATE as u32, 1);
        Echo { played, apm: AudioProcessing::builder().config(config).capture_config(stream).render_config(stream).build(), history: VecDeque::new(), waited: VecDeque::new(), held: vec![vec![0.0; FRAME]; HOLD].into(), since_sound: TAIL }
    }

    /// Without the echo, and as recorded: the microphone frame HOLD before this one.
    fn clean(&mut self, frame: Frame) -> Result<(Frame, Frame)> {
        self.held.push_back(frame);
        let frame = self.held.pop_front().unwrap();
        let played = {
            let mut p = self.played.lock().unwrap();
            self.waited.push_back(p.len());
            if self.waited.len() > STEADY { self.waited.pop_front(); }
            let extra = self.waited.iter().min().copied().unwrap_or(0).saturating_sub(1);
            if self.waited.len() == STEADY && extra > 0 { p.drain(..extra); self.waited.clear(); }
            p.pop_front().unwrap_or_else(|| vec![0.0; FRAME])
        };
        let mut out = vec![0.0; FRAME];
        let mut ignored = vec![0.0; RATE / 100];
        for ((far, near), out) in played.chunks(RATE / 100).zip(frame.chunks(RATE / 100)).zip(out.chunks_mut(RATE / 100)) { // WebRTC works on 10 ms
            self.apm.process_render_f32(&[far], &mut [&mut ignored])?;
            self.apm.set_stream_delay_ms(100)?;
            self.apm.process_capture_f32(&[near], &mut [out])?;
        }
        self.since_sound = if audible(&played) { 0 } else { self.since_sound + 1 };
        self.history.push_back(played);
        if self.history.len() > 260 { self.history.pop_front(); } // longer than an utterance lasts
        Ok((if self.since_sound < TAIL { out } else { frame.clone() }, frame))
    }

    /// What was played during the last `frames` frames and just before; empty if that was silence. Traces of a loud
    /// moment get past the canceller at times, and whoever transcribes both can see that they say the same.
    fn recent(&self, frames: usize) -> Frame {
        let p: Frame = self.history.iter().rev().take(frames + 8).rev().flatten().copied().collect();
        if audible(&p) { p } else { vec![] }
    }
}

fn samples(f: &[f32]) -> Vec<u8> { f.iter().flat_map(|s| ((s.clamp(-1.0, 1.0) * 32767.0) as i16).to_le_bytes()).collect() }

#[derive(Default)]
struct Shared {
    unread: VecDeque<Utterance>,
    number: u64,
    talking: bool,
    problems: BTreeMap<Source, String>,
    opened: Vec<Source>,
    threads: usize,
    attached: usize,
}

struct Recording { id: String, sources: Vec<Source>, open: Open, stopping: AtomicBool, alone: Duration, shared: Mutex<Shared>, left: Mutex<Instant>, news: watch::Sender<()> }

impl Recording {
    fn start(l: &Listen, open: Open, alone: Duration) -> Arc<Self> {
        let sources: Vec<Source> = [(l.microphone, Source::Microphone), (l.output, Source::Output)].into_iter().filter(|s| s.0).map(|s| s.1).collect();
        let shared = Shared { number: l.have, threads: sources.len(), ..Default::default() };
        let me = Arc::new(Recording { id: l.id.clone(), sources, open, stopping: AtomicBool::new(false), alone, shared: Mutex::new(shared), left: Mutex::new(Instant::now()), news: watch::channel(()).0 });
        let played = Played::default();
        for source in me.sources.clone() {
            let (me, played) = (me.clone(), played.clone());
            thread::spawn(move || {
                me.run(source, &played);
                me.change(|s| s.threads -= 1);
            });
        }
        if l.microphone && !l.output { let me = me.clone(); thread::spawn(move || me.listen_to_output(&played)); }
        me
    }

    fn change<T>(&self, f: impl FnOnce(&mut Shared) -> T) -> T {
        let r = f(&mut self.shared.lock().unwrap());
        self.news.send_replace(());
        r
    }

    fn stopping(&self) -> bool { self.stopping.load(Ordering::Relaxed) }

    fn pause(&self) { for _ in 0..10 { if !self.stopping() { thread::sleep(Duration::from_millis(100)) } } }

    /// What the machine plays, for the canceller only. The microphone works without it.
    fn listen_to_output(&self, played: &Played) {
        while !self.stopping() {
            let Ok(mut device) = (self.open)(Source::Output) else { self.pause(); continue };
            for n in 1.. {
                if self.stopping() || n % CHECK_EVERY == 0 && device.replaced() { break }
                let Ok(frame) = device.read() else { self.pause(); break };
                put(played, frame);
            }
        }
    }

    fn run(&self, source: Source, played: &Played) {
        let mut echo = (source == Source::Microphone).then(|| Echo::new(played.clone()));
        while !self.stopping() {
            let mut cut = Segmenter::new();
            // Unplugged or busy: keep trying, so that it goes on when the device is back.
            let ended = self.record(source, played, &mut echo, &mut cut);
            if let Some(e) = &mut echo {
                for _ in 0..HOLD { // the last words are still waiting there
                    if let Ok((heard, keep)) = e.clean(vec![0.0; FRAME]) { let said = cut.push(&heard, keep); self.said(source, said, &cut, Some(e)); }
                }
            }
            let last = cut.flush();
            self.said(source, last, &cut, echo.as_ref());
            self.talking(source, false);
            if let Err(e) = ended {
                self.change(|s| s.problems.insert(source, format!("{e:#}")));
                self.pause();
            }
        }
    }

    /// Record until stopped, or until the default device is another one.
    fn record(&self, source: Source, played: &Played, echo: &mut Option<Echo>, cut: &mut Segmenter) -> Result<()> {
        let mut device = (self.open)(source)?;
        self.change(|s| { s.problems.remove(&source); if !s.opened.contains(&source) { s.opened.push(source) } });
        for n in 1.. {
            if self.shared.lock().unwrap().attached == 0 && self.left.lock().unwrap().elapsed() > self.alone { self.stopping.store(true, Ordering::Relaxed) }
            if self.stopping() || n % CHECK_EVERY == 0 && device.replaced() { break }
            let frame = device.read()?;
            let said = match echo {
                Some(e) => { let (heard, keep) = e.clean(frame)?; cut.push(&heard, keep) }
                None => { put(played, frame.clone()); cut.push(&frame.clone(), frame) }
            };
            self.said(source, said, cut, echo.as_ref());
            self.talking(source, cut.talking());
        }
        Ok(())
    }

    fn talking(&self, source: Source, now: bool) {
        if self.sources.last() == Some(&source) && self.shared.lock().unwrap().talking != now { self.change(|s| s.talking = now) }
    }

    fn said(&self, source: Source, said: Option<Frame>, cut: &Segmenter, echo: Option<&Echo>) {
        let Some(said) = said else { return };
        let played = echo.map_or(vec![], |e| e.recent(said.len() / FRAME + cut.said.len())); // cut.said: said since, after a cut
        self.change(|s| {
            s.number += 1;
            s.unread.push_back(Utterance { number: s.number, output: source == Source::Output, audio: samples(&said), played: samples(&played) });
            while s.unread.iter().map(|u| u.audio.len() + u.played.len()).sum::<usize>() > MAX_UNREAD { s.unread.pop_front(); }
        });
    }

    fn state(&self) -> State {
        let s = self.shared.lock().unwrap();
        State { running: s.threads > 0, talking: s.talking, problem: s.problems.values().cloned().collect::<Vec<_>>().join("; ") }
    }
}

fn put(played: &Played, frame: Frame) {
    let mut p = played.lock().unwrap();
    p.push_back(frame);
    if p.len() > 50 { p.pop_front(); }
}

/// The recording of this machine; a new one replaces it.
pub struct Audio { open: Open, alone: Duration, now: Mutex<Option<Arc<Recording>>> }

impl Audio {
    pub fn new() -> Arc<Self> { Arc::new(Audio { open: Arc::new(system::open), alone: ALONE, now: Default::default() }) }

    fn find_or_start(&self, l: &Listen) -> Result<Arc<Recording>> {
        ensure!(!l.id.is_empty() && l.id.len() <= 64, "a recording needs an id of up to 64 characters");
        ensure!(l.microphone || l.output, "a recording needs the microphone, the output or both");
        let mut now = self.now.lock().unwrap();
        if let Some(r) = &*now {
            if r.id == l.id { return Ok(r.clone()) }
            r.stopping.store(true, Ordering::Relaxed);
        }
        Ok(now.insert(Recording::start(l, self.open.clone(), self.alone)).clone())
    }

    /// Attach to a recording and pass on what it hears, until it has ended or the other side leaves.
    pub async fn serve(&self, mut input: impl Stream<Item = Result<RecordInput, Status>> + Unpin, to: mpsc::Sender<Result<Heard, Status>>) -> Result<()> {
        let Some(Ok(RecordInput { input: Some(Input::Listen(l)) })) = input.next().await else { bail!("the first input must be listen") };
        let r = self.find_or_start(&l)?;
        struct Here(Arc<Recording>);
        impl Drop for Here { fn drop(&mut self) { *self.0.left.lock().unwrap() = Instant::now(); self.0.shared.lock().unwrap().attached -= 1; } }
        r.shared.lock().unwrap().attached += 1;
        let r = Here(r);
        let r = &r.0;
        let mut news = r.news.subscribe();
        let opened = async { loop {
            { let s = r.shared.lock().unwrap(); if !s.problems.is_empty() || s.opened.len() == r.sources.len() || s.threads == 0 { return } }
            if news.changed().await.is_err() { return }
        } };
        let _ = tokio::time::timeout(OPEN, opened).await;
        {
            let s = r.shared.lock().unwrap();
            if s.threads > 0 && s.opened.len() < r.sources.len() {
                r.stopping.store(true, Ordering::Relaxed);
                bail!("{}", if s.problems.is_empty() { "the audio device did not open".into() } else { s.problems.values().cloned().collect::<Vec<_>>().join("; ") });
            }
        }
        let have = |n: u64| r.shared.lock().unwrap().unread.retain(|u| u.number > n);
        have(l.have);
        let (mut sent, mut told) = (l.have, None);
        loop {
            news.mark_unchanged();
            let state = r.state(); // before the utterances: when it says that all is over, they are all there
            loop {
                let Some(u) = r.shared.lock().unwrap().unread.iter().find(|u| u.number > sent).cloned() else { break };
                sent = u.number;
                to.send(Ok(Heard { heard: Some(Event::Utterance(u)) })).await?;
            }
            if told.as_ref() != Some(&state) { to.send(Ok(Heard { heard: Some(Event::Recording(state.clone())) })).await?; told = Some(state.clone()) }
            if !state.running && r.shared.lock().unwrap().unread.is_empty() { return Ok(()) }
            tokio::select! {
                n = news.changed() => n?,
                i = input.next() => match i {
                    Some(Ok(RecordInput { input: Some(i) })) => match i {
                        Input::Have(n) => have(n),
                        Input::Stop(_) => r.stopping.store(true, Ordering::Relaxed),
                        Input::Listen(_) => bail!("already listening"),
                    },
                    _ => return Ok(()),
                },
            }
        }
    }

    pub fn close(&self) { if let Some(r) = &*self.now.lock().unwrap() { r.stopping.store(true, Ordering::Relaxed) } }
}

/// WASAPI, in shared mode, which converts to our format.
#[cfg(windows)]
mod system {
    use super::*;
    use wasapi::{AudioCaptureClient, AudioClient, DeviceEnumerator, Direction, SampleType, StreamMode, WaveFormat, initialize_mta};

    struct Wasapi { direction: Direction, id: String, client: AudioClient, capture: AudioCaptureClient, bytes: VecDeque<u8>, due: Instant }

    fn default(direction: Direction) -> Result<wasapi::Device> { Ok(DeviceEnumerator::new()?.get_default_device(direction)?) }

    pub fn open(source: Source) -> Result<Box<dyn Device>> {
        initialize_mta().ok()?; // once per thread; again does no harm
        let direction = if source == Source::Microphone { Direction::Capture } else { Direction::Render };
        let device = default(direction).with_context(|| format!("no {}", if source == Source::Microphone { "microphone" } else { "output" }))?;
        let mut client = device.get_iaudioclient()?;
        let format = WaveFormat::new(32, 32, SampleType::Float, RATE, 1, None);
        // Capturing from an output device is a loopback of what it plays.
        client.initialize_client(&format, Direction::Capture, StreamMode::PollingShared { autoconvert: true, buffer_duration_hns: 10_000_000 }, None)?;
        let capture = client.get_audiocaptureclient()?;
        client.start_stream()?;
        Ok(Box::new(Wasapi { direction, id: device.get_id()?, client, capture, bytes: VecDeque::new(), due: Instant::now() + LATE }))
    }

    /// A loopback delivers nothing at all while nothing plays. After this long, that is silence.
    const LATE: Duration = Duration::from_millis(200);
    const STEP: Duration = Duration::from_millis(100);

    impl Device for Wasapi {
        fn read(&mut self) -> Result<Frame> {
            loop {
                while self.capture.get_next_packet_size()?.unwrap_or(0) > 0 { self.capture.read_from_device_to_deque(&mut self.bytes)?; }
                if self.bytes.len() >= FRAME * 4 { self.due = Instant::now() + LATE; break }
                if Instant::now() >= self.due { self.bytes.resize(FRAME * 4, 0); self.due += STEP; break }
                thread::sleep(Duration::from_millis(10));
            }
            let b: Vec<u8> = self.bytes.drain(..FRAME * 4).collect();
            Ok(b.chunks_exact(4).map(|c| f32::from_le_bytes(c.try_into().unwrap())).collect())
        }
        fn replaced(&mut self) -> bool { default(self.direction).and_then(|d| Ok(d.get_id()?)).is_ok_and(|id| id != self.id) }
    }
    impl Drop for Wasapi { fn drop(&mut self) { let _ = self.client.stop_stream(); } }
}

/// PulseAudio, or PipeWire in its place, through its own tools.
#[cfg(unix)]
mod system {
    use super::*;
    use std::{io::Read, os::fd::AsRawFd, process::{Child, ChildStdout, Command, Stdio}};

    struct Parec { source: Source, name: String, child: Child, out: ChildStdout }

    fn default(source: Source) -> Result<String> {
        let out = Command::new("pactl").arg(if source == Source::Microphone { "get-default-source" } else { "get-default-sink" }).stderr(Stdio::null()).output().context("pactl is not installed")?;
        let name = String::from_utf8_lossy(&out.stdout).trim().to_string();
        ensure!(out.status.success() && !name.is_empty(), "no {}", if source == Source::Microphone { "microphone" } else { "output" });
        Ok(if source == Source::Microphone { name } else { name + ".monitor" })
    }

    pub fn open(source: Source) -> Result<Box<dyn Device>> {
        let name = default(source)?;
        let mut child = Command::new("parec").args(["--format=s16le", "--channels=1", "--latency-msec=50", &format!("--rate={RATE}"), &format!("--device={name}")])
            .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().context("parec is not installed")?;
        let out = child.stdout.take().unwrap();
        Ok(Box::new(Parec { source, name, child, out }))
    }

    impl Device for Parec {
        fn read(&mut self) -> Result<Frame> {
            let mut b = vec![0; FRAME * 2];
            let mut got = 0;
            while got < b.len() {
                let mut fd = libc::pollfd { fd: self.out.as_raw_fd(), events: libc::POLLIN, revents: 0 };
                // SAFETY: one valid pollfd, on a descriptor that is open as long as self.
                if unsafe { libc::poll(&mut fd, 1, 1000) } == 0 { break } // no sound for a second: silence
                let n = self.out.read(&mut b[got..])?;
                ensure!(n > 0, "the device went away");
                got += n;
            }
            Ok(b.chunks_exact(2).map(|c| i16::from_le_bytes([c[0], c[1]]) as f32 / 32768.0).collect())
        }
        fn replaced(&mut self) -> bool { default(self.source).is_ok_and(|n| n != self.name) }
    }
    impl Drop for Parec { fn drop(&mut self) { let _ = self.child.kill(); let _ = self.child.wait(); } }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOUD: f32 = 0.1;
    const QUIET: f32 = 0.0005;

    /// Noise of level 1, the same for the same seed.
    fn noise(n: usize, seed: u64) -> Frame {
        let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
        let mut uniform = || { x ^= x << 13; x ^= x >> 7; x ^= x << 17; (x >> 40) as f32 / (1u64 << 24) as f32 };
        (0..n).map(|_| (0..12).map(|_| uniform()).sum::<f32>() - 6.0).collect()
    }
    fn times(f: &[f32], by: f32) -> Frame { f.iter().map(|s| s * by).collect() }
    fn round(s: f32) -> f32 { (s * 10.0).round() / 10.0 }

    /// Lengths in seconds of the utterances in (seconds, level) parts.
    fn split(parts: &[(f32, f32)]) -> Vec<f32> {
        let (mut s, mut out, mut n) = (Segmenter::new(), vec![], 0);
        for (seconds, l) in parts { for _ in 0..(seconds * 10.0).round() as usize { n += 1; let f = times(&noise(FRAME, n), *l); out.extend(s.push(&f, f.clone())); } }
        out.extend(s.flush());
        out.iter().map(|u| round(u.len() as f32 / RATE as f32)).collect()
    }

    // Levels measured at a quiet microphone: noise 0.001 to 0.002, speech from 0.004, loud syllables 0.02.
    #[test]
    fn soft_words_next_to_loud_ones_are_kept() {
        for before in [0.0, 2.0, 40.0f32] {
            assert_eq!(split(&[(before, 0.0012), (0.4, 0.02), (0.6, 0.005), (0.3, 0.0015), (0.8, 0.0045), (0.3, 0.02), (2.0, 0.0012)]), [round(2.4 + before.min(0.5) + 1.0)]);
        }
    }

    #[test]
    fn a_quiet_speaker_does_not_raise_the_bar_for_himself() {
        let mut minute = vec![(1.0, 0.0012)];
        for _ in 0..20 { minute.extend([(2.5, 0.0065), (0.4, 0.0015)]) }
        minute.push((2.0, 0.0012));
        assert!(split(&minute).iter().sum::<f32>() >= 57.9);
        assert!(split(&[(40.0, 0.0065), (2.0, 0.0012)]).iter().sum::<f32>() >= 39.9); // not even a breath, from the first moment on
    }

    #[test]
    fn short_answers_are_kept_and_steady_noise_is_not_speech() {
        assert_eq!(split(&[(5.0, 0.0012), (0.3, 0.006), (2.0, 0.0012)]).len(), 1);
        assert!(split(&[(60.0, 0.0012)]).is_empty());
        assert!(split(&[(300.0, 0.02)]).iter().sum::<f32>() < 70.0); // a fan: taken for speech only until it is known
    }

    #[test]
    fn long_speech_is_cut_at_a_soft_moment_and_loses_nothing() {
        // 0.5 before and 18.6 | the soft moment, the rest, 1.0 of silence
        assert_eq!(split(&[(1.0, QUIET), (18.6, LOUD), (0.1, 0.02), (10.0, LOUD), (2.0, QUIET)]), [19.1, 11.1]);
    }

    /// Noise shaped like syllables.
    fn speech(seconds: usize, seed: u64) -> Frame {
        let on = noise(seconds * 5 + 1, seed + 100);
        noise(seconds * RATE, seed).iter().enumerate().map(|(i, s)| if on[i / 3200] > -0.25 { *s } else { 0.0 }).collect()
    }
    fn in_the_room(video: &[f32]) -> Frame {
        noise(video.len(), 9).iter().enumerate().map(|(i, n)| n * 0.0003 + if i >= 800 { video[i - 800] * 0.05 } else { 0.0 }).collect()
    }
    /// (cleaned, original), as long as mic. `deliver` says which played frames have arrived before a microphone frame.
    fn cancel(video: &[f32], mic: &[f32], mut deliver: impl FnMut(usize, Frame) -> Vec<Frame>) -> (Frame, Frame) {
        let played = Played::default();
        let mut e = Echo::new(played.clone());
        let mut out = vec![];
        for (i, (v, m)) in video.chunks(FRAME).zip(mic.chunks(FRAME)).enumerate() {
            for f in deliver(i, v.to_vec()) { put(&played, f) }
            out.push(e.clean(m.to_vec()).unwrap());
        }
        for _ in 0..HOLD { out.push(e.clean(vec![0.0; FRAME]).unwrap()) }
        let (a, b): (Vec<Frame>, Vec<Frame>) = out.into_iter().skip(HOLD).unzip();
        (a.concat(), b.concat())
    }
    fn between(f: &[f32], a: usize, b: usize) -> f32 { level(&f[a * RATE..b * RATE]) }

    #[test]
    fn the_echo_is_removed_and_the_voice_is_kept() {
        let mut video = times(&speech(24, 3), 0.04);
        let mut voice = times(&speech(24, 4), 0.0075);
        voice[..16 * RATE].fill(0.0);
        voice[18 * RATE..].fill(0.0);
        let mic: Frame = in_the_room(&video).iter().zip(&voice).map(|(a, b)| a + b).collect();
        let (cleaned, original) = cancel(&video, &mic, |_, f| vec![f]);
        assert_eq!(original, mic);
        assert!(between(&cleaned, 10, 16) < between(&mic, 10, 16) / 3.0, "{} of {}", between(&cleaned, 10, 16), between(&mic, 10, 16));
        assert!(between(&cleaned, 16, 18) > between(&voice, 16, 18) / 2.0, "{} of {}", between(&cleaned, 16, 18), between(&voice, 16, 18));
        // Nothing plays any more: the microphone passes untouched.
        video[14 * RATE..].fill(0.0);
        let (cleaned, original) = cancel(&video, &voice, |_, f| vec![f]);
        assert_eq!(cleaned[16 * RATE..], original[16 * RATE..]);
    }

    /// Each pause of a video can add a silent frame, and everything played after it arrives later.
    #[test]
    fn the_echo_stays_away_after_the_output_slipped() {
        for slips in [1, 2, 6] {
            let video = times(&speech(40, 5), 0.04);
            let mic = in_the_room(&video);
            let mut late = VecDeque::new();
            let (cleaned, _) = cancel(&video, &mic, |i, f| {
                late.push_back(f);
                if (100..100 + 20 * slips).contains(&i) && i % 20 == 0 { late.push_front(vec![0.0; FRAME]) }
                // A late stream comes in faster until it has caught up, as from a device's own buffer.
                let n = late.len().min(2);
                late.drain(..n).collect()
            });
            assert!(between(&cleaned, 28, 40) < between(&mic, 28, 40) / 3.0, "{slips}: {} of {}", between(&cleaned, 28, 40), between(&mic, 28, 40));
        }
    }

    /// Plays (seconds, level) parts ten times faster than real time, then silence.
    struct Fake { left: Arc<Mutex<VecDeque<f32>>>, seed: u64, replaced: Arc<AtomicBool> }
    impl Device for Fake {
        fn read(&mut self) -> Result<Frame> {
            thread::sleep(Duration::from_millis(10));
            Ok(times(&noise(FRAME, self.seed), self.left.lock().unwrap().pop_front().unwrap_or(QUIET)))
        }
        fn replaced(&mut self) -> bool { self.replaced.load(Ordering::Relaxed) }
    }
    fn parts(p: &[(f32, f32)]) -> Arc<Mutex<VecDeque<f32>>> { Arc::new(Mutex::new(p.iter().flat_map(|(s, l)| vec![*l; (s * 10.0) as usize]).collect())) }
    fn audio(open: impl Fn(Source) -> Result<Box<dyn Device>> + Send + Sync + 'static) -> Arc<Audio> { Arc::new(Audio { open: Arc::new(open), alone: Duration::from_millis(500), now: Default::default() }) }
    fn fakes(mic: &[(f32, f32)], output: &[(f32, f32)]) -> Arc<Audio> {
        let (mic, output) = (parts(mic), parts(output));
        audio(move |s| Ok(Box::new(Fake { left: if s == Source::Microphone { mic.clone() } else { output.clone() }, seed: s as u64 + 1, replaced: Default::default() })))
    }

    struct Ui { to: mpsc::Sender<Result<RecordInput, Status>>, from: mpsc::Receiver<Result<Heard, Status>> }
    impl Ui {
        async fn listen(a: &Arc<Audio>, output: bool, have: u64) -> Ui {
            let ((to, input), (tx, from)) = (mpsc::channel(8), mpsc::channel(8));
            let a = a.clone();
            tokio::spawn(async move { if let Err(e) = a.serve(tokio_stream::wrappers::ReceiverStream::new(input), tx.clone()).await { let _ = tx.send(Err(Status::unknown(format!("{e:#}")))).await; } });
            let ui = Ui { to, from };
            ui.say(Input::Listen(Listen { id: "r".into(), microphone: true, output, have })).await;
            ui
        }
        async fn say(&self, i: Input) { self.to.send(Ok(RecordInput { input: Some(i) })).await.unwrap() }
        async fn next(&mut self) -> Option<Event> { tokio::time::timeout(Duration::from_secs(20), self.from.recv()).await.unwrap().map(|h| h.unwrap().heard.unwrap()) }
        async fn utterance(&mut self) -> Utterance { loop { if let Event::Utterance(u) = self.next().await.expect("an utterance") { return u } } }
        async fn until(&mut self, f: impl Fn(&State) -> bool) { loop { if let Event::Recording(s) = self.next().await.expect("a state") && f(&s) { return } } }
    }
    fn seconds(u: &Utterance) -> f32 { round(u.audio.len() as f32 / 2.0 / RATE as f32) }

    #[tokio::test]
    async fn utterances_stay_until_confirmed_and_stopping_gives_the_last_one() {
        let a = fakes(&[(1.0, QUIET), (1.5, LOUD), (1.5, QUIET), (15.0, LOUD)], &[]);
        let mut ui = Ui::listen(&a, false, 0).await;
        let first = ui.utterance().await;
        // 0.5 before, the speech, 1.0 of silence, and perhaps what the canceller smears.
        assert!((first.number, first.output) == (1, false) && (3.0..3.3).contains(&seconds(&first)), "{}", seconds(&first));
        drop(ui); // the connection broke before it was confirmed
        let mut ui = Ui::listen(&a, false, 0).await;
        assert_eq!(ui.utterance().await, first);
        ui.say(Input::Have(1)).await;
        ui.until(|s| s.talking).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        ui.say(Input::Stop(crate::pb::Empty {})).await;
        assert_eq!(ui.utterance().await.number, 2);
        ui.until(|s| !s.running).await;
        ui.say(Input::Have(2)).await;
        assert_eq!(ui.next().await, None);
    }

    #[tokio::test]
    async fn the_output_is_recorded_beside_the_microphone_and_goes_along_with_it() {
        let a = fakes(&[(2.0, QUIET), (1.0, LOUD), (5.0, QUIET)], &[(60.0, LOUD / 2.0)]);
        let mut ui = Ui::listen(&a, false, 0).await;
        let u = ui.utterance().await;
        assert!((u.played.len() as f32 / 2.0 / RATE as f32 - seconds(&u) - 0.8).abs() < 0.25);
        drop(ui);
        let a = fakes(&[], &[(1.0, QUIET), (3.0, LOUD)]);
        let mut ui = Ui::listen(&a, true, 7).await;
        ui.until(|s| s.talking).await;
        let u = ui.utterance().await;
        assert!(u.output && u.number == 8 && u.played.is_empty());
    }

    #[tokio::test]
    async fn a_recording_nobody_listens_to_ends() {
        let a = fakes(&[], &[]);
        let mut ui = Ui::listen(&a, false, 0).await;
        tokio::time::sleep(Duration::from_millis(800)).await;
        assert!(a.now.lock().unwrap().as_ref().unwrap().state().running); // somebody does
        ui.until(|s| s.running).await;
        drop(ui);
        tokio::time::sleep(Duration::from_millis(900)).await;
        assert!(!a.now.lock().unwrap().as_ref().unwrap().state().running);
    }

    #[tokio::test]
    async fn a_missing_microphone_is_an_error_and_a_missing_output_is_not() {
        let mut ui = Ui::listen(&audio(|_| bail!("no microphone")), false, 0).await;
        assert!(ui.from.recv().await.unwrap().unwrap_err().message().contains("no microphone"));
        let mic = parts(&[(0.5, QUIET), (1.0, LOUD)]);
        let a = audio(move |s| if s == Source::Output { bail!("no output") } else { Ok(Box::new(Fake { left: mic.clone(), seed: 1, replaced: Default::default() })) });
        assert_eq!(Ui::listen(&a, false, 0).await.utterance().await.number, 1);
    }

    /// The machine for the tests has no sound device, a person's machine has some: neither may hang or panic.
    #[cfg(windows)]
    #[test]
    fn the_devices_of_this_machine_open_or_say_why_not() {
        for source in [Source::Microphone, Source::Output] {
            match system::open(source) {
                Ok(d) => println!("{source:?} opens, replaced: {}", { let mut d = d; d.replaced() }),
                Err(e) => println!("{source:?}: {e:#}"),
            }
        }
    }

    #[tokio::test]
    async fn the_recording_follows_the_default_device() {
        let (replaced, headset) = (Arc::new(AtomicBool::new(false)), parts(&[(1.0, LOUD)]));
        let now = replaced.clone();
        let a = audio(move |s| if s == Source::Output { bail!("no output") } else { Ok(Box::new(if now.load(Ordering::Relaxed) { Fake { left: headset.clone(), seed: 1, replaced: Default::default() } } else { Fake { left: parts(&[]), seed: 1, replaced: now.clone() } })) });
        let mut ui = Ui::listen(&a, false, 0).await;
        ui.until(|s| s.running).await;
        replaced.store(true, Ordering::Relaxed);
        assert_eq!(ui.utterance().await.number, 1);
    }
}
