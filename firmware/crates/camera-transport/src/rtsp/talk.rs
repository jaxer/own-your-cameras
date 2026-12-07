//! Talkback from up to four RTSP backchannels at once, mixed for the speaker. Each talker sends Opus or
//! G.711 µ-law; the payload type of each packet picks its decoder.
//!
//! Each talker has its own decoder (at the speaker rate) and gain. Their packets arrive at independent times, so a pure
//! [`Mixer`] keeps one sample FIFO per talker and emits 20 ms blocks on its own real-time output clock:
//! taking "one packet per talker per call" would instead play two talkers one after another at double rate.
//!
//! Packets lost on the way are found by their RTP sequence numbers. A short Opus loss is filled in by the
//! decoder (the in-band copy in the next packet, else concealment), so the voice keeps its timing and the
//! talker's buffer its depth; a buffer that runs dry all the same fades out and back in rather than cutting.

use super::agc::{Limiter, TalkGain};
use crate::opus::{OpusDecode, PAYLOAD_TYPE, speaker_frame, speaker_max};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Simultaneous talkers mixed into the speaker; the next backchannel SETUP is refused with 453.
pub const MAX_TALKERS: usize = 4;
/// A talker joins the mix (and rejoins after running dry) once this much audio is buffered. Wi-Fi delivery
/// to the cameras stalls for more than 40 ms now and then, which a 40 ms buffer turned into audible gaps.
const PREBUFFER_MS: usize = 100;
/// The same for an Opus talker, who reaches the camera over WebRTC, often from a phone on Wi-Fi: 180 ms
/// rides out a 200 ms wait where 100 ms rides out 120 ms. Such a call measured 82 waits of 60..376 ms in
/// 330 s and ran the 100 ms buffer dry 8 times. The longest waits stay with the buffer a talker earns by
/// running dry: covering 376 ms from the start would delay every call by 400 ms, and 180 ms plus the lead
/// keeps the camera's share of the delay near 220 ms. PCMU talkers (the indoor panel, recorders: wired,
/// 1 late packet in a call) keep 100 ms.
const OPUS_PREBUFFER_MS: usize = 180;
/// A buffer that runs dry fades out over this long, and back in when the talker rejoins, instead of
/// stepping to silence mid-waveform (a click).
const FADE_MS: usize = 5;
/// The longest run of lost Opus packets filled in by the decoder. Concealment is a guess that decays
/// toward silence as a loss goes on; a longer gap is a pause or an outage and plays as one.
const CONCEAL_MAX_MS: usize = 100;
/// A talker's FIFO never holds more than this: older samples are dropped rather than played late. Room for
/// Surveillance Station's bursts (two 140 ms packets every 300 ms) behind their prebuffer.
const MAX_BUFFER_MS: usize = 800;
/// A gap between a talker's packets longer than this is a pause in speech, not delivery jitter.
pub(crate) const PAUSE: Duration = Duration::from_millis(800);
/// The longest PCMU packet accepted. Recorders pack more than an Opus frame: Surveillance Station sends
/// 128 ms (1,024 samples) per packet.
const PCMU_MAX_MS: usize = 1000;
const TICK: Duration = Duration::from_millis(20);
/// An output clock this far behind (a stalled hardware loop) restarts instead of bursting to catch up.
const MAX_LAG: Duration = Duration::from_millis(60);
/// A burst starts this far ahead of real time, so the speaker hardware's queue holds a lead that absorbs a
/// late turn of the hardware loop instead of running dry.
const LEAD: Duration = Duration::from_millis(40);

/// Produces one decoder per talk session.
pub type Decoders = Box<dyn Fn() -> Option<Box<dyn OpusDecode>> + Send + Sync>;

#[derive(Default)]
struct Fifo {
    samples: VecDeque<f32>,
    playing: bool,
    /// The session closed: its buffered audio plays out, then the slot is freed.
    closing: bool,
    stats: TalkStats,
    /// When audio last arrived, and the largest packet so far (in samples).
    last_push: Option<Instant>,
    largest: usize,
    /// The longest gap between packets so far, pauses excluded.
    max_gap: Duration,
    /// Extra buffering this talker earned by running dry: [`REBUFFER_STEP`] each time, up to
    /// [`REBUFFER_MAX_MS`], so jitter that emptied the buffer once does not empty it again.
    extra: usize,
    /// This talker's own base prebuffer when it is above the mixer's (samples).
    floor: usize,
    /// The buffer ran dry: the next audio fades in.
    ran_dry: bool,
}

const REBUFFER_STEP_MS: usize = 40;
const REBUFFER_MAX_MS: usize = 300;

/// What one talk session's audio went through, in speaker samples; logged when the session ends.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TalkStats {
    pub received: u64,
    pub played: u64,
    /// Output blocks this talker could only partly fill (zero-filled).
    pub underruns: u64,
    /// Times this talker ran dry and had to buffer again before rejoining.
    pub rebuffers: u64,
    /// Samples dropped because the talker was more than the latency cap ahead.
    pub overflow: u64,
    /// The longest wait between two packets (pauses in speech excluded), and how many waits exceeded
    /// [`LATE`]: delivery jitter as the camera saw it.
    pub max_gap_ms: u64,
    pub late: u64,
    pub loss: LossStats,
}

/// What the network did to one talk session's packets, counted by RTP sequence number. With the jitter
/// counters above it tells loss (`lost`) from late delivery (`late`, `rebuffers`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LossStats {
    /// Packets that never arrived.
    pub lost: u64,
    /// Of those, the ones filled in by the Opus decoder: all but long gaps and PCMU.
    pub concealed: u64,
    /// Of the concealed ones, those recovered from the in-band copy in the next packet.
    pub fec: u64,
    /// Packets that arrived and did not decode.
    pub decode_failed: u64,
    /// Duplicates and packets that arrived after their place in the sequence had passed; not played.
    pub stale: u64,
}

/// A wait between packets longer than this is late delivery (20 ms frames arrive every 20 ms).
const LATE: Duration = Duration::from_millis(60);

/// Pure mixing state: no clock reads, no I/O. Samples are full-scale `f32` after each talker's gain.
pub struct Mixer {
    talkers: [Option<Fifo>; MAX_TALKERS],
    available: bool,
    next_tick: Option<Instant>,
    limiter: Limiter,
    output_gain: f32,
    frame: usize,
    prebuffer: usize,
    max_buffer: usize,
    lead: Duration,
    /// Holds each talker's buffer against clock drift by playing 1 % slower or faster.
    drift: bool,
    finished: Vec<TalkStats>,
}

/// The talker's longest delivery gap once a packet arrives at `now`; a pause in speech does not count.
fn gap_after(fifo: &Fifo, now: Instant) -> Duration {
    match fifo.last_push {
        Some(at) if now.saturating_duration_since(at) < PAUSE => {
            fifo.max_gap.max(now.saturating_duration_since(at))
        }
        _ => fifo.max_gap,
    }
}

impl Mixer {
    /// 20 ms output blocks at the speaker's `rate` (Hz).
    pub fn new(rate: u32) -> Self {
        Self {
            lead: LEAD,
            drift: true,
            ..Self::with_buffers(rate, PREBUFFER_MS, MAX_BUFFER_MS)
        }
    }

    /// As [`Mixer::new`] with explicit talker buffering (join threshold and latency cap, ms) and no start lead.
    pub fn with_buffers(rate: u32, prebuffer_ms: usize, max_buffer_ms: usize) -> Self {
        let ms = rate as usize / 1000;
        Self {
            talkers: Default::default(),
            available: true,
            next_tick: None,
            limiter: Limiter::new(rate),
            output_gain: 1.0,
            frame: speaker_frame(rate),
            prebuffer: prebuffer_ms * ms,
            max_buffer: max_buffer_ms * ms,
            lead: Duration::ZERO,
            drift: false,
            finished: Vec::new(),
        }
    }

    /// Speaker level in dB (-40..18), applied to the mix ahead of the limiter, so a boost cannot clip.
    pub fn set_output_gain_db(&mut self, db: i32) {
        self.output_gain = 10f32.powf(db.clamp(-40, 18) as f32 / 20.0);
    }

    pub fn claim(&mut self) -> Option<usize> {
        let slot = self.talkers.iter().position(Option::is_none)?;
        self.talkers[slot] = Some(Fifo::default());
        Some(slot)
    }

    /// Ends a session. Audio it already sent still plays (cutting it mid-waveform clicks); the slot is freed
    /// and its stats returned once it is empty, here or from [`Mixer::take_finished`].
    pub fn release(&mut self, slot: usize) -> Option<TalkStats> {
        let entry = self.talkers.get_mut(slot)?;
        let fifo = entry.as_mut()?;
        if fifo.samples.is_empty() {
            return entry.take().map(|f| f.stats);
        }
        fifo.closing = true;
        fifo.playing = true;
        None
    }

    /// Raises one talker's base prebuffer to `ms` (never lowers it).
    pub fn prebuffer_at_least(&mut self, slot: usize, ms: usize) {
        let samples = ms * self.frame / TICK.as_millis() as usize;
        if let Some(Some(fifo)) = self.talkers.get_mut(slot) {
            fifo.floor = fifo.floor.max(samples);
        }
    }

    /// Records what the session's packets went through, for its stats.
    pub fn report(&mut self, slot: usize, loss: LossStats) {
        if let Some(Some(fifo)) = self.talkers.get_mut(slot) {
            fifo.stats.loss = loss;
        }
    }

    /// Stats of closed sessions whose remaining audio has finished playing.
    pub fn take_finished(&mut self) -> Vec<TalkStats> {
        std::mem::take(&mut self.finished)
    }

    fn free_drained(&mut self) {
        for entry in &mut self.talkers {
            if entry
                .as_ref()
                .is_some_and(|f| f.closing && f.samples.is_empty())
                && let Some(f) = entry.take()
            {
                self.finished.push(f.stats);
            }
        }
    }

    pub fn push(&mut self, slot: usize, samples: &[f32]) {
        self.push_at(slot, samples, Instant::now());
    }

    /// A talker's prebuffer: the base one, or for talkers that deliver in bursts (Surveillance Station sends
    /// two 140 ms PCMU packets every 300 ms) its longest packet or gap and half the base again, so the
    /// buffer outlasts the wait for the next burst.
    fn lead_samples(&self) -> usize {
        (self.lead.as_micros() * self.frame as u128 / TICK.as_micros()) as usize
    }

    fn prebuffer_of(&self, fifo: &Fifo) -> usize {
        // The output clock starts `lead` ahead of real time and takes that much at once, so the join
        // threshold covers it: the jitter cushion left is the whole base prebuffer, plus what this
        // talker earned by running dry.
        let lead = self.lead_samples();
        let own = self.prebuffer.max(fifo.floor);
        let base = own + fifo.extra + lead;
        let gap = (fifo.max_gap.as_micros() * self.frame as u128 / TICK.as_micros()) as usize;
        let need = fifo.largest.max(gap);
        if need <= own {
            return base;
        }
        // Never more than half the FIFO, so the next burst always fits behind it.
        (need + self.prebuffer / 2)
            .min(self.max_buffer / 2)
            .max(base)
    }

    pub fn push_at(&mut self, slot: usize, samples: &[f32], now: Instant) {
        if !self.available {
            return;
        }
        let prebuffer = match self.talkers.get(slot) {
            Some(Some(fifo)) => self.prebuffer_of(&Fifo {
                largest: fifo.largest.max(samples.len()),
                max_gap: gap_after(fifo, now),
                extra: fifo.extra,
                floor: fifo.floor,
                ..Fifo::default()
            }),
            _ => return,
        };
        let Some(Some(fifo)) = self.talkers.get_mut(slot) else {
            return;
        };
        fifo.largest = fifo.largest.max(samples.len());
        if let Some(at) = fifo.last_push {
            let wait = now.saturating_duration_since(at);
            if wait < PAUSE {
                fifo.stats.max_gap_ms = fifo.stats.max_gap_ms.max(wait.as_millis() as u64);
                if wait > LATE {
                    fifo.stats.late += 1;
                }
            }
        }
        fifo.max_gap = gap_after(fifo, now);
        fifo.last_push = Some(now);
        fifo.samples.extend(samples);
        fifo.stats.received += samples.len() as u64;
        let excess = fifo.samples.len().saturating_sub(self.max_buffer);
        fifo.samples.drain(..excess);
        fifo.stats.overflow += excess as u64;
        if !fifo.playing && fifo.samples.len() >= prebuffer {
            fifo.playing = true;
        }
    }

    /// One 20 ms block when the output clock is due, else `None`. Silence (all FIFOs empty) stops the clock.
    pub fn next(&mut self, now: Instant) -> Option<Vec<i16>> {
        self.free_drained();
        if self.talkers.iter().flatten().all(|t| t.samples.is_empty()) {
            self.next_tick = None;
            for t in self.talkers.iter_mut().flatten() {
                t.playing = false;
            }
            return None;
        }
        // A remainder below the prebuffer that nothing follows plays out now rather than when the session
        // closes, which recorders do seconds after the talker let go.
        let quiet = Duration::from_micros(
            self.prebuffer as u64 * TICK.as_micros() as u64 / self.frame.max(1) as u64,
        );
        for t in self.talkers.iter_mut().flatten() {
            if !t.playing
                && !t.samples.is_empty()
                && t.last_push
                    .is_some_and(|at| now.saturating_duration_since(at) >= quiet)
            {
                t.playing = true;
            }
        }
        if !self.talkers.iter().flatten().any(|t| t.playing) {
            return None;
        }
        let due = match self.next_tick {
            Some(tick) if now.saturating_duration_since(tick) <= MAX_LAG => tick,
            Some(_) => now,
            None => now.checked_sub(self.lead).unwrap_or(now),
        };
        if now < due {
            return None;
        }
        self.next_tick = Some(due + TICK);
        let frame = self.frame;
        let mut mix = vec![0f32; frame];
        let drift = self.drift;
        let low = self.prebuffer / 2;
        let high = self.prebuffer * 2 + self.lead_samples();
        let fade_len = FADE_MS * frame / TICK.as_millis() as usize;
        for fifo in self.talkers.iter_mut().flatten().filter(|t| t.playing) {
            // Clock drift between the sender and this output empties or fills the buffer slowly; play a
            // block from 1 % fewer or more samples (inaudible) to hold it instead of running dry.
            let level = fifo.samples.len();
            let want = if fifo.closing || !drift {
                frame
            } else if level < low + frame {
                frame - frame / 100
            } else if level > high + frame {
                frame + frame / 100
            } else {
                frame
            };
            let mut block: Vec<f32> = if level >= want && want != frame {
                let src: Vec<f32> = fifo.samples.drain(..want).collect();
                fifo.stats.played += want as u64;
                (0..frame)
                    .map(|i| {
                        let pos = i as f32 * (want - 1) as f32 / (frame - 1) as f32;
                        let k = pos as usize;
                        let next = src[(k + 1).min(want - 1)];
                        src[k] + (next - src[k]) * (pos - k as f32)
                    })
                    .collect()
            } else {
                let take = frame.min(level);
                fifo.stats.played += take as u64;
                // A closed talker's last block is short by design: that is the end of its audio, not a loss.
                if take < frame && !fifo.closing {
                    fifo.stats.underruns += 1;
                }
                fifo.samples.drain(..take).collect()
            };
            if std::mem::take(&mut fifo.ran_dry) {
                fade(&mut block, fade_len, false);
            }
            // The buffer is empty: what follows is silence until the talker has buffered again, so this
            // block ends in a fade rather than a step (the rest of a short block is zero-filled).
            if fifo.samples.is_empty() {
                fade(&mut block, fade_len, true);
                fifo.playing = false;
                if !fifo.closing {
                    fifo.ran_dry = true;
                    fifo.stats.rebuffers += 1;
                    let ms = frame / TICK.as_millis() as usize;
                    fifo.extra = (fifo.extra + REBUFFER_STEP_MS * ms).min(REBUFFER_MAX_MS * ms);
                }
            }
            for (out, sample) in mix.iter_mut().zip(&block) {
                *out += sample;
            }
        }
        if self.output_gain != 1.0 {
            for sample in &mut mix {
                *sample *= self.output_gain;
            }
        }
        Some(self.limiter.process(&mix))
    }
}

/// Ramps the end of `block` down to silence (`out`) or its start up from silence, linearly over `len` samples.
fn fade(block: &mut [f32], len: usize, out: bool) {
    let len = len.min(block.len());
    let at = if out { block.len() - len } else { 0 };
    for (i, sample) in block[at..at + len].iter_mut().enumerate() {
        let up = i as f32 / len as f32;
        *sample *= if out { 1.0 - up } else { up };
    }
}

/// Speaker input shared by both RTSP paths.
pub struct Talkback {
    decoders: Option<Decoders>,
    rate: u32,
    /// Corner of each talker's high-pass filter ahead of its gain control, 0 for none.
    high_pass_hz: u32,
    mixer: Mutex<Mixer>,
}

pub struct TalkLease {
    talk: Arc<Talkback>,
    slot: usize,
    decoder: TalkDecoder,
    filter: Option<super::highpass::HighPass>,
    gain: TalkGain,
    level: LevelStats,
    /// Packets refused (not RTP, or a payload type other than Opus or PCMU) and the last refused type.
    refused: u64,
    refused_pt: Option<u8>,
    sequence: Sequence,
    loss: LossStats,
    /// Samples in this talker's last decoded Opus packet: the length of a lost one. 0 before the first.
    opus_frame: usize,
}

/// A forward jump in sequence numbers up to this is packets lost; a larger one, or a step back of more
/// than [`MAX_MISORDER`], is a sender that started over (RFC 3550, appendix A.1).
const MAX_DROPOUT: u16 = 3000;
const MAX_MISORDER: u16 = 100;

/// Where a packet falls in its talker's RTP sequence.
#[derive(Debug, PartialEq, Eq)]
enum Arrival {
    /// The next packet to play, after `lost` that never came.
    Next { lost: u16 },
    /// A duplicate, or a packet whose place has passed: not played.
    Stale,
}

/// One talker's RTP sequence tracking: pure, 16-bit wraparound included.
#[derive(Default)]
struct Sequence {
    /// The newest packet's sequence number, timestamp and source.
    last: Option<(u16, u32, u32)>,
    /// After a packet far out of sequence: the number that, arriving next, shows the sender started over.
    restart: Option<u16>,
}

impl Sequence {
    fn arrive(&mut self, seq: u16, timestamp: u32, source: u32) -> Arrival {
        let next = (seq, timestamp, source);
        let lost = match self.last {
            Some((last, at, from)) if from == source => {
                let ahead = seq.wrapping_sub(last);
                if ahead == 0 {
                    // A sender that never numbers its packets still advances its timestamp, and plays.
                    if timestamp == at {
                        return Arrival::Stale;
                    }
                    0
                } else if ahead < MAX_DROPOUT {
                    ahead - 1
                } else if last.wrapping_sub(seq) <= MAX_MISORDER {
                    return Arrival::Stale;
                } else if self.restart == Some(seq) {
                    0
                } else {
                    self.restart = Some(seq.wrapping_add(1));
                    return Arrival::Stale;
                }
            }
            // The first packet, or another stream in the same session.
            _ => 0,
        };
        self.last = Some(next);
        self.restart = None;
        Arrival::Next { lost }
    }
}

/// One talker's decoders, chosen per packet by payload type. PCMU is decoded and interpolated from
/// 8 kHz to the speaker rate; a speaker rate that is no multiple of 8 kHz plays no PCMU.
struct TalkDecoder {
    opus: Option<Box<dyn OpusDecode>>,
    pcmu: Option<crate::resample::Interpolator>,
}

impl TalkDecoder {
    fn new(opus: Option<Box<dyn OpusDecode>>, rate: u32) -> Self {
        Self {
            opus,
            pcmu: crate::resample::Interpolator::new(rate),
        }
    }

    fn decode(&mut self, codec: Codec, payload: &[u8]) -> Option<Vec<i16>> {
        match codec {
            Codec::Opus => self.opus.as_mut()?.decode(payload),
            Codec::Pcmu => {
                let linear: Vec<i16> = payload
                    .iter()
                    .map(|&b| crate::resample::mulaw_to_linear(b))
                    .collect();
                Some(self.pcmu.as_mut()?.push(&linear))
            }
        }
    }
}

impl Talkback {
    /// `decoders` must produce mono samples at `rate`, the speaker's rate.
    pub fn new(decoders: Decoders, rate: u32) -> Arc<Self> {
        Self::with_high_pass(decoders, rate, 0)
    }

    /// As [`Talkback::new`], with every talker high-passed at `high_pass_hz` before its gain control
    /// (see [`super::highpass`]); 0 means no filter.
    pub fn with_high_pass(decoders: Decoders, rate: u32, high_pass_hz: u32) -> Arc<Self> {
        Self::with_codecs(Some(decoders), rate, high_pass_hz)
    }

    /// Native 8 kHz speaker path for a listener offering only G.711 µ-law.
    pub fn pcmu_only() -> Arc<Self> {
        Self::with_codecs(None, crate::resample::PCMU_RATE, 0)
    }

    fn with_codecs(decoders: Option<Decoders>, rate: u32, high_pass_hz: u32) -> Arc<Self> {
        Arc::new(Self {
            decoders,
            rate,
            high_pass_hz,
            mixer: Mutex::new(Mixer::new(rate)),
        })
    }

    fn mixer(&self) -> std::sync::MutexGuard<'_, Mixer> {
        self.mixer.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn is_available(&self) -> bool {
        self.mixer().available
    }

    /// Hold current slots across a speaker restart, dropping audio sent
    /// before or during the interruption.
    pub fn set_available(&self, available: bool) {
        let mut mixer = self.mixer();
        mixer.available = available;
        if !available {
            mixer.next_tick = None;
            for fifo in mixer.talkers.iter_mut().flatten() {
                fifo.samples.clear();
                fifo.playing = false;
                fifo.last_push = None;
            }
            mixer.free_drained();
        }
    }

    /// `None` when the slots are full or no decoder can be created.
    pub fn claim(self: &Arc<Self>) -> Option<TalkLease> {
        let slot = self.mixer().claim()?;
        let decoder = if let Some(make_decoder) = &self.decoders {
            let Some(decoder) = make_decoder() else {
                let _ = self.mixer().release(slot);
                return None;
            };
            Some(decoder)
        } else {
            None
        };
        Some(TalkLease {
            talk: Arc::clone(self),
            slot,
            decoder: TalkDecoder::new(decoder, self.rate),
            filter: super::highpass::HighPass::new(self.rate, self.high_pass_hz),
            gain: TalkGain::default(),
            level: LevelStats::default(),
            refused: 0,
            refused_pt: None,
            sequence: Sequence::default(),
            loss: LossStats::default(),
            opus_frame: 0,
        })
    }

    /// See [`Mixer::set_output_gain_db`].
    pub fn set_output_gain_db(&self, db: i32) {
        self.mixer().set_output_gain_db(db);
    }

    /// Backchannel sessions currently holding a talker slot.
    pub fn talkers(&self) -> usize {
        self.mixer().talkers.iter().flatten().count()
    }

    /// Called by the audio hardware loop at least every 20 ms; it never waits for a network client.
    pub fn next_pcm(&self, now: Instant) -> Option<Vec<i16>> {
        let (block, finished) = {
            let mut mixer = self.mixer();
            (mixer.next(now), mixer.take_finished())
        };
        for stats in finished {
            self.log(stats);
        }
        block
    }

    fn log(&self, s: TalkStats) {
        let ms = |samples: u64| samples * 1000 / u64::from(self.rate);
        eprintln!(
            "talk: session ended received_ms={} played_ms={} underruns={} rebuffers={} overflow_ms={} max_gap_ms={} late={} lost={} concealed={} fec={} decode_failed={} stale={}",
            ms(s.received),
            ms(s.played),
            s.underruns,
            s.rebuffers,
            ms(s.overflow),
            s.max_gap_ms,
            s.late,
            s.loss.lost,
            s.loss.concealed,
            s.loss.fec,
            s.loss.decode_failed,
            s.loss.stale
        );
    }
}

impl TalkLease {
    /// One RTP packet from this talker. Malformed packets and payload types other than Opus (111, 96) and
    /// PCMU (0) are ignored, as are duplicates and packets that arrive after their place has passed.
    ///
    /// Opus packets lost just before this one (up to [`CONCEAL_MAX_MS`]) are filled in first. Lost PCMU is
    /// not: its talkers are wired and lose nothing, G.711 has no concealment of its own, and repeating
    /// the last frame of a voice buzzes more than the splice it would hide.
    pub fn push_rtp(&mut self, packet: &[u8]) {
        let Some((codec, payload)) = rtp_payload(packet) else {
            self.refused += 1;
            self.refused_pt = packet.get(1).map(|b| b & 127);
            return;
        };
        // `rtp_payload` has checked the 12-byte header.
        let word = |at: usize| {
            u32::from_be_bytes([packet[at], packet[at + 1], packet[at + 2], packet[at + 3]])
        };
        let seq = u16::from_be_bytes([packet[2], packet[3]]);
        let Arrival::Next { lost } = self.sequence.arrive(seq, word(4), word(8)) else {
            self.loss.stale += 1;
            return;
        };
        self.loss.lost += u64::from(lost);
        if codec == Codec::Opus {
            self.conceal(usize::from(lost), payload);
        }
        let Some(pcm) = self.decoder.decode(codec, payload) else {
            self.loss.decode_failed += 1;
            return;
        };
        let max = match codec {
            Codec::Opus => speaker_max(self.talk.rate),
            Codec::Pcmu => self.talk.rate as usize * PCMU_MAX_MS / 1000,
        };
        if pcm.is_empty() || pcm.len() > max {
            self.refused += 1;
            self.refused_pt = packet.get(1).map(|b| b & 127);
            return;
        }
        if codec == Codec::Opus {
            if self.opus_frame == 0 {
                self.talk
                    .mixer()
                    .prebuffer_at_least(self.slot, OPUS_PREBUFFER_MS);
            }
            self.opus_frame = pcm.len();
        }
        self.play(pcm, true);
    }

    /// Fills in `lost` Opus packets ahead of `next`, the packet that followed them: the last from the copy
    /// `next` carries of it when it does, the others (and that one otherwise) by the decoder's concealment.
    ///
    /// Each costs the decoder at most what decoding the packet would have, in the time the packet left
    /// free: concealment skips the entropy decoding and the transform and extrapolates the last pitch
    /// period, and a copy is one more speech-layer decode.
    fn conceal(&mut self, lost: usize, next: &[u8]) {
        let frame = self.opus_frame;
        let longest = self.talk.rate as usize * CONCEAL_MAX_MS / 1000;
        if lost == 0 || frame == 0 || lost * frame > longest {
            return;
        }
        for i in 0..lost {
            let Some(decoder) = &mut self.decoder.opus else {
                return;
            };
            let copy = (i + 1 == lost)
                .then(|| decoder.recover(next, frame))
                .flatten();
            let recovered = copy.is_some();
            let Some(pcm) = copy
                .or_else(|| decoder.conceal(frame))
                .filter(|pcm| pcm.len() == frame)
            else {
                return;
            };
            self.loss.concealed += 1;
            self.loss.fec += u64::from(recovered);
            self.play(pcm, false);
        }
    }

    /// Decoded or concealed audio on its way to the mixer: filter, gain, and the level log for audio
    /// that was `heard` from the talker rather than synthesised.
    fn play(&mut self, pcm: Vec<i16>, heard: bool) {
        let before = rms(&pcm);
        let pcm = match &mut self.filter {
            Some(filter) => filter.process(&pcm),
            None => pcm,
        };
        if heard {
            self.level.add(before, rms(&pcm));
        }
        let samples = self.gain.process(&pcm);
        self.talk.mixer().push(self.slot, &samples);
    }
}

/// One talk session's input level, for the log line that says whether a voice arrived and how loud.
#[derive(Default)]
struct LevelStats {
    packets: u64,
    /// Packets the gain control counted as speech (after the filter).
    speech: u64,
    loudest: f32,
    sum_before: f32,
    sum_after: f32,
}

impl LevelStats {
    fn add(&mut self, before: f32, after: f32) {
        self.packets += 1;
        if TalkGain::is_speech(after) {
            self.speech += 1;
        }
        self.loudest = self.loudest.max(before);
        self.sum_before += before * before;
        self.sum_after += after * after;
    }

    fn mean(&self, sum: f32) -> f32 {
        (sum / self.packets as f32).sqrt()
    }
}

fn rms(pcm: &[i16]) -> f32 {
    if pcm.is_empty() {
        return 0.0;
    }
    let sum: f32 = pcm.iter().map(|&s| (f32::from(s) / 32768.0).powi(2)).sum();
    (sum / pcm.len() as f32).sqrt()
}

fn dbfs(v: f32) -> f32 {
    20.0 * v.max(1e-6).log10()
}

impl Drop for TalkLease {
    fn drop(&mut self) {
        if self.refused > 0 {
            eprintln!(
                "talk: refused {} packets (last payload type {:?}): not Opus (111, 96) or PCMU (0), or too long",
                self.refused, self.refused_pt
            );
        }
        if self.level.packets > 0 {
            let l = &self.level;
            eprintln!(
                "talk: input packets={} speech={} loudest_dbfs={:.0} mean_dbfs={:.0} after_filter_dbfs={:.0} gain_db={:.0}",
                l.packets,
                l.speech,
                dbfs(l.loudest),
                dbfs(l.mean(l.sum_before)),
                dbfs(l.mean(l.sum_after)),
                20.0 * self.gain.gain().log10()
            );
        }
        let stats = {
            let mut mixer = self.talk.mixer();
            mixer.report(self.slot, self.loss);
            mixer.release(self.slot)
        };
        if let Some(stats) = stats {
            self.talk.log(stats);
        }
    }
}

/// The payload type ffmpeg gives its Opus output.
const FFMPEG_OPUS_PT: u8 = 96;

/// Static RTP payload type of G.711 µ-law (RFC 3551).
const PCMU_PT: u8 = 0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Codec {
    Opus,
    Pcmu,
}

fn rtp_payload(packet: &[u8]) -> Option<(Codec, &[u8])> {
    // Opus is offered as 111, which WebRTC relays keep; ffmpeg (go2rtc's `ffmpeg:` sources) numbers its
    // Opus output 96 whatever was offered. Recorders talk PCMU, static type 0. Anything else is refused.
    if packet.len() < 12 || packet[0] >> 6 != 2 {
        return None;
    }
    let codec = match packet[1] & 127 {
        PAYLOAD_TYPE | FFMPEG_OPUS_PT => Codec::Opus,
        PCMU_PT => Codec::Pcmu,
        _ => return None,
    };
    let mut start = 12 + usize::from(packet[0] & 15) * 4;
    if packet[0] & 16 != 0 {
        let header = packet.get(start..start + 4)?;
        start += 4 + usize::from(u16::from_be_bytes([header[2], header[3]])) * 4;
    }
    let padding = if packet[0] & 32 != 0 {
        let n = usize::from(*packet.last()?);
        if n == 0 {
            return None;
        }
        n
    } else {
        0
    };
    let payload = packet.get(start..packet.len().checked_sub(padding)?)?;
    Some((codec, payload))
}

#[cfg(test)]
pub(crate) mod fake {
    use super::*;

    /// What the fake codec plays for a concealed packet (× 16).
    pub(crate) const CONCEALED: u8 = 5;
    /// A payload with this first byte does not decode.
    pub(crate) const CORRUPT: u8 = 0;

    /// Fake codec: a payload's first byte becomes 20 ms of that constant level (× 16). A second byte is
    /// the in-band copy of the packet before it, at that level; concealment plays [`CONCEALED`].
    struct Level;
    impl OpusDecode for Level {
        fn decode(&mut self, payload: &[u8]) -> Option<Vec<i16>> {
            let level = *payload.first().filter(|&&level| level != CORRUPT)?;
            Some(vec![i16::from(level) * 16; 320])
        }
        fn conceal(&mut self, samples: usize) -> Option<Vec<i16>> {
            Some(vec![i16::from(CONCEALED) * 16; samples])
        }
        fn recover(&mut self, next: &[u8], samples: usize) -> Option<Vec<i16>> {
            Some(vec![i16::from(*next.get(1)?) * 16; samples])
        }
    }

    /// 16 kHz, the Mi 360 speaker rate.
    pub(crate) fn talkback() -> Arc<Talkback> {
        Talkback::new(
            Box::new(|| Some(Box::new(Level) as Box<dyn OpusDecode>)),
            16_000,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fake::talkback as fake_talkback;

    /// 20 ms at 16 kHz.
    const F: usize = 320;

    /// Opus packet number `seq` of a talker, 20 ms (960 ticks of the 48 kHz RTP clock) after the one before.
    fn rtp(seq: u16, level: u8) -> Vec<u8> {
        let mut packet = vec![0x80, PAYLOAD_TYPE];
        packet.extend(seq.to_be_bytes());
        packet.extend((u32::from(seq) * 960).to_be_bytes());
        packet.extend([1, 2, 3, 4, level]);
        packet
    }

    /// As [`rtp`], carrying an in-band copy of the packet before it at `copy`.
    fn rtp_with_copy(seq: u16, level: u8, copy: u8) -> Vec<u8> {
        let mut packet = rtp(seq, level);
        packet.push(copy);
        packet
    }

    /// Everything the talker's buffer holds, as the fake codec's level of each 20 ms frame. Levels up to 6
    /// are below the gain control's speech gate, so they pass at unity and read back exactly.
    fn buffered(talk: &Talkback, lease: &TalkLease) -> Vec<u8> {
        let mixer = talk.mixer();
        let samples = &mixer.talkers[lease.slot].as_ref().unwrap().samples;
        samples
            .iter()
            .step_by(F)
            .map(|s| (s * 32768.0 / 16.0).round() as u8)
            .collect()
    }

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn a_sender_slower_than_the_output_clock_never_runs_dry() {
        // The sender delivers 0.5 % less than real time: without stretching, a 100 ms cushion runs dry
        // within 20 s; with 1 % stretching below half of it, it holds.
        let mut mixer = Mixer::new(16_000);
        let t0 = Instant::now();
        let a = mixer.claim().unwrap();
        let mut sent = 0f64;
        let mut t = Duration::ZERO;
        let mut next = t0;
        while t < Duration::from_secs(60) {
            let due = t.as_secs_f64() * 16_000.0 * 0.995;
            while sent + F as f64 <= due + 7.0 * F as f64 {
                mixer.push_at(a, &[0.1; F], t0 + t);
                sent += F as f64;
            }
            while next <= t0 + t {
                if mixer.next(t0 + t).is_none() {
                    break;
                }
                next += ms(20);
            }
            t += ms(5);
        }
        let stats = mixer.talkers[a].as_ref().unwrap().stats;
        assert!(stats.played > 16_000 * 59, "{stats:?}");
        assert_eq!(stats.rebuffers, 0, "{stats:?}");
        assert_eq!(stats.underruns, 0, "{stats:?}");
    }

    #[test]
    fn a_talker_that_ran_dry_buffers_40_ms_more_before_it_rejoins() {
        let mut mixer = Mixer::with_buffers(16_000, 40, 800);
        let t0 = Instant::now();
        let a = mixer.claim().unwrap();
        mixer.push_at(a, &[0.1; 2 * F], t0);
        assert!(mixer.next(t0).is_some());
        assert!(
            mixer.next(t0 + ms(20)).is_some(),
            "this block empties the buffer: a rebuffer"
        );
        mixer.push_at(a, &[0.1; 2 * F], t0 + ms(30));
        assert!(mixer.next(t0 + ms(40)).is_none(), "40 ms no longer rejoins");
        mixer.push_at(a, &[0.1; 2 * F], t0 + ms(50));
        assert!(mixer.next(t0 + ms(60)).is_some(), "80 ms does");
    }

    #[test]
    fn a_single_talker_plays_after_the_prebuffer_at_real_time_cadence() {
        let mut mixer = Mixer::with_buffers(16_000, 40, 100);
        let t0 = Instant::now();
        let a = mixer.claim().unwrap();
        mixer.push(a, &[0.1; F]);
        assert!(mixer.next(t0).is_none(), "20 ms is below the prebuffer");
        mixer.push(a, &[0.1; F]);
        mixer.push(a, &[0.1; F]);
        let first = mixer.next(t0).unwrap();
        assert_eq!(first.len(), F);
        assert!((f32::from(first[100]) / 32768.0 - 0.1).abs() < 1e-3);
        assert!(
            mixer.next(t0 + ms(5)).is_none(),
            "the next block is due 20 ms later"
        );
        assert!(mixer.next(t0 + ms(20)).is_some());
        assert!(mixer.next(t0 + ms(40)).is_some());
        assert!(
            mixer.next(t0 + ms(60)).is_none(),
            "all buffered audio played"
        );
    }

    #[test]
    fn two_talkers_are_summed_not_played_one_after_another() {
        let mut mixer = Mixer::with_buffers(16_000, 40, 100);
        let t0 = Instant::now();
        let (a, b) = (mixer.claim().unwrap(), mixer.claim().unwrap());
        for _ in 0..3 {
            mixer.push(a, &[0.1; F]);
            mixer.push(b, &[0.2; F]);
        }
        let mut blocks = 0;
        for tick in 0..10 {
            if let Some(block) = mixer.next(t0 + ms(20 * tick)) {
                assert!((f32::from(block[100]) / 32768.0 - 0.3).abs() < 1e-3);
                blocks += 1;
            }
        }
        assert_eq!(blocks, 3, "60 ms from each talker is 60 ms of output");
    }

    #[test]
    fn speaker_gain_cannot_bypass_the_final_limiter() {
        for db in [0, 6, 18] {
            let mut mixer = Mixer::with_buffers(16_000, 40, 100);
            mixer.set_output_gain_db(db);
            let slot = mixer.claim().unwrap();
            mixer.push(slot, &[0.8; 640]);
            let block = mixer.next(Instant::now()).unwrap();
            assert!(block.iter().all(|&v| v.unsigned_abs() <= 29200), "{db} dB");
        }
        let mut mixer = Mixer::with_buffers(16_000, 40, 100);
        mixer.set_output_gain_db(-6);
        let slot = mixer.claim().unwrap();
        mixer.push(slot, &[0.1; 640]);
        let block = mixer.next(Instant::now()).unwrap();
        assert!((f32::from(block[100]) / 32768.0 - 0.05012).abs() < 0.001);
    }

    #[test]
    fn the_sum_is_limited_below_full_scale() {
        let mut mixer = Mixer::with_buffers(16_000, 40, 100);
        let t0 = Instant::now();
        let (a, b) = (mixer.claim().unwrap(), mixer.claim().unwrap());
        mixer.push(a, &[0.8; 640]);
        mixer.push(b, &[0.8; 640]);
        let block = mixer.next(t0).unwrap();
        assert!(block.iter().all(|&s| f32::from(s).abs() / 32768.0 <= 0.892));
    }

    #[test]
    fn a_late_talker_buffers_before_it_joins_and_underruns_are_silent() {
        let mut mixer = Mixer::with_buffers(16_000, 40, 100);
        let t0 = Instant::now();
        let (a, b) = (mixer.claim().unwrap(), mixer.claim().unwrap());
        mixer.push(a, &[0.1; 1280]);
        mixer.push(b, &[0.2; F]);
        let block = mixer.next(t0).unwrap();
        assert!(
            (f32::from(block[100]) / 32768.0 - 0.1).abs() < 1e-3,
            "b is still buffering"
        );
        mixer.push(b, &[0.2; F]);
        let block = mixer.next(t0 + ms(20)).unwrap();
        assert!((f32::from(block[100]) / 32768.0 - 0.3).abs() < 1e-3);
        let mut solo = Mixer::with_buffers(16_000, 40, 100);
        let c = solo.claim().unwrap();
        // A packet longer than the prebuffer buffers more; with nothing after it, it plays out once the
        // talker has been quiet for a prebuffer's length (not when the session closes, seconds later).
        solo.push_at(c, &[0.1; 740], t0);
        assert!(
            solo.next(t0).is_none(),
            "a long packet buffers beyond the base prebuffer"
        );
        assert!(solo.next(t0 + ms(40)).is_some());
        assert!(solo.next(t0 + ms(60)).is_some());
        let block = solo.next(t0 + ms(80)).unwrap();
        assert!((f32::from(block[0]) / 32768.0 - 0.1).abs() < 1e-3);
        assert_eq!(block[200], 0, "a's underrun is zero-filled");
    }

    #[test]
    fn latency_is_capped_and_a_stalled_clock_restarts_without_a_burst() {
        let mut mixer = Mixer::with_buffers(16_000, 40, 100);
        let t0 = Instant::now();
        let a = mixer.claim().unwrap();
        for _ in 0..20 {
            mixer.push(a, &[0.1; F]);
        }
        let mut blocks = 0;
        while mixer.next(t0 + ms(20 * blocks)).is_some() {
            blocks += 1;
        }
        assert_eq!(blocks, 5, "only the newest 100 ms remain");
        for _ in 0..5 {
            mixer.push(a, &[0.1; F]);
        }
        let late = t0 + ms(1000);
        assert!(mixer.next(late).is_some());
        assert!(
            mixer.next(late).is_none(),
            "no catch-up burst after a stall"
        );
    }

    #[test]
    fn at_most_four_talk_and_a_closed_session_plays_out_then_frees_its_slot() {
        let talk = fake_talkback();
        let mut leases: Vec<_> = (0..MAX_TALKERS).map(|_| talk.claim().unwrap()).collect();
        assert!(talk.claim().is_none());
        assert_eq!(talk.talkers(), MAX_TALKERS);
        for seq in 0..6 {
            leases[0].push_rtp(&rtp(seq, 100));
        }
        drop(leases.remove(0));
        assert_eq!(talk.talkers(), MAX_TALKERS, "its last 120 ms still play");
        let t0 = Instant::now() + Duration::from_secs(1);
        let played = (0..10)
            .filter_map(|i| talk.next_pcm(t0 + ms(20 * i)))
            .count();
        assert_eq!(played, 6, "nothing it sent is cut off");
        assert_eq!(talk.talkers(), MAX_TALKERS - 1);
        assert!(talk.claim().is_some());
    }

    #[test]
    fn rtp_from_a_talker_reaches_the_speaker_with_gain() {
        let talk = fake_talkback();
        let mut lease = talk.claim().unwrap();
        for seq in 0..10 {
            lease.push_rtp(&rtp(seq, 100));
        }
        assert!(
            talk.next_pcm(Instant::now()).is_none(),
            "the talker is still within its 220 ms buffer (an Opus talker's 180 ms plus the 40 ms lead)"
        );
        lease.push_rtp(&rtp(10, 100));
        let pcm = talk.next_pcm(Instant::now()).unwrap();
        assert_eq!(pcm.len(), F);
        assert!(pcm[319] > 1600, "the gain raises a quiet talker");
    }

    #[test]
    fn a_lost_opus_packet_is_concealed_in_its_place() {
        let talk = fake_talkback();
        let mut lease = talk.claim().unwrap();
        lease.push_rtp(&rtp(7, 1));
        lease.push_rtp(&rtp(8, 2));
        lease.push_rtp(&rtp(10, 3)); // 9 never came
        assert_eq!(buffered(&talk, &lease), [1, 2, fake::CONCEALED, 3]);
        assert_eq!(
            lease.loss,
            LossStats {
                lost: 1,
                concealed: 1,
                ..LossStats::default()
            }
        );
    }

    #[test]
    fn the_last_lost_packet_comes_from_the_copy_in_the_next_one_when_it_carries_one() {
        let talk = fake_talkback();
        let mut lease = talk.claim().unwrap();
        lease.push_rtp(&rtp(0, 1));
        lease.push_rtp(&rtp_with_copy(2, 3, 2)); // 1 lost, and carried again by 2
        assert_eq!(buffered(&talk, &lease), [1, 2, 3]);
        // Three lost: the copy is of the last one only, the two before it are concealed.
        lease.push_rtp(&rtp_with_copy(6, 4, 6));
        assert_eq!(
            buffered(&talk, &lease),
            [1, 2, 3, fake::CONCEALED, fake::CONCEALED, 6, 4]
        );
        assert_eq!(
            lease.loss,
            LossStats {
                lost: 4,
                concealed: 4,
                fec: 2,
                ..LossStats::default()
            }
        );
    }

    #[test]
    fn a_loss_across_the_sequence_wraparound_is_one_packet_not_65_535() {
        let talk = fake_talkback();
        let mut lease = talk.claim().unwrap();
        lease.push_rtp(&rtp(65_534, 1));
        lease.push_rtp(&rtp(65_535, 2));
        lease.push_rtp(&rtp(0, 3));
        lease.push_rtp(&rtp(2, 4)); // 1 never came
        assert_eq!(buffered(&talk, &lease), [1, 2, 3, fake::CONCEALED, 4]);
        lease.push_rtp(&rtp(65_535, 2)); // and an old one from before the wrap is still old
        assert_eq!(buffered(&talk, &lease).len(), 5);
        assert_eq!((lease.loss.lost, lease.loss.stale), (1, 1));
    }

    #[test]
    fn duplicates_and_packets_that_arrive_after_their_place_are_not_played() {
        let talk = fake_talkback();
        let mut lease = talk.claim().unwrap();
        lease.push_rtp(&rtp(10, 1));
        lease.push_rtp(&rtp(10, 1)); // sent twice
        lease.push_rtp(&rtp(12, 3)); // 11 is late: concealed
        lease.push_rtp(&rtp(11, 2)); // and not played out of order when it does come
        lease.push_rtp(&rtp(13, 4));
        assert_eq!(buffered(&talk, &lease), [1, fake::CONCEALED, 3, 4]);
        assert_eq!(
            lease.loss,
            LossStats {
                lost: 1,
                concealed: 1,
                stale: 2,
                ..LossStats::default()
            }
        );
    }

    #[test]
    fn a_gap_longer_than_100_ms_is_a_pause_and_nothing_is_synthesised() {
        let talk = fake_talkback();
        let mut lease = talk.claim().unwrap();
        lease.push_rtp(&rtp(0, 1));
        lease.push_rtp(&rtp(6, 2)); // five lost, 100 ms: the longest run filled in
        assert_eq!(buffered(&talk, &lease).len(), 7);
        lease.push_rtp(&rtp_with_copy(13, 3, 6)); // six lost: none, not even from the copy
        assert_eq!(buffered(&talk, &lease).len(), 8);
        assert_eq!(
            lease.loss,
            LossStats {
                lost: 11,
                concealed: 5,
                ..LossStats::default()
            }
        );
    }

    #[test]
    fn a_loss_before_the_first_packet_or_in_pcmu_is_counted_and_not_synthesised() {
        let talk = fake_talkback();
        let mut lease = talk.claim().unwrap();
        let pcmu = |seq: u8| {
            let mut packet = vec![0x80, 0, 0, seq, 0, 0, 0, seq, 1, 2, 3, 4];
            packet.extend([0xff; 160]);
            packet
        };
        lease.push_rtp(&pcmu(0));
        lease.push_rtp(&pcmu(2));
        // The Opus packet length is not known yet either: nothing to conceal the first loss with.
        lease.push_rtp(&rtp(4, 1));
        assert_eq!(buffered(&talk, &lease).len(), 3);
        assert_eq!((lease.loss.lost, lease.loss.concealed), (2, 0));
    }

    #[test]
    fn a_native_pcmu_speaker_accepts_pcmu_without_an_opus_decoder() {
        let talk = Talkback::pcmu_only();
        let mut lease = talk.claim().unwrap();
        lease.push_rtp(&rtp(0, 1));
        assert_eq!(lease.loss.decode_failed, 1);
        let mut packet = vec![0x80, 0, 0, 1, 0, 0, 0, 1, 1, 2, 3, 4];
        packet.extend([0xb0; 320]);
        lease.push_rtp(&packet);
        let pcm = talk
            .next_pcm(Instant::now() + Duration::from_secs(1))
            .unwrap();
        assert_eq!(pcm.len(), 160);
        assert!(pcm.iter().any(|&sample| sample != 0));
    }

    #[test]
    fn speaker_recovery_plays_fresh_pcm_without_replaying_queued_speech() {
        let talk = Talkback::pcmu_only();
        let mut lease = talk.claim().unwrap();
        let pcmu = |seq| {
            let mut packet = vec![0x80, 0, 0, seq, 0, 0, 0, seq, 1, 2, 3, 4];
            packet.extend([0xb0; 320]);
            packet
        };
        lease.push_rtp(&pcmu(0));
        talk.set_available(false);
        lease.push_rtp(&pcmu(1));
        talk.set_available(true);
        let now = Instant::now() + ms(1000);
        assert!(talk.next_pcm(now).is_none());

        lease.push_rtp(&pcmu(2));
        let pcm = talk.next_pcm(now + ms(20)).unwrap();
        assert!(pcm.iter().any(|&sample| sample != 0));
    }

    #[test]
    fn a_sender_that_starts_over_is_followed_from_its_second_packet() {
        let mut sequence = Sequence::default();
        assert_eq!(sequence.arrive(40_000, 0, 1), Arrival::Next { lost: 0 });
        // Far behind: one such packet is a stray, the next in its own sequence is a restart.
        assert_eq!(sequence.arrive(100, 960, 1), Arrival::Stale);
        assert_eq!(sequence.arrive(101, 1920, 1), Arrival::Next { lost: 0 });
        assert_eq!(sequence.arrive(103, 3840, 1), Arrival::Next { lost: 1 });
        // Another stream in the session starts its own sequence at once.
        assert_eq!(sequence.arrive(9, 0, 2), Arrival::Next { lost: 0 });
        // A sender that never numbers its packets is played as long as its timestamp moves.
        assert_eq!(sequence.arrive(9, 960, 2), Arrival::Next { lost: 0 });
        assert_eq!(sequence.arrive(9, 960, 2), Arrival::Stale);
    }

    #[test]
    fn a_packet_that_does_not_decode_is_counted_and_the_session_log_carries_the_loss() {
        let talk = fake_talkback();
        let mut lease = talk.claim().unwrap();
        lease.push_rtp(&rtp(0, 1));
        lease.push_rtp(&rtp(1, fake::CORRUPT));
        lease.push_rtp(&rtp_with_copy(3, 2, 6));
        let expected = LossStats {
            lost: 1,
            concealed: 1,
            fec: 1,
            decode_failed: 1,
            stale: 0,
        };
        assert_eq!(lease.loss, expected);
        // The closed session's stats, logged once its audio has played, carry the lease's counters.
        drop(lease);
        let t0 = Instant::now() + Duration::from_secs(1);
        let mut finished = Vec::new();
        for tick in 0..5 {
            let mut mixer = talk.mixer();
            mixer.next(t0 + ms(20 * tick));
            finished.extend(mixer.take_finished());
        }
        assert_eq!(finished.len(), 1);
        assert_eq!(finished[0].loss, expected);
        assert_eq!(finished[0].received, 3 * F as u64);
    }

    #[test]
    fn an_opus_talker_buffers_180_ms_and_a_pcmu_talker_100_ms() {
        let mut mixer = Mixer::with_buffers(16_000, 100, 800);
        let t0 = Instant::now();
        let (opus, pcmu) = (mixer.claim().unwrap(), mixer.claim().unwrap());
        mixer.prebuffer_at_least(opus, OPUS_PREBUFFER_MS);
        mixer.push_at(opus, &[0.1; 8 * F], t0);
        mixer.push_at(pcmu, &[0.2; 5 * F], t0);
        let block = mixer.next(t0).unwrap();
        assert!(
            (f32::from(block[100]) / 32768.0 - 0.2).abs() < 1e-3,
            "160 ms of Opus is still buffering, 100 ms of PCMU plays"
        );
        mixer.push_at(opus, &[0.1; F], t0);
        let block = mixer.next(t0 + ms(20)).unwrap();
        assert!((f32::from(block[100]) / 32768.0 - 0.3).abs() < 1e-3);
    }

    #[test]
    fn a_buffer_that_runs_dry_fades_out_and_the_talker_fades_back_in() {
        let mut mixer = Mixer::with_buffers(16_000, 40, 800);
        let t0 = Instant::now();
        let a = mixer.claim().unwrap();
        mixer.push_at(a, &[0.5; 2 * F], t0);
        let full = mixer.next(t0).unwrap();
        assert!(
            full.iter().all(|&s| s > 16_000),
            "no fade while audio follows"
        );
        // The last buffered block ends in a 5 ms (80-sample) ramp to silence, not a step.
        let last = mixer.next(t0 + ms(20)).unwrap();
        assert!(last[..F - 80].iter().all(|&s| s > 16_000));
        assert!(last[F - 80..].windows(2).all(|w| w[1] < w[0]));
        assert!(last[F - 1] < 300, "{}", last[F - 1]);
        // Rejoining (after 80 ms: it ran dry once), it ramps up over the same 5 ms.
        for _ in 0..5 {
            mixer.push_at(a, &[0.5; F], t0 + ms(40));
        }
        let back = mixer.next(t0 + ms(40)).unwrap();
        assert_eq!(back[0], 0);
        assert!(back[..80].windows(2).all(|w| w[1] > w[0]));
        assert!(back[80..].iter().all(|&s| s > 16_000));
        assert!(mixer.next(t0 + ms(60)).unwrap().iter().all(|&s| s > 16_000));
    }

    #[test]
    fn malformed_rtp_and_other_payload_types_never_reach_the_speaker() {
        let talk = fake_talkback();
        let mut lease = talk.claim().unwrap();
        for packet in [
            vec![],
            vec![0x80, PAYLOAD_TYPE, 0, 0],
            vec![0x80, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff], // PCMA
            vec![0x90, PAYLOAD_TYPE, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff], // short extension
            vec![0xa0, PAYLOAD_TYPE, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 100], // excessive padding
            vec![0x40, PAYLOAD_TYPE, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1], // RTP v1
        ] {
            for _ in 0..6 {
                lease.push_rtp(&packet);
            }
        }
        assert!(talk.next_pcm(Instant::now()).is_none());
        let csrc_ext_padding = [
            0xb1,
            PAYLOAD_TYPE,
            0,
            1,
            0,
            0,
            0,
            0,
            1,
            2,
            3,
            4,
            9,
            8,
            7,
            6,
            0xbe,
            0xde,
            0,
            1,
            1,
            2,
            3,
            4,
            100,
            0,
            2,
        ];
        assert_eq!(
            rtp_payload(&csrc_ext_padding),
            Some((Codec::Opus, &[100][..]))
        );
        // ffmpeg numbers the same Opus track 96; other dynamic types are not ours.
        assert_eq!(
            rtp_payload(&[0x80, 96, 0, 1, 0, 0, 0, 0, 1, 2, 3, 4, 7]),
            Some((Codec::Opus, &[7][..]))
        );
        assert_eq!(
            rtp_payload(&[0x80, 0, 0, 1, 0, 0, 0, 0, 1, 2, 3, 4, 7]),
            Some((Codec::Pcmu, &[7][..]))
        );
        assert_eq!(
            rtp_payload(&[0x80, 97, 0, 1, 0, 0, 0, 0, 1, 2, 3, 4, 7]),
            None
        );
    }

    #[test]
    fn a_pcmu_talker_is_interpolated_to_the_speaker_rate_and_mixed_like_opus() {
        let talk = fake_talkback();
        let mut lease = talk.claim().unwrap();
        // 20 ms of a loud 1 kHz µ-law tone (8 samples per period at 8 kHz).
        let tone: Vec<u8> = (0..160)
            .map(|i| {
                let x = (12_000.0 * (std::f64::consts::PI * i as f64 / 4.0).sin()) as i16;
                crate::microphone::encode_pcm8k_mono(&[x]).unwrap()[0]
            })
            .collect();
        for seq in 0..6u8 {
            let mut packet = vec![0x80, 0, 0, seq, 0, 0, 0, seq, 1, 2, 3, 4];
            packet.extend(&tone);
            lease.push_rtp(&packet);
        }
        assert!(talk.next_pcm(Instant::now()).is_none());
        let mut packet = vec![0x80, 0, 0, 6, 0, 0, 0, 6, 1, 2, 3, 4];
        packet.extend(&tone);
        lease.push_rtp(&packet);
        // A PCMU talker joins after its 100 ms buffer plus the 40 ms lead: seven packets.
        let pcm = talk.next_pcm(Instant::now()).unwrap();
        assert_eq!(pcm.len(), F, "8 kHz in, 20 ms at the 16 kHz speaker out");
        let peak = pcm.iter().map(|s| s.unsigned_abs()).max().unwrap();
        assert!(peak > 4000, "the tone reaches the speaker: {peak}");
    }

    #[test]
    fn a_48_khz_speaker_gets_960_sample_blocks_once_its_buffer_fills() {
        let mut mixer = Mixer::with_buffers(48_000, 40, 100);
        let t0 = Instant::now();
        let a = mixer.claim().unwrap();
        mixer.push(a, &[0.1; 960]);
        assert!(mixer.next(t0).is_none());
        mixer.push(a, &[0.1; 960]);
        assert_eq!(mixer.next(t0).unwrap().len(), 960);
    }

    #[test]
    fn a_burst_starts_40_ms_ahead_so_the_hardware_queue_has_a_lead() {
        let mut mixer = Mixer::new(16_000);
        let t0 = Instant::now() + Duration::from_secs(1);
        let a = mixer.claim().unwrap();
        mixer.push(a, &[0.1; 1600]);
        let at_once = std::iter::from_fn(|| mixer.next(t0)).count();
        assert_eq!(at_once, 3, "the due block plus 40 ms of lead");
        assert!(mixer.next(t0 + Duration::from_millis(19)).is_none());
        assert!(mixer.next(t0 + Duration::from_millis(20)).is_some());
    }
}
