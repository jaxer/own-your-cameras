//! PCM rings exposed by the stock GK7101 audio driver.
use super::goke::{open_device, verified_stock_file};
use super::speaker::{PERIOD, SAMPLES, SpeakerQueue, TAIL_FRAMES};
use super::streaming::{join_worker, spawn_worker};
use crate::STOP;
use crate::controls::AudioLevels;
use camera_transport::microphone::{Format, encode_pcm8k_mono};
use camera_transport::rtsp::{audio::AudioHub, highpass::HighPass, talk::Talkback};
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

const RATE: u32 = 8_000;
const SAMPLE_BYTES: usize = size_of::<i16>();
const MICROPHONE_SAMPLES: usize = 160;
const MICROPHONE_PERIOD: Duration = Duration::from_millis(20);
const MICROPHONE_HIGH_PASS_HZ: u32 = 160;
const SPEAKER_CHANNELS: usize = 2;
const SPEAKER_DMA_SAMPLES: usize = SAMPLES * SPEAKER_CHANNELS;
const STARTUP_TIMEOUT: Duration = Duration::from_secs(2);
const RETRY_DELAY: Duration = Duration::from_secs(2);
const RETRY_POLL: Duration = Duration::from_millis(50);
const FRAME_BYTES: usize = SAMPLES * SAMPLE_BYTES;
const RING_FRAMES: usize = 50;
const STOCK_SOUND: &str = "/npc/sound/di.pcm";
const STOCK_SOUND_SHA256: &str = "28b0414cf14d08466d6c7aec509d485fbb04365a06bb3a7532c7293476fbba15";
const AUDIO_SHA256: &str = "66d16c30ae71dbb0e1e01fe712ecb1c45fe48fb0de5fa90faf2b6349d57ff825";

const ALLOCATE_RING: u32 = 0x5930;
const REGISTER_RING: u32 = 0x4004_5932;
const SET_INPUT_GAIN: u32 = 0x4004_5902;
const INPUT_GAIN: u32 = 61;
const SET_OUTPUT_GAIN: u32 = 0x4004_5917;
const OUTPUT_GAIN: u32 = 185;

struct AudioPort {
    path: &'static str,
    sound_mode: u32,
    configure: u32,
    start: u32,
    stop: u32,
    frame: u32,
}

const MICROPHONE: AudioPort = AudioPort {
    path: "/dev/ai_dev",
    sound_mode: 4, // Single input on the T821-B0.
    configure: 0x4004_5900,
    start: 0x5904,
    stop: 0x5905,
    frame: 0x8004_5906,
};

const SPEAKER: AudioPort = AudioPort {
    path: "/dev/ao_dev",
    sound_mode: 3, // Interleaved stereo DMA, even with one physical speaker.
    configure: 0x4004_5910,
    start: 0x5912,
    stop: 0x5913,
    frame: 0x4004_5914,
};

struct PcmRing<const FRAME_SAMPLES: usize> {
    file: File,
    port: AudioPort,
    mapping: Option<NonNull<u8>>,
    running: bool,
}

impl<const FRAME_SAMPLES: usize> PcmRing<FRAME_SAMPLES> {
    const FRAME_BYTES: usize = FRAME_SAMPLES * SAMPLE_BYTES;
    const RING_BYTES: usize = RING_FRAMES * Self::FRAME_BYTES;

    fn open(port: AudioPort) -> io::Result<Self> {
        let file = open_device(port.path, libc::O_NONBLOCK)?;
        // SAFETY: File owns the open descriptor throughout the lock request.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut ring = Self {
            file,
            port,
            mapping: None,
            running: false,
        };
        let config = [
            RATE,
            i16::BITS,
            ring.port.sound_mode,
            FRAME_SAMPLES as u32,
            RING_FRAMES as u32,
        ];
        ring.request(ring.port.configure, config.as_ptr() as usize)?;
        ring.request(ALLOCATE_RING, 0)?;
        // SAFETY: The pinned driver allocated exactly RING_BYTES at offset zero.
        let mapping = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                Self::RING_BYTES,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                ring.file.as_raw_fd(),
                0,
            )
        };
        if mapping == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let Some(mapping) = NonNull::new(mapping.cast::<u8>()) else {
            // SAFETY: The successful mapping is still owned here, even at address zero.
            unsafe { libc::munmap(mapping, Self::RING_BYTES) };
            return Err(io::Error::other("invalid PCM mapping address"));
        };
        ring.mapping = Some(mapping);
        let address = mapping.as_ptr() as usize;
        ring.request(REGISTER_RING, &raw const address as usize)?;
        ring.running = true;
        ring.request(ring.port.start, 0)?;
        Ok(ring)
    }

    fn request(&self, command: u32, argument: usize) -> io::Result<()> {
        // SAFETY: Each private caller supplies the pinned request layout or zero.
        // Pointer arguments remain live through the synchronous ioctl.
        let result = unsafe { libc::ioctl(self.file.as_raw_fd(), command as _, argument) };
        if result < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn frame(&mut self, wait: bool) -> io::Result<NonNull<i16>> {
        let mut descriptor = [0u32; 8];
        let mut request = [descriptor.as_mut_ptr() as usize, usize::from(wait), 0];
        self.request(self.port.frame, request.as_mut_ptr() as usize)?;

        let base = self.mapping.expect("a running PCM ring has a mapping");
        let offset = (descriptor[2] as usize).checked_sub(base.as_ptr() as usize);
        let Some(offset) = offset.filter(|offset| {
            *offset <= Self::RING_BYTES - Self::FRAME_BYTES && offset % Self::FRAME_BYTES == 0
        }) else {
            return Err(io::Error::other("PCM frame lies outside the mapped ring"));
        };
        if descriptor[0] != i16::BITS || descriptor[1] != self.port.sound_mode {
            return Err(io::Error::other("Goke driver changed the PCM format"));
        }
        // SAFETY: The validated offset starts an aligned frame inside the live mapping.
        Ok(unsafe { base.add(offset).cast() })
    }
}

impl PcmRing<MICROPHONE_SAMPLES> {
    fn open_microphone() -> io::Result<Self> {
        let microphone = Self::open(MICROPHONE)?;
        // Stock applies the T821-B0 input gain after starting the ADC.
        let gain = INPUT_GAIN;
        microphone.request(SET_INPUT_GAIN, &raw const gain as usize)?;
        Ok(microphone)
    }

    fn capture(&mut self, samples: &mut [i16; MICROPHONE_SAMPLES]) -> io::Result<bool> {
        let frame = match self.frame(false) {
            Ok(frame) => frame,
            Err(error) if matches!(error.raw_os_error(), Some(libc::EAGAIN | libc::EBUSY)) => {
                return Ok(false);
            }
            Err(error) => return Err(error),
        };
        // SAFETY: The driver returned a complete input slot and the destination is a separate array.
        unsafe {
            std::ptr::copy_nonoverlapping(frame.as_ptr(), samples.as_mut_ptr(), MICROPHONE_SAMPLES);
        }
        Ok(true)
    }
}

impl PcmRing<SPEAKER_DMA_SAMPLES> {
    fn play(&mut self, samples: &[i16; SAMPLES], wait: bool) -> io::Result<()> {
        let mut interleaved = [0; SPEAKER_DMA_SAMPLES];
        for (pair, sample) in interleaved.chunks_exact_mut(SPEAKER_CHANNELS).zip(samples) {
            pair.fill(*sample);
        }
        let frame = self.frame(wait)?;
        // SAFETY: The reserved output slot fits the separate interleaved array.
        unsafe {
            std::ptr::copy_nonoverlapping(
                interleaved.as_ptr(),
                frame.as_ptr(),
                SPEAKER_DMA_SAMPLES,
            );
        }
        Ok(())
    }

    fn open_speaker() -> io::Result<Self> {
        let speaker = Self::open(SPEAKER)?;
        let gain = OUTPUT_GAIN;
        speaker.request(SET_OUTPUT_GAIN, &raw const gain as usize)?;
        Ok(speaker)
    }
}

impl<const FRAME_SAMPLES: usize> Drop for PcmRing<FRAME_SAMPLES> {
    fn drop(&mut self) {
        if self.running {
            let _ = self.request(self.port.stop, 0);
        }
        if let Some(mapping) = self.mapping {
            // SAFETY: This ring owns the original mapping and has asked DMA to stop.
            unsafe { libc::munmap(mapping.as_ptr().cast(), Self::RING_BYTES) };
        }
        // Closing the device stops DMA and releases ring storage, including if
        // a start or stop request failed partway through.
    }
}

pub(super) struct Workers {
    pub microphone: Arc<AudioHub>,
    pub talk: Arc<Talkback>,
    threads: Vec<thread::JoinHandle<io::Result<()>>>,
}

impl Workers {
    pub fn start(levels: Arc<AudioLevels>, started: Instant) -> Self {
        let microphone = AudioHub::with_format(Format::Pcmu8k);
        let talk = Talkback::pcmu_only();
        microphone.set_available(false);
        talk.set_available(false);
        let mut threads = Vec::new();
        if let Err(error) = verify_audio_driver() {
            eprintln!("dg-myq: audio driver unavailable: {error}");
        } else {
            let input = Arc::clone(&microphone);
            let input_levels = Arc::clone(&levels);
            let input_worker = spawn_worker("microphone", move || {
                retry_audio(
                    "microphone",
                    |available| input.set_available(available),
                    |ready| stream_microphone(&input, &input_levels, started, ready),
                );
                Ok(())
            });
            let output = Arc::clone(&talk);
            let output_worker = spawn_worker("speaker", move || {
                retry_audio(
                    "speaker",
                    |available| output.set_available(available),
                    |ready| stream_speaker(&output, &levels, ready),
                );
                Ok(())
            });
            for (name, worker) in [("microphone", input_worker), ("speaker", output_worker)] {
                match worker {
                    Ok(worker) => threads.push(worker),
                    Err(error) => eprintln!("dg-myq: start {name}: {error}"),
                }
            }
        }
        Self {
            microphone,
            talk,
            threads,
        }
    }

    pub fn join(self) {
        for worker in self.threads {
            let name = worker.thread().name().unwrap_or("audio").to_owned();
            if let Err(error) = join_worker(worker, &name) {
                eprintln!("dg-myq: {name}: {error}");
            }
        }
    }
}

fn verify_audio_driver() -> io::Result<()> {
    verified_stock_file("/patch/lib/audio.ko", 16220, AUDIO_SHA256).map(|_| ())
}

fn retry_audio(
    name: &str,
    set_available: impl Fn(bool),
    run: impl Fn(&mut dyn FnMut()) -> io::Result<()>,
) {
    let mut reported = false;
    while !STOP.load(Ordering::Relaxed) {
        let mut opened = false;
        let result = run(&mut || {
            opened = true;
            set_available(true);
        });
        set_available(false);
        if let Err(error) = result
            && (opened || !reported)
        {
            eprintln!("dg-myq: {name}: {error}");
            reported = true;
        }
        let retry = Instant::now() + RETRY_DELAY;
        while !STOP.load(Ordering::Relaxed) && Instant::now() < retry {
            thread::sleep(RETRY_POLL);
        }
    }
}

/// The native 8 kHz input delivers one 20 ms RTP packet per driver frame.
fn stream_microphone(
    output: &AudioHub,
    levels: &AudioLevels,
    started: Instant,
    ready: &mut dyn FnMut(),
) -> io::Result<()> {
    let mut microphone = PcmRing::open_microphone()?;
    let mut microphone_frame = [0; MICROPHONE_SAMPLES];
    let mut high_pass = HighPass::new(RATE, MICROPHONE_HIGH_PASS_HZ)
        .expect("microphone high-pass corner is below a quarter of the sample rate");
    let mut delivered = false;
    let mut last_input = Instant::now();
    let mut next_mic_us = 0u64;
    let frame_us = MICROPHONE_PERIOD.as_micros() as u64;
    while !STOP.load(Ordering::Relaxed) {
        if microphone.capture(&mut microphone_frame)? {
            last_input = Instant::now();
            // The T821-B0 input picks up mains hum below the speech band.
            high_pass.process_in_place(&mut microphone_frame);
            if !delivered {
                ready();
                delivered = true;
            }
            if output.viewers() != 0 {
                let now_us = (started.elapsed().as_micros() as u64).saturating_sub(frame_us);
                let pts = if next_mic_us.abs_diff(now_us) > frame_us {
                    now_us.max(next_mic_us)
                } else {
                    next_mic_us
                };
                next_mic_us = pts + frame_us;
                scale(&mut microphone_frame, levels.microphone());
                if let Some(packet) = encode_pcm8k_mono(&microphone_frame) {
                    output.publish(pts, packet);
                }
            }
        } else if last_input.elapsed() >= STARTUP_TIMEOUT {
            return Err(io::Error::other("the Goke microphone delivered no PCM"));
        }
        thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}

fn stream_speaker(
    talk: &Talkback,
    levels: &AudioLevels,
    ready: &mut dyn FnMut(),
) -> io::Result<()> {
    let mut speaker = PcmRing::open_speaker()?;
    let mut playback = SpeakerQueue::new(Instant::now());
    let mut speaker_busy: Option<Instant> = None;
    ready();
    while !STOP.load(Ordering::Relaxed) {
        let now = Instant::now();
        let block = if playback.waiting_for_slot(now) {
            None
        } else {
            talk.next_pcm(now)
        };
        if let Some(frame) = playback.next(now, block.as_deref())? {
            let silence = frame.silence;
            let mut samples = *frame.samples;
            scale(&mut samples, levels.speaker());
            let accepted = match speaker.play(&samples, false) {
                Ok(()) => {
                    speaker_busy = None;
                    true
                }
                Err(error) if matches!(error.raw_os_error(), Some(libc::EAGAIN | libc::EBUSY)) => {
                    if now.duration_since(*speaker_busy.get_or_insert(now)) >= STARTUP_TIMEOUT {
                        return Err(io::Error::other("the Goke speaker stopped accepting PCM"));
                    }
                    false
                }
                Err(error) => return Err(error),
            };
            playback.record_write(now, silence, accepted);
        } else if playback.is_idle() {
            speaker_busy = None;
        }
        thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}

fn scale(samples: &mut [i16], percent: i32) {
    if percent != 100 {
        for sample in samples {
            *sample = (i32::from(*sample) * percent / 100) as i16;
        }
    }
}

pub fn check_audio() -> io::Result<()> {
    verify_audio_driver()?;
    let bytes = verified_stock_file(STOCK_SOUND, 5772, STOCK_SOUND_SHA256)?;
    let mut microphone = PcmRing::open_microphone()?;
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut frames = 0;
    let mut changed = 0;
    let mut previous = 0;
    let mut samples = [0; MICROPHONE_SAMPLES];
    while frames < 10 && Instant::now() < deadline {
        if microphone.capture(&mut samples)? {
            for sample in samples {
                changed += usize::from(sample != previous);
                previous = sample;
            }
            frames += 1;
        } else {
            thread::sleep(Duration::from_millis(5));
        }
    }
    drop(microphone);
    if frames != 10 || changed == 0 {
        return Err(io::Error::other(format!(
            "microphone PCM check got {frames} frames and {changed} sample transitions"
        )));
    }
    println!("Goke microphone delivered {frames} PCM frames with changing samples");
    let mut speaker = PcmRing::open_speaker()?;
    for chunk in bytes.chunks(FRAME_BYTES) {
        let mut frame = [0; SAMPLES];
        for (sample, bytes) in frame.iter_mut().zip(chunk.chunks_exact(SAMPLE_BYTES)) {
            *sample = i16::from_le_bytes([bytes[0], bytes[1]]) / 4;
        }
        speaker.play(&frame, true)?;
        thread::sleep(PERIOD);
    }
    for _ in 0..TAIL_FRAMES {
        speaker.play(&[0; SAMPLES], true)?;
        thread::sleep(PERIOD);
    }
    println!(
        "Goke speaker driver accepted {} stock sound samples",
        bytes.len() / SAMPLE_BYTES
    );
    Ok(())
}
