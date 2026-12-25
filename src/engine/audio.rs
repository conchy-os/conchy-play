//! Звук: декодирование, запас сэмплов и вывод через PipeWire/PulseAudio.
//!
//! Звук ведёт часы плеера: по тому, что уже слышно, подстраивается видео.

use std::collections::VecDeque;
use std::ffi::CString;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use futures::executor::block_on;
use pulseaudio::protocol::stream::{BufferAttr, StreamFlags};
use pulseaudio::protocol::{
    ChannelMap, ChannelPosition, PlaybackStreamParams, SampleFormat, SampleSpec,
};
use pulseaudio::{Client, ClientError, PlaybackSource, PlaybackStream};
use rpv_core::{AudioDecoder, Codec, Demuxer, Error, Packet, Result, StreamInfo, StreamKind};

use super::shared::Shared;

/// Столько звука держим наготове: переживает тяжёлый кадр и медленный диск.
const AHEAD: f64 = 1.0;
/// Запас на стороне звуковой системы; от него зависит, как быстро слышна громкость.
const LATENCY: Duration = Duration::from_millis(120);
/// Расхождение меток времени, которое считаем неточностью файла, а не разрывом.
const TOLERANCE: f64 = 0.03;
/// Тишину длиннее этой в разрыв не вставляем: метка времени явно испорчена.
const MAX_GAP: f64 = 10.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Spec {
    rate: u32,
    channels: u16,
    /// Расположение колонок битами, как в WAVE_FORMAT_EXTENSIBLE.
    mask: u64,
}

impl Spec {
    fn seconds(self, samples: usize) -> f64 {
        samples as f64 / f64::from(self.channels) / f64::from(self.rate)
    }

    fn samples(self, seconds: f64) -> usize {
        (seconds * f64::from(self.rate)).round() as usize * usize::from(self.channels)
    }
}

#[derive(Default)]
struct Buffer {
    spec: Option<Spec>,
    samples: VecDeque<f32>,
    /// Время в файле у первого сэмпла в `samples`.
    front: f64,
    /// Всё раньше этого места не нужно: перемотка попала между ключевыми кадрами.
    skip: f64,
    ended: bool,
    /// Поток вывода больше не годится: сменился формат или данные кончились на ходу.
    broken: bool,
    waiting: Option<Waker>,
    gain: f32,
    volume: f32,
}

impl Buffer {
    fn ahead(&self) -> f64 {
        self.spec.map_or(0.0, |s| s.seconds(self.samples.len()))
    }

    fn push(&mut self, spec: Spec, at: f64, mut new: &[f32]) {
        if self.spec != Some(spec) {
            self.broken |= self.spec.is_some();
            self.samples.clear();
            self.spec = Some(spec);
        }
        let mut at = at;
        let cut = |new: &mut &[f32], at: &mut f64, seconds: f64| {
            let n = spec.samples(seconds).min(new.len());
            *new = &new[n..];
            *at += spec.seconds(n);
        };
        if at < self.skip {
            let extra = self.skip - at;
            cut(&mut new, &mut at, extra);
        }
        if new.is_empty() {
            return;
        }
        if self.samples.is_empty() {
            self.front = at;
        }
        let gap = at - (self.front + self.ahead());
        if gap > TOLERANCE && gap < MAX_GAP {
            let silence = spec.samples(gap);
            self.samples.extend(std::iter::repeat_n(0.0, silence));
        } else if gap < -TOLERANCE {
            cut(&mut new, &mut at, -gap);
        }
        self.samples.extend(new);
    }

    /// Отдаёт целые кадры сэмплов с учётом громкости; сколько байт записано.
    fn pull(&mut self, out: &mut [u8]) -> usize {
        let Some(spec) = self.spec else { return 0 };
        let frame = usize::from(spec.channels);
        let frames = (out.len() / 4 / frame).min(self.samples.len() / frame);
        // Громкость меняется плавно, иначе слышен щелчок. Куб — привычная слуху шкала.
        let target = self.volume.powi(3);
        let step = 1.0 / (0.02 * spec.rate as f32);
        for out in out.chunks_exact_mut(4 * frame).take(frames) {
            self.gain += (target - self.gain).clamp(-step, step);
            for (out, v) in out
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(self.samples.drain(..frame))
            {
                *out = (v * self.gain).to_le_bytes();
            }
        }
        self.front += frames as f64 / f64::from(spec.rate);
        frames * frame * 4
    }
}

/// Запас звука между декодером и звуковой системой.
pub struct Feed {
    buffer: Mutex<Buffer>,
    shared: Arc<Shared>,
}

impl Feed {
    pub fn new(shared: Arc<Shared>) -> Self {
        let buffer = Buffer {
            volume: 1.0,
            gain: 1.0,
            ..Default::default()
        };
        Self {
            buffer: Mutex::new(buffer),
            shared,
        }
    }

    fn lock(&self) -> MutexGuard<'_, Buffer> {
        self.buffer.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn set_volume(&self, volume: f32) {
        self.lock().volume = volume.clamp(0.0, 1.0);
    }

    /// Запаса мало, пора декодировать ещё.
    pub fn hungry(&self) -> bool {
        let b = self.lock();
        !b.ended && b.ahead() < AHEAD
    }

    /// Начинает заново с места `from`.
    pub fn restart(&self, from: Duration) {
        let mut b = self.lock();
        b.samples.clear();
        b.skip = from.as_secs_f64();
        b.ended = false;
    }

    pub fn end(&self) {
        let waiting = {
            let mut b = self.lock();
            b.ended = true;
            b.waiting.take()
        };
        waiting.into_iter().for_each(Waker::wake);
        self.shared.update(|_| {});
    }
}

/// То, что тянет звуковая система. У каждого потока вывода свой источник.
struct Source(Arc<Feed>);

impl PlaybackSource for Source {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, out: &mut [u8]) -> Poll<usize> {
        let feed = &self.0;
        let read = {
            let mut b = feed.lock();
            if b.broken {
                0
            } else {
                match b.pull(out) {
                    0 if !b.ended => {
                        b.waiting = Some(cx.waker().clone());
                        // Запас иссяк: поток перезапустится, когда данные появятся.
                        b.broken = true;
                        drop(b);
                        feed.shared.update(|_| {});
                        return Poll::Pending;
                    }
                    n => n,
                }
            }
        };
        // Декодер просыпается и пополняет запас.
        feed.shared.update(|_| {});
        Poll::Ready(read)
    }
}

// -- декодирование -------------------------------------------------------------

pub struct Decoder {
    decoder: Box<dyn AudioDecoder>,
    pub info: StreamInfo,
    mask: Option<u64>,
    feed: Arc<Feed>,
}

impl Decoder {
    /// Дорожка `id`, а если её формат не поддержан — основная или любая другая.
    pub fn open(demux: &dyn Demuxer, feed: Arc<Feed>, id: Option<u32>) -> Option<Self> {
        let mut tracks: Vec<_> = demux
            .streams()
            .iter()
            .filter(|s| s.kind == StreamKind::Audio)
            .collect();
        tracks.sort_by_key(|s| (Some(s.index) != id, !s.default));
        tracks.into_iter().find_map(|info| match create(info) {
            Ok(decoder) => Some(Self {
                decoder,
                info: info.clone(),
                mask: demux.audio_channel_mask(info.index),
                feed: feed.clone(),
            }),
            Err(err) => {
                eprintln!("conchy-play: звук {:?}: {err}", info.codec);
                None
            }
        })
    }

    pub fn flush(&mut self) {
        self.decoder.flush();
    }

    /// `start` — время начала файла: у некоторых записей оно не ноль.
    pub fn send(&mut self, packet: &Packet, start: Duration) {
        // Повреждённый кусок звука — не повод останавливать видео.
        if let Err(err) = self.decoder.send(packet) {
            eprintln!("conchy-play: звук: {err}");
        }
        let base = self.info.time_base;
        while let Ok(Some(frame)) = self.decoder.receive() {
            if frame.channels == 0 || frame.sample_rate == 0 {
                continue;
            }
            let stated = self.decoder.channel_mask().or(self.mask);
            let spec = Spec {
                rate: frame.sample_rate,
                channels: frame.channels,
                mask: stated
                    .filter(|m| m.count_ones() == u32::from(frame.channels))
                    .unwrap_or_else(|| usual_mask(frame.channels)),
            };
            let at = frame.pts as f64 * base.num as f64 / base.den.max(1) as f64;
            let waiting = {
                let mut b = self.feed.lock();
                b.push(spec, at - start.as_secs_f64(), &frame.samples);
                b.waiting.take()
            };
            waiting.into_iter().for_each(Waker::wake);
        }
    }
}

fn create(info: &StreamInfo) -> Result<Box<dyn AudioDecoder>> {
    Ok(match &info.codec {
        Codec::Aac => Box::new(rpv_aac::Decoder::new(info)?),
        Codec::Ac3 | Codec::Eac3 => Box::new(rpv_ac3::Decoder::new(info)?),
        Codec::Dts => Box::new(rpv_dts::Decoder::new(info)?),
        Codec::TrueHd => Box::new(rpv_truehd::Decoder::new(info)?),
        Codec::Flac => Box::new(rpv_flac::Decoder::new(info)?),
        Codec::Opus => Box::new(rpv_opus::Decoder::new(info)?),
        Codec::Vorbis => Box::new(rpv_vorbis::Decoder::new(info)?),
        Codec::Mp2 | Codec::Mp3 => Box::new(rpv_mp3::Decoder::new(info)?),
        Codec::Alac => Box::new(rpv_alac::Decoder::new(info)?),
        Codec::Pcm => Box::new(rpv_pcm::Decoder::new(info)?),
        Codec::Other(name) if name.starts_with("pcm_") => Box::new(rpv_pcm::Decoder::new(info)?),
        other => return Err(Error::Unsupported(format!("audio codec {other:?}"))),
    })
}

/// Обычная расстановка колонок, если файл её не назвал.
fn usual_mask(channels: u16) -> u64 {
    match channels {
        1 => 0x4,
        2 => 0x3,
        3 => 0x7,
        4 => 0x33,
        5 => 0x37,
        6 => 0x3f,
        7 => 0x70f,
        8 => 0x63f,
        n => (1 << n.min(18)) - 1,
    }
}

fn channel_map(mask: u64) -> ChannelMap {
    use ChannelPosition::*;
    if mask == 0x4 {
        return ChannelMap::mono();
    }
    let order = [
        FrontLeft,
        FrontRight,
        FrontCenter,
        Lfe,
        RearLeft,
        RearRight,
        FrontLeftOfCenter,
        FrontRightOfCenter,
        RearCenter,
        SideLeft,
        SideRight,
    ];
    ChannelMap::new(
        (0..64)
            .filter(|bit| mask & (1 << bit) != 0)
            .map(|bit| order.get(bit).copied().unwrap_or(Aux0)),
    )
}

// -- вывод ---------------------------------------------------------------------

struct Output {
    stream: PlaybackStream,
    generation: u64,
    corked: bool,
    /// Время в файле у первого отданного сэмпла и байт в секунде.
    base: f64,
    bytes: f64,
    /// Сглаженное расхождение часов со звуком.
    drift: Option<f64>,
    drained: Option<Instant>,
}

impl Output {
    fn open(
        client: &Client,
        feed: &Arc<Feed>,
        generation: u64,
    ) -> std::result::Result<Option<Self>, ClientError> {
        let (spec, base) = {
            let mut b = feed.lock();
            let Some(spec) = b.spec else { return Ok(None) };
            b.broken = false;
            // Начинаем с тишины: без щелчка после перемотки.
            b.gain = 0.0;
            (spec, b.front)
        };
        let frame = u32::from(spec.channels) * 4;
        let length = |t: Duration| (t.as_secs_f64() * f64::from(spec.rate)) as u32 * frame;
        let params = PlaybackStreamParams {
            sample_spec: SampleSpec {
                format: SampleFormat::Float32Le,
                channels: spec.channels as u8,
                sample_rate: spec.rate,
            },
            channel_map: channel_map(spec.mask),
            sink_name: std::env::var("PULSE_SINK")
                .ok()
                .and_then(|s| CString::new(s).ok()),
            buffer_attr: BufferAttr {
                max_length: u32::MAX,
                target_length: length(LATENCY),
                pre_buffering: length(Duration::from_millis(20)),
                minimum_request_length: length(Duration::from_millis(20)),
                ..Default::default()
            },
            flags: StreamFlags {
                adjust_latency: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let stream = block_on(client.create_playback_stream(params, Source(feed.clone())))?;
        Ok(Some(Self {
            stream,
            generation,
            corked: false,
            base,
            bytes: f64::from(spec.rate) * f64::from(frame),
            drift: None,
            drained: None,
        }))
    }

    /// Какое место файла слышно сейчас; `None`, пока звук не пошёл.
    fn heard(&self) -> std::result::Result<Option<f64>, ClientError> {
        let t = block_on(self.stream.timing_info())?;
        let played = t.read_offset as f64 / self.bytes - t.sink_usec as f64 / 1e6;
        Ok((t.playing && played > 0.0).then_some(self.base + played))
    }
}

/// Работает до закрытия файла. Без звуковой системы видео идёт само.
pub fn run(shared: &Shared, feed: &Arc<Feed>) {
    let failed = match Client::from_env(c"Conchy Play") {
        Ok(client) => play(shared, feed, &client).err(),
        Err(err) => Some(err),
    };
    if let Some(err) = failed {
        eprintln!("conchy-play: нет звука: {err}");
        feed.lock().ended = true;
        shared.update(|s| {
            s.has_audio = false;
            s.status.sound = false;
            release(s);
        });
        shared.notify_ui();
    }
}

/// Звука больше не будет: часы идут сами.
fn release(s: &mut super::shared::State) {
    s.audio_leads = false;
    if !s.first && !s.status.paused && !s.status.ended {
        s.clock.run(true);
    }
}

fn play(
    shared: &Shared,
    feed: &Arc<Feed>,
    client: &Client,
) -> std::result::Result<(), ClientError> {
    let mut output: Option<Output> = None;
    loop {
        let mut state = shared.lock();
        // Ждём, пока появится дело: играть, остановиться или закрыться.
        loop {
            if state.quit {
                return Ok(());
            }
            let current = output.as_ref();
            let stale = current.is_some_and(|o| o.generation != state.generation);
            let recork = current.is_some_and(|o| o.corked != state.status.paused);
            let ready = {
                let b = feed.lock();
                b.ended || b.ahead() >= AHEAD * 0.3
            };
            let play = !state.status.paused && !state.first && state.audio_leads;
            if stale || recork || (play && (current.is_some() || ready)) {
                break;
            }
            state = shared.wait(state);
        }
        let (generation, paused) = (state.generation, state.status.paused);
        drop(state);

        if output.as_ref().is_some_and(|o| o.generation != generation) {
            output = None;
            continue;
        }
        let Some(o) = &mut output else {
            if !paused {
                let empty = {
                    let b = feed.lock();
                    b.ended && b.samples.is_empty()
                };
                if empty {
                    shared.update(release);
                } else {
                    output = Output::open(client, feed, generation)?;
                }
            }
            continue;
        };
        if o.corked != paused {
            if paused {
                block_on(o.stream.cork())?;
            } else {
                block_on(o.stream.uncork())?;
            }
            (o.corked, o.drift) = (paused, None);
            continue;
        }

        let (broken, drained) = {
            let b = feed.lock();
            (
                b.broken,
                (b.ended && b.samples.is_empty()).then_some(b.front),
            )
        };
        if broken {
            // Данные кончились на ходу: ждём запас и продолжаем с того же места.
            shared.update(|s| {
                if s.generation == generation {
                    s.clock.run(false);
                }
            });
            output = None;
            continue;
        }
        let heard = o.heard()?;
        let started = shared.update(|s| {
            if s.generation != generation || s.status.paused {
                return true;
            }
            if let Some(heard) = heard {
                if s.clock.running() {
                    let error = heard - s.clock.now().as_secs_f64();
                    // Звуковая система отвечает порциями, одному замеру верить нельзя.
                    let drift = o.drift.map_or(error, |d| d + (error - d) * 0.2);
                    o.drift = Some(drift);
                    if drift.abs() > 0.003 {
                        let by = if drift.abs() > 0.1 {
                            drift
                        } else {
                            drift * 0.2
                        };
                        s.clock.shift(by);
                        o.drift = Some(drift - by);
                    }
                } else {
                    s.clock.set(Duration::from_secs_f64(heard.max(0.0)), true);
                }
            }
            s.clock.running()
        });
        if let Some(end) = drained {
            let since = *o.drained.get_or_insert_with(Instant::now);
            if heard.is_none_or(|h| h >= end - 0.02) && started || since.elapsed() > LATENCY * 4 {
                shared.update(release);
                continue;
            }
        }
        let pause = if started && drained.is_none() {
            100
        } else {
            10
        };
        drop(shared.wait_for(shared.lock(), Duration::from_millis(pause)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPEC: Spec = Spec {
        rate: 1000,
        channels: 2,
        mask: 3,
    };

    fn buffer() -> Buffer {
        Buffer {
            volume: 1.0,
            gain: 1.0,
            ..Default::default()
        }
    }

    #[test]
    fn rounded_timestamps_do_not_tear_the_sound() {
        let mut b = buffer();
        b.push(SPEC, 0.0, &[0.5; 200]);
        b.push(SPEC, 0.101, &[0.5; 200]);
        b.push(SPEC, 0.199, &[0.5; 200]);
        assert_eq!(b.samples.len(), 600);
    }

    #[test]
    fn gaps_become_silence_and_overlaps_are_cut() {
        let mut b = buffer();
        b.push(SPEC, 0.0, &[0.5; 200]);
        b.push(SPEC, 0.2, &[0.5; 200]);
        assert_eq!(b.samples.len(), 600);
        assert!(b.samples.range(200..400).all(|&v| v == 0.0));
        b.push(SPEC, 0.25, &[0.5; 200]);
        assert_eq!(b.samples.len(), 700);
        // Испорченная метка не превращается в часы тишины.
        b.push(SPEC, 9999.0, &[0.5; 200]);
        assert_eq!(b.samples.len(), 900);
    }

    #[test]
    fn after_a_seek_sound_starts_exactly_at_the_target() {
        let mut b = buffer();
        b.skip = 5.05;
        b.push(SPEC, 4.9, &[0.5; 200]);
        assert!(b.samples.is_empty());
        b.push(SPEC, 5.0, &[0.5; 200]);
        assert_eq!(b.samples.len(), 100);
        assert!((b.front - 5.05).abs() < 1e-9);
    }

    #[test]
    fn output_takes_whole_frames_and_moves_the_time() {
        let mut b = buffer();
        b.push(SPEC, 1.0, &[0.5; 200]);
        let mut out = [0u8; 83];
        assert_eq!(b.pull(&mut out), 80);
        assert_eq!(out[..4], 0.5f32.to_le_bytes());
        assert!((b.front - 1.01).abs() < 1e-9);
        b.volume = 0.0;
        b.pull(&mut [0; 400]);
        assert!(b.gain < 0.1);
    }

    #[test]
    fn speakers_follow_the_mask() {
        for channels in 1..=8 {
            assert_eq!(u32::from(channels), usual_mask(channels).count_ones());
            assert_eq!(
                channel_map(usual_mask(channels)).num_channels(),
                channels as u8
            );
        }
    }
}
