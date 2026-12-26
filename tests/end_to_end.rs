//! Sender and receiver talking over real UDP sockets, with a generated tone instead of a sound
//! card on one side and a timer instead of a loudspeaker on the other.

use anyhow::Result;
use audio_sender::audio::capture::{Capture, CaptureBackend, CaptureSource};
use audio_sender::audio::codec::OpusEncoder;
use audio_sender::audio::input::{InputBackend, InputInfo, MicWriter, OpenInput};
use audio_sender::audio::output::{OpenOutput, OutputBackend, OutputInfo};
use audio_sender::audio::player::{DeviceChoice, Fallback, Player};
use audio_sender::audio::playout::{playout, PlayoutShared, RingWriter};
use audio_sender::audio::types::FrameDuration;
use audio_sender::microphone::{Microphone, Peer};
use audio_sender::network::link::LinkState;
use audio_sender::network::protocol::*;
use audio_sender::network::session::MAX_SESSIONS;
use audio_sender::receiver::{MicrophoneState, Receiver, ReceiverSettings, ReceiverStatus, Source};
use audio_sender::sender::{Sender, SenderOptions, SenderSettings};
use audio_sender::time::now_us;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

// ---- Fake devices ---------------------------------------------------------------------------

/// Delivers 10 ms of a 440 Hz tone every 10 ms, like Windows does.
#[derive(Default)]
struct Tone {
    opened: AtomicU32,
    open_now: Arc<AtomicU32>,
    fail_once: Arc<AtomicBool>,
}

struct ToneSource {
    next: Instant,
    frame: u64,
    open_now: Arc<AtomicU32>,
    fail_once: Arc<AtomicBool>,
}

impl CaptureBackend for Tone {
    fn devices(&self) -> Result<Vec<String>> {
        Ok(vec!["Tone".into()])
    }
    fn open(&self, _device: Option<&str>) -> Result<Box<dyn CaptureSource>> {
        self.opened.fetch_add(1, SeqCst);
        self.open_now.fetch_add(1, SeqCst);
        Ok(Box::new(ToneSource {
            next: Instant::now(),
            frame: 0,
            open_now: self.open_now.clone(),
            fail_once: self.fail_once.clone(),
        }))
    }
}

impl CaptureSource for ToneSource {
    fn read(&mut self, _timeout: Duration, sink: &mut dyn FnMut(&[f32], u64)) -> Result<Capture> {
        if self.fail_once.swap(false, SeqCst) {
            anyhow::bail!("device unplugged");
        }
        self.next += Duration::from_millis(10);
        thread::sleep(self.next.saturating_duration_since(Instant::now()));
        let block: Vec<f32> = (self.frame..self.frame + 480)
            .flat_map(|n| {
                let s = (n as f64 * 440.0 * std::f64::consts::TAU / 48_000.0).sin() as f32 * 0.5;
                [s, s]
            })
            .collect();
        self.frame += 480;
        sink(&block, now_us());
        Ok(Capture::Audio)
    }
}

impl Drop for ToneSource {
    fn drop(&mut self) {
        self.open_now.fetch_sub(1, SeqCst);
    }
}

/// Runs the playout callback every 5 ms on a thread and remembers what came out.
#[derive(Default)]
struct Speaker {
    names: Mutex<Vec<Option<String>>>,
    /// Loudest sample of the last callback, of each output opened so far. An output that
    /// failed or froze keeps its last value, so sound from a replacement is told apart.
    peaks: Arc<Mutex<Vec<f32>>>,
    /// Makes the running device report an error.
    break_it: Arc<AtomicBool>,
    /// Makes the running device stop calling back without an error.
    freeze_it: Arc<AtomicBool>,
    /// Further devices it claims to have.
    more_devices: Vec<String>,
}

struct Running(Arc<AtomicBool>);

impl Drop for Running {
    fn drop(&mut self) {
        self.0.store(true, SeqCst);
    }
}

impl OutputBackend for Speaker {
    fn devices(&self) -> Result<Vec<String>> {
        Ok([vec!["Speaker".into()], self.more_devices.clone()].concat())
    }
    fn open(
        &self,
        device: Option<&str>,
        _buffer_frames: Option<u32>,
        shared: Arc<PlayoutShared>,
    ) -> Result<(RingWriter, OpenOutput)> {
        self.names.lock().unwrap().push(device.map(str::to_owned));
        let (writer, mut out) = playout(shared, 48_000);
        let stop = Arc::new(AtomicBool::new(false));
        let failure = Arc::new(Mutex::new(None));
        let (stopped, failed) = (stop.clone(), failure.clone());
        let (peaks, break_it, freeze_it) =
            (self.peaks.clone(), self.break_it.clone(), self.freeze_it.clone());
        let generation = {
            let mut peaks = peaks.lock().unwrap();
            peaks.push(0.0);
            peaks.len() - 1
        };
        thread::spawn(move || {
            let mut next = Instant::now();
            let mut buf = [0f32; 480];
            while !stopped.load(SeqCst) {
                next += Duration::from_millis(5);
                thread::sleep(next.saturating_duration_since(Instant::now()));
                if break_it.swap(false, SeqCst) {
                    *failed.lock().unwrap() = Some("headphones disconnected".to_owned());
                    return;
                }
                if freeze_it.swap(false, SeqCst) {
                    return;
                }
                out.render(&mut buf, 2, now_us(), 7_000);
                let loudest = buf.iter().fold(0f32, |a, b| a.max(b.abs()));
                peaks.lock().unwrap()[generation] = loudest;
            }
        });
        let info = OutputInfo { device: "Speaker".into(), sample_rate: 48_000, channels: 2 };
        Ok((writer, OpenOutput::new(info, Box::new(Running(stop)), failure)))
    }
}

impl Speaker {
    /// Loudest sample of the newest output's last callback.
    fn peak(&self) -> f32 {
        self.peaks.lock().unwrap().last().copied().unwrap_or(0.0)
    }

    fn is_playing(&self) -> bool {
        self.peak() > 0.4
    }

    /// How many outputs were opened.
    fn opened(&self) -> usize {
        self.peaks.lock().unwrap().len()
    }

    /// Whether the `n`th output opened, counting from 1, is the newest and plays. Looked at in
    /// one go, so that the sound of an output opened in between does not count for it.
    fn plays_through(&self, n: usize) -> bool {
        let peaks = self.peaks.lock().unwrap();
        peaks.len() == n && peaks.last().is_some_and(|peak| *peak > 0.4)
    }
}

// ---- Helpers --------------------------------------------------------------------------------

fn wait_for(what: &str, mut condition: impl FnMut() -> bool) {
    let start = Instant::now();
    while !condition() {
        assert!(start.elapsed() < Duration::from_secs(15), "timed out waiting for: {what}");
        thread::sleep(Duration::from_millis(5));
    }
}

fn sender_settings() -> SenderSettings {
    SenderSettings {
        device: None,
        codec: Codec::Opus,
        frame: FrameDuration::Ms5,
        bitrate_bps: 192_000,
        gain: 1.0,
        play_microphone: true,
        microphone_output: None,
    }
}

fn start_sender_at(bind: SocketAddr, backend: &Arc<Tone>) -> Result<Sender> {
    let options = SenderOptions { name: "test".into(), bind, announce: false };
    Sender::start(options, sender_settings(), backend.clone())
}

fn start_sender(backend: &Arc<Tone>) -> Sender {
    start_sender_at("127.0.0.1:0".parse().unwrap(), backend).unwrap()
}

fn receiver_settings() -> ReceiverSettings {
    // Shared CI machines schedule threads far less evenly than a desktop does.
    ReceiverSettings {
        codec: None,
        output_device: None,
        device_buffer_frames: None,
        safety_ms: 10.0,
        max_ms: 100.0,
        volume: 1.0,
        microphone: false,
        microphone_device: None,
    }
}

fn start_receiver(sender: SocketAddr, speaker: &Arc<Speaker>) -> Receiver {
    Receiver::start(Source::Address(sender.to_string()), receiver_settings(), speaker.clone())
        .unwrap()
}

fn connected(s: &ReceiverStatus) -> bool {
    s.state == LinkState::Connected
}

// ---- Streaming ------------------------------------------------------------------------------

#[test]
fn tone_arrives_with_measured_latency() {
    let (tone, speaker) = (Arc::new(Tone::default()), Arc::new(Speaker::default()));
    let sender = start_sender(&tone);
    let receiver = start_receiver(sender.local_addr(), &speaker);
    wait_for("sound", || speaker.is_playing());
    wait_for("a latency reading", || receiver.status().playout.software_latency_ms.is_some());
    thread::sleep(Duration::from_millis(500));

    let s = receiver.status();
    let latency = s.playout.software_latency_ms.unwrap();
    assert!((1.0..110.0).contains(&latency), "{latency}");
    assert_eq!(s.playout.device_latency_ms, 7.0, "reported separately");
    assert!(s.rtt_ms.unwrap() < 50.0);
    assert_eq!(s.output.unwrap().device, "Speaker");
    assert_eq!(s.codec, Some(Codec::Opus));
    assert!(s.packets > 0 && s.bytes > 0);
    let sent = sender.status();
    assert_eq!(sent.receivers, 1);
    assert!(sent.packets > 0 && sent.bytes > 0);
}

#[test]
fn receiver_can_ask_for_uncompressed_audio_and_change_its_mind() {
    let (tone, speaker) = (Arc::new(Tone::default()), Arc::new(Speaker::default()));
    let sender = start_sender(&tone);
    let receiver = start_receiver(sender.local_addr(), &speaker);
    wait_for("opus", || receiver.status().codec == Some(Codec::Opus) && speaker.is_playing());
    receiver.update(ReceiverSettings { codec: Some(Codec::Pcm16), ..receiver_settings() });
    wait_for("pcm", || receiver.status().codec == Some(Codec::Pcm16) && speaker.is_playing());
    assert_eq!(sender.status().receivers, 1);
}

#[test]
fn volume_works_while_playing() {
    let (tone, speaker) = (Arc::new(Tone::default()), Arc::new(Speaker::default()));
    let sender = start_sender(&tone);
    let receiver = start_receiver(sender.local_addr(), &speaker);
    wait_for("sound", || speaker.is_playing());
    receiver.update(ReceiverSettings { volume: 0.0, ..receiver_settings() });
    wait_for("silence", || speaker.peak() < 0.001);
    assert!(connected(&receiver.status()));
}

// ---- Idle cost and stale connections --------------------------------------------------------

#[test]
fn nothing_is_captured_until_someone_listens_and_again_after_they_leave() {
    let (tone, speaker) = (Arc::new(Tone::default()), Arc::new(Speaker::default()));
    let sender = start_sender(&tone);
    thread::sleep(Duration::from_millis(300));
    assert_eq!(tone.opened.load(SeqCst), 0);
    let receiver = start_receiver(sender.local_addr(), &speaker);
    wait_for("sound", || speaker.is_playing());
    drop(receiver); // says goodbye
    wait_for("receiver removed", || sender.status().receivers == 0);
    wait_for("capture closed", || tone.open_now.load(SeqCst) == 0);
}

#[test]
fn restarting_the_receiver_never_duplicates_the_stream() {
    let tone = Arc::new(Tone::default());
    let sender = start_sender(&tone);
    for _ in 0..3 {
        let speaker = Arc::new(Speaker::default());
        let _receiver = start_receiver(sender.local_addr(), &speaker);
        wait_for("sound", || speaker.is_playing());
        assert_eq!(sender.status().receivers, 1);
    }
}

// ---- Recovery -------------------------------------------------------------------------------

#[test]
fn sound_returns_after_the_sender_restarts() {
    let (tone, speaker) = (Arc::new(Tone::default()), Arc::new(Speaker::default()));
    let sender = start_sender(&tone);
    let addr = sender.local_addr();
    let receiver = start_receiver(addr, &speaker);
    wait_for("sound", || speaker.is_playing());
    drop(sender);
    wait_for("loss noticed", || receiver.status().state == LinkState::Reconnecting);
    assert!(!speaker.is_playing());
    let back = Instant::now();
    let sender = start_sender_at(addr, &tone).unwrap();
    wait_for("sound again", || speaker.is_playing());
    assert!(back.elapsed() < Duration::from_secs(3), "took {:?}", back.elapsed());
    assert_eq!(sender.status().receivers, 1);
}

#[test]
fn capture_device_failure_is_recovered() {
    let (tone, speaker) = (Arc::new(Tone::default()), Arc::new(Speaker::default()));
    let sender = start_sender(&tone);
    let _receiver = start_receiver(sender.local_addr(), &speaker);
    wait_for("sound", || speaker.is_playing());
    tone.fail_once.store(true, SeqCst);
    wait_for("capture reopened", || tone.opened.load(SeqCst) == 2);
    wait_for("error cleared", || sender.status().error.is_none() && speaker.is_playing());
}

#[test]
fn output_device_failure_is_recovered() {
    let (tone, speaker) = (Arc::new(Tone::default()), Arc::new(Speaker::default()));
    let sender = start_sender(&tone);
    let _receiver = start_receiver(sender.local_addr(), &speaker);
    wait_for("sound", || speaker.is_playing());
    speaker.break_it.store(true, SeqCst);
    wait_for("output reopened", || speaker.plays_through(2));
}

/// After sleep some drivers simply stop asking for audio.
#[test]
fn silently_stalled_output_is_restarted() {
    let (tone, speaker) = (Arc::new(Tone::default()), Arc::new(Speaker::default()));
    let sender = start_sender(&tone);
    let _receiver = start_receiver(sender.local_addr(), &speaker);
    wait_for("sound", || speaker.is_playing());
    speaker.freeze_it.store(true, SeqCst);
    wait_for("output reopened", || speaker.plays_through(2));
}

#[test]
fn choosing_another_output_device_reopens_the_stream() {
    let (tone, speaker) = (Arc::new(Tone::default()), Arc::new(Speaker::default()));
    let sender = start_sender(&tone);
    let receiver = start_receiver(sender.local_addr(), &speaker);
    wait_for("sound", || speaker.is_playing());
    let settings =
        ReceiverSettings { output_device: Some("Headphones".into()), ..receiver_settings() };
    receiver.update(settings);
    wait_for("reopened", || speaker.plays_through(2));
    assert_eq!(*speaker.names.lock().unwrap(), [None, Some("Headphones".into())]);
}

#[test]
fn second_sender_on_the_same_port_is_refused_with_a_clear_error() {
    let tone = Arc::new(Tone::default());
    let first = start_sender(&tone);
    let error = start_sender_at(first.local_addr(), &tone).err().unwrap().to_string();
    assert!(error.contains("in use"), "{error}");
}

// ---- Version 0.1.0 --------------------------------------------------------------------------

#[test]
fn old_receiver_gets_packets_it_understands() {
    let tone = Arc::new(Tone::default());
    let sender = start_sender(&tone);
    let old = UdpSocket::bind("127.0.0.1:0").unwrap();
    old.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    old.send_to(&[0x01], sender.local_addr()).unwrap();
    let mut decoder = audio_sender::audio::codec::OpusDecoder::new().unwrap();
    let (mut buf, mut pcm, mut last) = ([0u8; 2048], [0f32; 960], None);
    for _ in 0..20 {
        let n = old.recv(&mut buf).unwrap();
        // 0.1.0: u32 sequence, u64 timestamp, u16 length, payload
        let sequence = u32::from_le_bytes(buf[..4].try_into().unwrap());
        let len = u16::from_le_bytes(buf[12..14].try_into().unwrap()) as usize;
        assert_eq!(len, n - 14);
        assert!(last.is_none_or(|l| sequence == l + 1));
        last = Some(sequence);
        assert_eq!(decoder.decode(&buf[14..n], &mut pcm).unwrap(), 240);
    }
}

#[test]
fn old_sender_is_played() {
    let old = UdpSocket::bind("127.0.0.1:0").unwrap();
    old.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let speaker = Arc::new(Speaker::default());
    let receiver = start_receiver(old.local_addr().unwrap(), &speaker);
    let mut buf = [0u8; 2048];
    let client = loop {
        let (n, from) = old.recv_from(&mut buf).unwrap();
        if buf[..n] == [0x01] {
            break from;
        }
    };
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = stop.clone();
    let stream = thread::spawn(move || {
        let mut encoder = OpusEncoder::new(160_000).unwrap();
        let (mut packet, mut datagram) = ([0u8; 1200], [0u8; 1400]);
        let mut next = Instant::now();
        for sequence in 0u32.. {
            if stopped.load(SeqCst) {
                return;
            }
            let pcm: Vec<f32> = (sequence as u64 * 480..(sequence as u64 + 1) * 480)
                .flat_map(|n| {
                    let s = (n as f64 * 440.0 * std::f64::consts::TAU / 48_000.0).sin();
                    [s as f32 * 0.5; 2]
                })
                .collect();
            let n = encoder.encode(&pcm, &mut packet).unwrap();
            let n = encode_legacy_audio(&mut datagram, sequence, 0, &packet[..n]);
            let _ = old.send_to(&datagram[..n], client);
            next += Duration::from_millis(10);
            thread::sleep(next.saturating_duration_since(Instant::now()));
        }
    });
    wait_for("sound", || speaker.is_playing());
    // The status is a snapshot, renewed every 100 ms; the sound can start sooner.
    wait_for("the old sender shown", || {
        let s = receiver.status();
        connected(&s) && s.legacy
    });
    let s = receiver.status();
    assert_eq!(s.playout.software_latency_ms, None, "0.1.0 sends nothing to measure with");
    stop.store(true, SeqCst);
    stream.join().unwrap();
}

// ---- Is the displayed latency true? -----------------------------------------------------------

/// Punctual like real sound hardware. Timers are too imprecise for this test on some systems.
fn wait_until(time: Instant) {
    while Instant::now() < time {
        thread::yield_now();
    }
}

/// Silence with a click every half second, handed over at recorded moments.
struct Clicks(Arc<Mutex<Vec<u64>>>);

struct ClickSource {
    next: Instant,
    blocks: u64,
    sent: Arc<Mutex<Vec<u64>>>,
}

impl CaptureBackend for Clicks {
    fn devices(&self) -> Result<Vec<String>> {
        Ok(vec![])
    }
    fn open(&self, _device: Option<&str>) -> Result<Box<dyn CaptureSource>> {
        Ok(Box::new(ClickSource { next: Instant::now(), blocks: 0, sent: self.0.clone() }))
    }
}

impl CaptureSource for ClickSource {
    fn read(&mut self, _timeout: Duration, sink: &mut dyn FnMut(&[f32], u64)) -> Result<Capture> {
        self.next += Duration::from_millis(10);
        wait_until(self.next);
        let mut block = [0f32; 960];
        self.blocks += 1;
        let now = now_us();
        if self.blocks % 50 == 0 {
            // 16 loud samples at the very start of the block.
            block[..32].fill(0.8);
            self.sent.lock().unwrap().push(now);
        }
        sink(&block, now);
        Ok(Capture::Audio)
    }
}

/// Notes when a click reaches the output (callback time plus position within the callback) and
/// the latency in milliseconds displayed at that moment.
struct ClickDetector(Arc<Mutex<Vec<(u64, f32)>>>);

impl OutputBackend for ClickDetector {
    fn devices(&self) -> Result<Vec<String>> {
        Ok(vec![])
    }
    fn open(
        &self,
        _device: Option<&str>,
        _buffer_frames: Option<u32>,
        shared: Arc<PlayoutShared>,
    ) -> Result<(RingWriter, OpenOutput)> {
        let (writer, mut out) = playout(shared.clone(), 48_000);
        let stop = Arc::new(AtomicBool::new(false));
        let (stopped, heard) = (stop.clone(), self.0.clone());
        thread::spawn(move || {
            let mut next = Instant::now();
            let mut buf = [0f32; 480];
            let mut last = 0;
            while !stopped.load(SeqCst) {
                next += Duration::from_millis(5);
                wait_until(next);
                let now = now_us();
                out.render(&mut buf, 2, now, 0);
                if let Some(i) = buf.iter().position(|s| *s > 0.3) {
                    let at = now + (i / 2) as u64 * 1_000_000 / 48_000;
                    if at > last + 100_000 {
                        if let Some(shown) = shared.stats().software_latency_ms {
                            heard.lock().unwrap().push((at, shown));
                        }
                        last = at;
                    }
                }
            }
        });
        let info = OutputInfo { device: "Detector".into(), sample_rate: 48_000, channels: 2 };
        Ok((writer, OpenOutput::new(info, Box::new(Running(stop)), Arc::default())))
    }
}

/// Median time from handing over a click to hearing it, and by how much the display was off.
/// Each click is compared with the reading at that moment, as latency changes when the computer
/// running the test stalls. Also returns how much those differences scatter.
fn measure_clicks(codec: Codec) -> (f32, f32, f32) {
    let (sent, heard) = (Arc::new(Mutex::new(vec![])), Arc::new(Mutex::new(vec![])));
    let options =
        SenderOptions { name: "t".into(), bind: "127.0.0.1:0".parse().unwrap(), announce: false };
    let sender = Sender::start(options, sender_settings(), Arc::new(Clicks(sent.clone()))).unwrap();
    let _receiver = Receiver::start(
        Source::Address(sender.local_addr().to_string()),
        ReceiverSettings { codec: Some(codec), ..receiver_settings() },
        Arc::new(ClickDetector(heard.clone())),
    )
    .unwrap();
    thread::sleep(Duration::from_secs(6));
    let sent = sent.lock().unwrap();
    let (mut actual, mut errors) = (vec![], vec![]);
    for (at, shown) in heard.lock().unwrap().iter() {
        if let Some(sent) = sent.iter().rev().find(|s| *s < at) {
            let took = (at - sent) as f32 / 1000.0;
            actual.push(took);
            errors.push(shown - took);
        }
    }
    assert!(actual.len() >= 6, "only {} clicks heard", actual.len());
    let median = |v: &mut Vec<f32>| {
        v.sort_by(f32::total_cmp);
        v[v.len() / 2]
    };
    let error = median(&mut errors);
    let mut scatter = errors.iter().map(|e| (e - error).abs()).collect();
    (median(&mut actual), error, median(&mut scatter))
}

#[test]
fn reported_latency_matches_an_independent_measurement() {
    for codec in [Codec::Pcm16, Codec::Opus] {
        let (actual, error, scatter) = measure_clicks(codec);
        let result =
            format!("clicks took {actual:.1} ms, display off by {error:.1} ± {scatter:.1} ms");
        println!("{codec:?}: {result}");
        // Nearly no scatter on a desktop, so this is strict there.
        assert!(error.abs() < 1.5 + scatter, "{codec:?}: {result}");
    }
}

// ---- Bad networks -----------------------------------------------------------------------------

/// Forwards UDP between one receiver and the sender, badly.
struct BadNetwork {
    addr: SocketAddr,
    /// Nothing passes while set, as if a computer slept or a cable was pulled.
    cut: Arc<AtomicBool>,
}

impl BadNetwork {
    fn new(sender: SocketAddr) -> Self {
        let inside = UdpSocket::bind("127.0.0.1:0").unwrap();
        let outside = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
        let addr = outside.local_addr().unwrap();
        let inside = Arc::new(inside);
        let cut = Arc::new(AtomicBool::new(false));
        let receiver: Arc<Mutex<Option<SocketAddr>>> = Arc::default();

        let (from, to, who, broken) =
            (outside.clone(), inside.clone(), receiver.clone(), cut.clone());
        thread::spawn(move || {
            let mut buf = [0u8; 2048];
            loop {
                let Ok((n, addr)) = from.recv_from(&mut buf) else { continue };
                *who.lock().unwrap() = Some(addr);
                if !broken.load(SeqCst) {
                    let _ = to.send_to(&buf[..n], sender);
                }
            }
        });
        let broken = cut.clone();
        thread::spawn(move || {
            let mut buf = [0u8; 2048];
            let mut random = 1u32;
            let mut waiting: Vec<(Instant, Vec<u8>)> = vec![];
            inside.set_read_timeout(Some(Duration::from_millis(1))).unwrap();
            loop {
                if let Ok(n) = inside.recv(&mut buf) {
                    // xorshift
                    random ^= random << 13;
                    random ^= random >> 17;
                    random ^= random << 5;
                    let (fate, jitter) = (random % 100, random / 100 % 8000);
                    let due = Instant::now() + Duration::from_micros(jitter as u64);
                    if !broken.load(SeqCst) && fate >= 2 {
                        waiting.push((due, buf[..n].to_vec()));
                        if fate < 5 {
                            waiting.push((due + Duration::from_millis(3), buf[..n].to_vec()));
                        }
                    }
                }
                let Some(to) = *receiver.lock().unwrap() else { continue };
                waiting.retain(|(due, packet)| {
                    let keep = *due > Instant::now();
                    if !keep {
                        let _ = outside.send_to(packet, to);
                    }
                    keep
                });
            }
        });
        Self { addr, cut }
    }
}

/// Sleeps for `time` and counts how often this computer woke us more than 20 ms late. No buffer
/// of a sensible size hides that, so tests must not blame the program for it. The devices above
/// run on timers, which are typically 10 ms and often 40 ms late on GitHub's macOS machines.
fn sleep_counting_stalls(time: Duration) -> u32 {
    let (end, mut stalls) = (Instant::now() + time, 0);
    while Instant::now() < end {
        let next = Instant::now() + Duration::from_millis(5);
        thread::sleep(Duration::from_millis(5));
        stalls += (next.elapsed() > Duration::from_millis(20)) as u32;
    }
    stalls
}

#[test]
fn loss_duplicates_and_reordering_are_absorbed() {
    let (tone, speaker) = (Arc::new(Tone::default()), Arc::new(Speaker::default()));
    let sender = start_sender(&tone);
    let network = BadNetwork::new(sender.local_addr());
    let receiver = start_receiver(network.addr, &speaker);
    wait_for("sound", || speaker.is_playing());
    thread::sleep(Duration::from_secs(5)); // learns how bad the network is
    let before = receiver.status();
    let stalls = sleep_counting_stalls(Duration::from_secs(8));
    let after = receiver.status();
    // Gaps longer than the largest buffer count as outages.
    let interruptions = (after.playout.underruns + after.playout.outages)
        - (before.playout.underruns + before.playout.outages);
    let (p, q) = (&before.playout, &after.playout);
    let details = format!(
        "{interruptions} interruptions ({} underruns, {} outages), {stalls} stalls of this \
         computer; {} trims, {} lost, {:.1} ms buffered",
        q.underruns - p.underruns,
        q.outages - p.outages,
        q.trims - p.trims,
        after.decoder.lost - before.decoder.lost,
        q.buffered_ms,
    );
    println!("{details}");
    assert!(interruptions <= 2 + stalls, "{details}");
    assert!(after.decoder.lost > before.decoder.lost, "the proxy does drop packets");
    let latency = after.playout.software_latency_ms.unwrap();
    assert!(latency < 110.0, "{latency}");
    assert_eq!(sender.status().receivers, 1);
}

/// The receiver keeps its identity, so the sender neither keeps a stale stream nor adds one.
#[test]
fn sound_returns_after_a_long_outage() {
    let (tone, speaker) = (Arc::new(Tone::default()), Arc::new(Speaker::default()));
    let sender = start_sender(&tone);
    let network = BadNetwork::new(sender.local_addr());
    let receiver = start_receiver(network.addr, &speaker);
    wait_for("sound", || speaker.is_playing());
    network.cut.store(true, SeqCst);
    wait_for("sender gives up", || sender.status().receivers == 0);
    wait_for("receiver notices", || receiver.status().state == LinkState::Reconnecting);
    wait_for("capture closed", || tone.open_now.load(SeqCst) == 0);
    network.cut.store(false, SeqCst);
    let back = Instant::now();
    wait_for("sound again", || speaker.is_playing());
    assert!(back.elapsed() < Duration::from_secs(2), "took {:?}", back.elapsed());
    assert_eq!(sender.status().receivers, 1);
    thread::sleep(Duration::from_millis(500));
    let buffered = receiver.status().playout.buffered_ms;
    assert!(buffered < 100.0, "the outage must not leave a backlog, but {buffered} ms remain");
}

// ---- Microphone: receiver to sender ---------------------------------------------------------

/// Records a 440 Hz tone at 44.1 kHz, 10 ms per callback, like a real microphone would.
#[derive(Default)]
struct FakeMic {
    opened: AtomicU32,
    open_now: Arc<AtomicU32>,
    names: Mutex<Vec<Option<String>>>,
}

impl InputBackend for FakeMic {
    fn devices(&self) -> Result<Vec<String>> {
        Ok(vec!["Fake mic".into()])
    }
    fn open(&self, device: Option<&str>, mut writer: MicWriter) -> Result<OpenInput> {
        self.opened.fetch_add(1, SeqCst);
        self.open_now.fetch_add(1, SeqCst);
        self.names.lock().unwrap().push(device.map(str::to_owned));
        let stop = Arc::new(AtomicBool::new(false));
        let (stopped, open_now) = (stop.clone(), self.open_now.clone());
        thread::spawn(move || {
            let (mut next, mut frame) = (Instant::now(), 0u64);
            while !stopped.load(SeqCst) {
                next += Duration::from_millis(10);
                wait_until(next);
                let block: Vec<f32> = (frame..frame + 441)
                    .flat_map(|n| {
                        let s = (n as f64 * 440.0 * std::f64::consts::TAU / 44_100.0).sin();
                        [s as f32 * 0.5; 2]
                    })
                    .collect();
                frame += 441;
                writer.write(&block, 2, now_us().saturating_sub(10_000));
            }
            open_now.fetch_sub(1, SeqCst);
        });
        let info = InputInfo { device: "Fake mic".into(), sample_rate: 44_100, channels: 2 };
        Ok(OpenInput::new(info, Box::new(Running(stop)), Arc::default()))
    }
}

/// Microphone audio received by [`FakeSender`], with the sender's clock when it arrived.
struct Heard {
    header: AudioHeader,
    payload: Vec<u8>,
    at_us: u64,
}

/// Answers hellos like a sender whose clock is 100 s ahead, and keeps microphone audio.
struct FakeSender {
    addr: SocketAddr,
    heard: Arc<Mutex<Vec<Heard>>>,
    stop: Arc<AtomicBool>,
    stream_id: Arc<AtomicU32>,
    disconnected: Arc<AtomicBool>,
}

const FAKE_SENDER_AHEAD_US: u64 = 100_000_000;

impl FakeSender {
    fn start(accepts_microphone: bool) -> Self {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        socket.set_read_timeout(Some(Duration::from_millis(20))).unwrap();
        let addr = socket.local_addr().unwrap();
        let (heard, stop) = (Arc::new(Mutex::new(vec![])), Arc::new(AtomicBool::new(false)));
        let (keep, stopped) = (heard.clone(), stop.clone());
        let (stream_id, disconnected) =
            (Arc::new(AtomicU32::new(1)), Arc::new(AtomicBool::new(false)));
        let (stream, down) = (stream_id.clone(), disconnected.clone());
        thread::spawn(move || {
            let mut buf = [0u8; 2048];
            while !stopped.load(SeqCst) {
                let Ok((n, from)) = socket.recv_from(&mut buf) else { continue };
                if down.load(SeqCst) {
                    continue;
                }
                let clock = now_us() + FAKE_SENDER_AHEAD_US;
                if let Some((header, payload)) = decode_microphone(&buf[..n]) {
                    let payload = payload.to_vec();
                    keep.lock().unwrap().push(Heard { header, payload, at_us: clock });
                } else if let Some(ClientMessage::Hello { session, client_us, .. }) =
                    ClientMessage::decode(&buf[..n])
                {
                    let welcome = Welcome {
                        stream_id: stream.load(SeqCst),
                        session,
                        echo_us: client_us,
                        server_us: clock,
                        codec: Codec::Opus,
                        frame_samples: 240,
                        accepts_microphone,
                    };
                    let n = welcome.encode(&mut buf);
                    let _ = socket.send_to(&buf[..n], from);
                }
            }
        });
        Self { addr, heard, stop, stream_id, disconnected }
    }

    fn heard(&self) -> usize {
        self.heard.lock().unwrap().len()
    }
}

impl Drop for FakeSender {
    fn drop(&mut self) {
        self.stop.store(true, SeqCst);
    }
}

fn start_receiver_with_microphone(sender: SocketAddr, mic: &Arc<FakeMic>, on: bool) -> Receiver {
    let settings = ReceiverSettings { microphone: on, ..receiver_settings() };
    let speaker = Arc::new(Speaker::default());
    Receiver::start_with_microphone(
        Source::Address(sender.to_string()),
        settings,
        speaker,
        mic.clone(),
    )
    .unwrap()
}

#[test]
fn microphone_reaches_the_sender_with_its_capture_time() {
    let (sender, mic) = (FakeSender::start(true), Arc::new(FakeMic::default()));
    let receiver = start_receiver_with_microphone(sender.addr, &mic, true);
    wait_for("a second of microphone audio", || sender.heard() >= 200);

    let heard = sender.heard.lock().unwrap();
    let mut decoder = audio_sender::audio::codec::OpusDecoder::new().unwrap();
    let mut pcm = [0f32; 960];
    let mut loudest = 0f32;
    for (i, h) in heard.iter().enumerate() {
        assert_eq!((h.header.codec, h.header.frame_samples), (Codec::Opus, 240));
        assert_eq!(h.header.sequence, heard[0].header.sequence + i as u32, "no gaps on loopback");
        assert_eq!(decoder.decode(&h.payload, &mut pcm).unwrap(), 240);
        if i > 10 {
            loudest = pcm.iter().fold(loudest, |a, s| a.max(s.abs()));
        }
        // On the sender's clock, and in the past when it arrives.
        let age_ms = (h.at_us as f64 - h.header.capture_us as f64) / 1000.0;
        assert!((0.0..200.0).contains(&age_ms), "packet {i} arrived {age_ms} ms after capture");
    }
    assert!((0.4..0.6).contains(&loudest), "the tone comes through: {loudest}");
    drop(heard);

    let s = receiver.status().microphone;
    assert_eq!(s.state, MicrophoneState::Sending);
    assert_eq!(s.input.unwrap().device, "Fake mic");
    assert!(s.error.is_none());
    assert!(receiver.take_microphone_peak() > 0.4);
    assert_eq!(*mic.names.lock().unwrap(), [None], "the built-in microphone, if any");
}

#[test]
fn microphone_is_only_open_while_turned_on() {
    let (sender, mic) = (FakeSender::start(true), Arc::new(FakeMic::default()));
    let receiver = start_receiver_with_microphone(sender.addr, &mic, false);
    wait_for("connected", || connected(&receiver.status()));
    thread::sleep(Duration::from_millis(300));
    assert_eq!(mic.opened.load(SeqCst), 0, "off by default, so nothing records");
    assert_eq!(sender.heard(), 0);
    assert_eq!(receiver.status().microphone.state, MicrophoneState::Off);

    let on = ReceiverSettings { microphone: true, ..receiver_settings() };
    receiver.update(on.clone());
    wait_for("microphone audio", || sender.heard() > 20);

    receiver.update(ReceiverSettings { microphone: false, ..on.clone() });
    wait_for("microphone closed", || mic.open_now.load(SeqCst) == 0);
    thread::sleep(Duration::from_millis(100));
    let heard = sender.heard();
    thread::sleep(Duration::from_millis(200));
    assert_eq!(sender.heard(), heard, "nothing more is sent");

    let chosen = ReceiverSettings { microphone_device: Some("USB".into()), ..on };
    receiver.update(chosen);
    wait_for("reopened", || mic.opened.load(SeqCst) == 2);
    assert_eq!(*mic.names.lock().unwrap(), [None, Some("USB".into())]);
}

#[test]
fn microphone_does_not_restart_without_consent_when_sender_stream_changes() {
    let (sender, mic) = (FakeSender::start(true), Arc::new(FakeMic::default()));
    let receiver = start_receiver_with_microphone(sender.addr, &mic, true);
    wait_for("microphone audio", || sender.heard() > 20);

    // A different server instance can reuse exactly the same address and port.
    sender.stream_id.store(2, SeqCst);
    wait_for("microphone closed", || mic.open_now.load(SeqCst) == 0);
    wait_for("consent revoked", || {
        receiver.status().microphone.state == MicrophoneState::NeedsConsent
    });
    let opened = mic.opened.load(SeqCst);
    thread::sleep(Duration::from_millis(100));
    let heard = sender.heard();

    // Volume/device changes pass the old enabled setting through Receiver::update.
    receiver.update(ReceiverSettings { microphone: true, volume: 0.5, ..receiver_settings() });
    thread::sleep(Duration::from_millis(1300));
    assert_eq!(mic.opened.load(SeqCst), opened, "must not resume capture");
    assert_eq!(sender.heard(), heard, "must not send to the new session");

    receiver.update(receiver_settings());
    receiver.update(ReceiverSettings { microphone: true, ..receiver_settings() });
    wait_for("microphone after explicit consent", || sender.heard() > heard + 20);
    assert_eq!(mic.opened.load(SeqCst), opened + 1);
}

#[test]
fn microphone_stays_off_after_network_loss_even_if_the_same_sender_returns() {
    let (sender, mic) = (FakeSender::start(true), Arc::new(FakeMic::default()));
    let receiver = start_receiver_with_microphone(sender.addr, &mic, true);
    wait_for("microphone audio", || sender.heard() > 20);
    sender.disconnected.store(true, SeqCst);
    wait_for("connection lost", || receiver.status().state == LinkState::Reconnecting);
    wait_for("microphone closed", || mic.open_now.load(SeqCst) == 0);
    let heard = sender.heard();

    // Explicitly toggling during an outage must not pre-authorize a later connection.
    receiver.update(receiver_settings());
    receiver.update(ReceiverSettings { microphone: true, ..receiver_settings() });
    assert_eq!(receiver.status().microphone.state, MicrophoneState::NeedsConsent);
    sender.disconnected.store(false, SeqCst);
    wait_for("ordinary audio connection restored", || connected(&receiver.status()));
    thread::sleep(Duration::from_millis(1300));
    assert_eq!(mic.open_now.load(SeqCst), 0);
    assert_eq!(sender.heard(), heard, "reconnecting must not send microphone audio");
    assert_eq!(receiver.status().microphone.state, MicrophoneState::NeedsConsent);

    receiver.update(receiver_settings());
    receiver.update(ReceiverSettings { microphone: true, ..receiver_settings() });
    wait_for("microphone after explicit consent", || sender.heard() > heard + 20);
}

#[test]
fn modern_sender_replacing_legacy_sender_must_not_inherit_consent() {
    let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
    sender.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mic = Arc::new(FakeMic::default());
    let receiver = start_receiver_with_microphone(sender.local_addr().unwrap(), &mic, true);
    let mut buf = [0u8; 2048];
    let (client, session, echo_us) = loop {
        let (n, from) = sender.recv_from(&mut buf).unwrap();
        if let Some(ClientMessage::Hello { session, client_us, .. }) =
            ClientMessage::decode(&buf[..n])
        {
            break (from, session, client_us);
        }
    };
    let mut encoder = OpusEncoder::new(64_000).unwrap();
    let mut packet = [0u8; 1400];
    let n = encoder.encode(&[0.0; 480], &mut packet).unwrap();
    let n = encode_legacy_audio(&mut buf, 0, 0, &packet[..n]);
    sender.send_to(&buf[..n], client).unwrap();
    wait_for("legacy connection", || {
        let s = receiver.status();
        connected(&s) && s.legacy
    });
    assert_eq!(mic.opened.load(SeqCst), 0);

    let welcome = Welcome {
        stream_id: 1,
        session,
        echo_us,
        server_us: now_us() + FAKE_SENDER_AHEAD_US,
        codec: Codec::Opus,
        frame_samples: 240,
        accepts_microphone: true,
    };
    let n = welcome.encode(&mut buf);
    sender.send_to(&buf[..n], client).unwrap();
    wait_for("modern connection", || {
        let s = receiver.status();
        connected(&s) && !s.legacy
    });
    assert_eq!(receiver.status().microphone.state, MicrophoneState::NeedsConsent);
    assert_eq!(mic.opened.load(SeqCst), 0);
}

#[test]
fn switching_peer_cannot_send_audio_until_explicit_enable() {
    let (first, second) = (FakeSender::start(true), FakeSender::start(true));
    let mic = Arc::new(FakeMic::default());
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    let microphone = Microphone::start(socket, mic.clone(), true, None).unwrap();
    let handle = microphone.peer();
    let peer = |addr| Peer {
        addr: Some(addr),
        accepts_microphone: true,
        clock_offset_us: Some(FAKE_SENDER_AHEAD_US as i64),
    };
    handle.set(peer(first.addr));
    wait_for("first peer receives audio", || first.heard() > 20);

    // No intervening disconnected state is visible to the microphone worker.
    handle.set(peer(second.addr));
    wait_for("input closed", || mic.open_now.load(SeqCst) == 0);
    microphone.update(true, Some("USB".into()));
    thread::sleep(Duration::from_millis(300));
    assert_eq!(second.heard(), 0);
    assert_eq!(mic.open_now.load(SeqCst), 0);

    microphone.update(false, Some("USB".into()));
    microphone.update(true, Some("USB".into()));
    wait_for("second peer receives audio after consent", || second.heard() > 20);
    assert_eq!(*mic.names.lock().unwrap(), [None, Some("USB".into())]);
}

#[test]
fn sender_that_cannot_play_a_microphone_is_sent_none() {
    let (sender, mic) = (FakeSender::start(false), Arc::new(FakeMic::default()));
    let receiver = start_receiver_with_microphone(sender.addr, &mic, true);
    wait_for("connected", || connected(&receiver.status()));
    wait_for("refusal shown", || receiver.status().microphone.state == MicrophoneState::Refused);
    thread::sleep(Duration::from_millis(300));
    assert_eq!(mic.opened.load(SeqCst), 0);
    assert_eq!(sender.heard(), 0);
}

/// Records 300 frames, which is one 5 ms packet and part of another, pauses for 300 ms (a
/// device that stalled), then records on in 10 ms blocks.
struct StallingMic(u32);

impl InputBackend for StallingMic {
    fn devices(&self) -> Result<Vec<String>> {
        Ok(vec!["Stalling mic".into()])
    }
    fn open(&self, _device: Option<&str>, mut writer: MicWriter) -> Result<OpenInput> {
        let rate = self.0;
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        thread::spawn(move || {
            let us = |frames: usize| frames as u64 * 1_000_000 / rate as u64;
            let start = now_us();
            for i in 0..3 {
                writer.write(&[0.5f32; 100], 1, start + us(i * 100));
            }
            thread::sleep(Duration::from_millis(300));
            let (mut next, resumed) = (Instant::now(), now_us());
            let block = rate as usize / 100;
            for i in 0.. {
                if stopped.load(SeqCst) {
                    return;
                }
                writer.write(&vec![0.5f32; block], 1, resumed + us(i * block));
                next += Duration::from_millis(10);
                wait_until(next);
            }
        });
        let info = InputInfo { device: "Stalling mic".into(), sample_rate: rate, channels: 1 };
        Ok(OpenInput::new(info, Box::new(Running(stop)), Arc::default()))
    }
}

#[test]
fn sound_from_before_a_microphone_stall_is_not_timed_as_after_it() {
    // At 44.1 kHz the sound also passes through the resampler, which holds some of it back.
    for rate in [48_000, 44_100] {
        let sender = FakeSender::start(true);
        let mic = Arc::new(StallingMic(rate));
        let settings = ReceiverSettings { microphone: true, ..receiver_settings() };
        let _receiver = Receiver::start_with_microphone(
            Source::Address(sender.addr.to_string()),
            settings,
            Arc::new(Speaker::default()),
            mic,
        )
        .unwrap();
        wait_for("sound after the stall", || sender.heard() >= 40);
        let mut times: Vec<_> = sender
            .heard
            .lock()
            .unwrap()
            .iter()
            .map(|h| (h.header.sequence, h.header.capture_us))
            .collect();
        times.sort();
        let stall = times.windows(2).position(|w| w[1].1 - w[0].1 > 100_000).expect("a stall");
        // 300 frames fill one packet. A second one timed before the stall would hold sound
        // from after it.
        assert!(stall < 1, "{rate} Hz: {} packets before the stall: {times:?}", stall + 1);
    }
}

const CABLE: &str = "CABLE Input (VB-Audio Virtual Cable)";

/// A sender whose computer has VB-CABLE installed, or not.
fn start_sender_with_cable(settings: SenderSettings, cable: bool) -> (Sender, Arc<Speaker>) {
    let more_devices = if cable { vec![CABLE.to_owned()] } else { vec![] };
    let speaker = Arc::new(Speaker { more_devices, ..Speaker::default() });
    let options = SenderOptions {
        name: "test".into(),
        bind: "127.0.0.1:0".parse().unwrap(),
        announce: false,
    };
    let tone = Arc::new(Tone::default());
    let sender =
        Sender::start_with_microphone_output(options, settings, tone, speaker.clone()).unwrap();
    (sender, speaker)
}

#[test]
fn microphone_plays_into_vb_cable_on_the_sender() {
    let (sender, cable) = start_sender_with_cable(sender_settings(), true);
    let mic = Arc::new(FakeMic::default());
    let _receiver = start_receiver_with_microphone(sender.local_addr(), &mic, true);
    wait_for("the microphone in VB-CABLE", || cable.is_playing());
    assert_eq!(*cable.names.lock().unwrap(), [Some(CABLE.to_owned())], "found by itself");
    wait_for("a latency reading", || {
        sender.status().microphone.is_some_and(|m| m.latency_ms.is_some())
    });
    let m = sender.status().microphone.unwrap();
    assert!(m.from.ip().is_loopback());
    assert_eq!(m.output.unwrap().device, "Speaker");
    assert!(m.error.is_none());
    let latency = m.latency_ms.unwrap();
    assert!((1.0..150.0).contains(&latency), "{latency}");
}

#[test]
fn without_vb_cable_the_sender_says_what_to_install() {
    let (sender, cable) = start_sender_with_cable(sender_settings(), false);
    let mic = Arc::new(FakeMic::default());
    let _receiver = start_receiver_with_microphone(sender.local_addr(), &mic, true);
    wait_for("advice", || {
        let m = sender.status().microphone;
        m.and_then(|m| m.error).is_some_and(|e| e.contains("VB-CABLE"))
    });
    assert_eq!(cable.opened(), 0, "never into the speakers instead");
}

#[test]
fn microphone_goes_where_the_sender_chooses() {
    let settings =
        SenderSettings { microphone_output: Some("Speaker".into()), ..sender_settings() };
    let (sender, cable) = start_sender_with_cable(settings, true);
    let mic = Arc::new(FakeMic::default());
    let _receiver = start_receiver_with_microphone(sender.local_addr(), &mic, true);
    wait_for("the microphone", || cable.is_playing());
    sender.update(SenderSettings { microphone_output: None, ..sender_settings() });
    wait_for("moved to VB-CABLE", || cable.plays_through(2));
    assert_eq!(*cable.names.lock().unwrap(), [Some("Speaker".into()), Some(CABLE.into())]);
}

#[test]
fn sender_can_turn_microphones_off() {
    let settings = SenderSettings { play_microphone: false, ..sender_settings() };
    let (sender, cable) = start_sender_with_cable(settings, true);
    let mic = Arc::new(FakeMic::default());
    let receiver = start_receiver_with_microphone(sender.local_addr(), &mic, true);
    wait_for("refusal", || receiver.status().microphone.state == MicrophoneState::Refused);
    thread::sleep(Duration::from_millis(300));
    assert_eq!((mic.opened.load(SeqCst), cable.opened()), (0, 0));
    assert!(sender.status().microphone.is_none());
}

/// One microphone packet of 5 ms.
fn microphone_packet(encoder: &mut OpusEncoder, sequence: u32, buf: &mut [u8]) -> usize {
    let header = AudioHeader {
        codec: Codec::Opus,
        frame_samples: 240,
        stream_id: 5,
        sequence,
        capture_us: 0,
    };
    header.encode_microphone(buf);
    AUDIO_HEADER_LEN + encoder.encode(&[0.5f32; 480], &mut buf[AUDIO_HEADER_LEN..]).unwrap()
}

#[test]
fn output_opens_as_soon_as_the_microphone_arrives() {
    // Nothing comes from a microphone in advance, so the first words go missing while the
    // device is opened. The output thread must not finish a nap first.
    let speaker = Arc::new(Speaker::default());
    let playout = Arc::new(PlayoutShared::new(10.0, 100.0));
    let (_player, mut feed) =
        Player::start(speaker.clone(), DeviceChoice::default(), Fallback::SystemDefault, playout)
            .unwrap();
    thread::sleep(Duration::from_millis(300));
    let mut encoder = OpusEncoder::new(64_000).unwrap();
    let mut packet = [0u8; 1400];
    let n = microphone_packet(&mut encoder, 0, &mut packet);
    let (header, payload) = decode_microphone(&packet[..n]).unwrap();
    let start = Instant::now();
    feed.on_audio(&header, payload, now_us(), None);
    wait_for("opened", || speaker.opened() == 1);
    let waited = start.elapsed();
    assert!(waited < Duration::from_millis(40), "opened after {waited:?}");
}

#[test]
fn full_sender_does_not_ask_for_a_microphone() {
    // At its limit the sender neither streams to nor listens to a newcomer, so it does not
    // welcome one either, which is what would ask for its microphone.
    let (sender, _cable) = start_sender_with_cable(sender_settings(), true);
    let welcome = |session: u64| {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        socket.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
        let mut buf = [0u8; 2048];
        let hello = ClientMessage::Hello { session, codec: None, client_us: 1 };
        let n = hello.encode(&mut buf);
        socket.send_to(&buf[..n], sender.local_addr()).unwrap();
        while let Ok((n, _)) = socket.recv_from(&mut buf) {
            if let Some(ServerMessage::Welcome(w)) = ServerMessage::decode(&buf[..n]) {
                return (socket, Some(w.accepts_microphone));
            }
        }
        (socket, None)
    };
    let admitted: Vec<_> = (1..=MAX_SESSIONS as u64).map(welcome).collect();
    assert!(admitted.iter().all(|(_, accepts)| *accepts == Some(true)));
    let (_socket, accepts) = welcome(1000);
    assert_eq!(accepts, None, "it would ignore that microphone");
}

#[test]
fn microphone_from_a_stranger_is_ignored() {
    let (sender, cable) = start_sender_with_cable(sender_settings(), true);
    let stranger = UdpSocket::bind("127.0.0.1:0").unwrap();
    let mut encoder = OpusEncoder::new(64_000).unwrap();
    let mut packet = [0u8; 1400];
    for sequence in 0..200 {
        let n = microphone_packet(&mut encoder, sequence, &mut packet);
        stranger.send_to(&packet[..n], sender.local_addr()).unwrap();
        thread::sleep(Duration::from_millis(2));
    }
    thread::sleep(Duration::from_millis(300));
    assert_eq!(cable.opened(), 0);
    assert!(sender.status().microphone.is_none());
}

#[test]
fn full_sender_does_not_pretend_to_accept_another_receiver() {
    // Without a welcome the receiver keeps trying, instead of showing Connected with no sound.
    let sender = start_sender(&Arc::new(Tone::default()));
    let welcomed = |session: u64| {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        socket.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
        let mut buf = [0u8; 2048];
        let n = ClientMessage::Hello { session, codec: None, client_us: 1 }.encode(&mut buf);
        socket.send_to(&buf[..n], sender.local_addr()).unwrap();
        while let Ok((n, _)) = socket.recv_from(&mut buf) {
            if let Some(ServerMessage::Welcome(_)) = ServerMessage::decode(&buf[..n]) {
                return (socket, true);
            }
        }
        (socket, false)
    };
    let admitted: Vec<_> = (1..=MAX_SESSIONS as u64).map(welcomed).collect();
    assert!(admitted.iter().all(|(_, welcomed)| *welcomed));
    assert!(!welcomed(1000).1);
}

/// Hands over 10 ms blocks whose first sample, the sound system says, was captured 60 ms ago.
struct Delayed;

struct DelayedSource(Instant);

impl CaptureBackend for Delayed {
    fn devices(&self) -> Result<Vec<String>> {
        Ok(vec!["Delayed".into()])
    }
    fn open(&self, _device: Option<&str>) -> Result<Box<dyn CaptureSource>> {
        Ok(Box::new(DelayedSource(Instant::now())))
    }
}

impl CaptureSource for DelayedSource {
    fn read(&mut self, _timeout: Duration, sink: &mut dyn FnMut(&[f32], u64)) -> Result<Capture> {
        self.0 += Duration::from_millis(10);
        thread::sleep(self.0.saturating_duration_since(Instant::now()));
        sink(&[0.25f32; 960], now_us().saturating_sub(60_000));
        Ok(Capture::Audio)
    }
}

#[test]
fn packets_carry_the_capture_time_the_sound_system_reports() {
    // Not when the sender got the sound: it may have waited in the sound system's queue.
    // The shared clock starts at 0; it has to have run longer than that delay.
    while now_us() < 100_000 {
        thread::sleep(Duration::from_millis(5));
    }
    let options = SenderOptions {
        name: "test".into(),
        bind: "127.0.0.1:0".parse().unwrap(),
        announce: false,
    };
    let sender = Sender::start(options, sender_settings(), Arc::new(Delayed)).unwrap();
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    socket.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let mut buf = [0u8; 2048];
    let n = ClientMessage::Hello { session: 1, codec: None, client_us: 1 }.encode(&mut buf);
    socket.send_to(&buf[..n], sender.local_addr()).unwrap();
    let mut ages = vec![];
    while ages.len() < 40 {
        let (n, _) = socket.recv_from(&mut buf).expect("audio");
        if let Some(ServerMessage::Audio { header, .. }) = ServerMessage::decode(&buf[..n]) {
            // The test and the sender share one clock.
            ages.push(now_us().saturating_sub(header.capture_us) as f64 / 1000.0);
        }
    }
    // 55 or 60 ms for the two packets of each block, plus Opus' own delay and the network.
    assert!(ages.iter().all(|a| (52.0..80.0).contains(a)), "{ages:?}");
}

/// Hands over 100 frames at a time: +0.5 from the first device it opens, which then fails
/// after 500 frames (two 5 ms packets and a part), -0.5 from any device after that.
struct Levels(AtomicU32);

struct LevelsSource {
    level: f32,
    reads: u32,
    fails: bool,
}

impl CaptureBackend for Levels {
    fn devices(&self) -> Result<Vec<String>> {
        Ok(vec!["Levels".into()])
    }
    fn open(&self, _device: Option<&str>) -> Result<Box<dyn CaptureSource>> {
        let first = self.0.fetch_add(1, SeqCst) == 0;
        let level = if first { 0.5 } else { -0.5 };
        Ok(Box::new(LevelsSource { level, reads: 0, fails: first }))
    }
}

impl CaptureSource for LevelsSource {
    fn read(&mut self, _timeout: Duration, sink: &mut dyn FnMut(&[f32], u64)) -> Result<Capture> {
        if self.fails && self.reads == 5 {
            anyhow::bail!("device unplugged");
        }
        self.reads += 1;
        thread::sleep(Duration::from_millis(2));
        sink(&[self.level; 200], now_us());
        Ok(Capture::Audio)
    }
}

#[test]
fn sound_from_a_capture_that_ended_is_not_joined_to_the_next() {
    let options = SenderOptions {
        name: "test".into(),
        bind: "127.0.0.1:0".parse().unwrap(),
        announce: false,
    };
    let settings = SenderSettings { codec: Codec::Pcm16, ..sender_settings() };
    let sender = Sender::start(options, settings, Arc::new(Levels(AtomicU32::new(0)))).unwrap();
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    socket.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let mut buf = [0u8; 2048];
    let hello = ClientMessage::Hello { session: 1, codec: Some(Codec::Pcm16), client_us: 1 };
    let n = hello.encode(&mut buf);
    socket.send_to(&buf[..n], sender.local_addr()).unwrap();
    let mut packets = vec![];
    while packets.len() < 4 {
        let (n, _) = socket.recv_from(&mut buf).expect("audio");
        if let Some(ServerMessage::Audio { header, payload }) = ServerMessage::decode(&buf[..n]) {
            let mut samples = [0f32; 4096];
            let count = audio_sender::audio::codec::decode_pcm16(payload, &mut samples);
            packets.push((header.sequence, samples[..count].to_vec()));
        }
    }
    let positive = |p: &[f32]| p.iter().filter(|s| **s > 0.0).count();
    let kinds: Vec<_> = packets.iter().map(|(seq, p)| (*seq, positive(p), p.len())).collect();
    assert!(packets.iter().all(|(_, p)| [0, p.len()].contains(&positive(p))), "{kinds:?}");
}

/// A device that cannot be opened.
struct Broken;

impl CaptureBackend for Broken {
    fn devices(&self) -> Result<Vec<String>> {
        Ok(vec![])
    }
    fn open(&self, _device: Option<&str>) -> Result<Box<dyn CaptureSource>> {
        anyhow::bail!("device unplugged")
    }
}

#[test]
fn stopping_does_not_wait_out_a_retry() {
    // Starting again right after stopping needs the port, which is released at the end.
    let options = SenderOptions {
        name: "test".into(),
        bind: "127.0.0.1:0".parse().unwrap(),
        announce: false,
    };
    let sender = Sender::start(options, sender_settings(), Arc::new(Broken)).unwrap();
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    let mut buf = [0u8; 256];
    let n = ClientMessage::Hello { session: 1, codec: None, client_us: 1 }.encode(&mut buf);
    socket.send_to(&buf[..n], sender.local_addr()).unwrap();
    // Has a receiver, so it tries the device, fails and waits to try again.
    thread::sleep(Duration::from_millis(100));
    let start = Instant::now();
    drop(sender);
    assert!(start.elapsed() < Duration::from_millis(250), "{:?}", start.elapsed());
}
