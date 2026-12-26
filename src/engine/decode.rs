//! Поток декодера: файл -> кадры в очередь. Сначала видеокарта, если не умеет — процессор.

use std::collections::VecDeque;
use std::fs::File;
use std::io::Read as _;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use rpv_core::{
    Codec, Demuxer, Error, Packet, Result, SeekMode, StreamInfo, StreamKind, VideoDecoder,
};
use rpv_vkvideo::{DeviceContext, VkDecoder};

use super::audio::{self, Feed};
use super::shared::{Item, Picture, QUEUE, Shared};
use super::skip;
use super::subtitles;
use super::{DecoderKind, Track};
use crate::lang::tr;

/// Формат определяется по содержимому, а не по расширению.
fn open(path: &Path) -> Result<Box<dyn Demuxer>> {
    let mut head = [0; 12];
    let n = File::open(path)?.read(&mut head)?;
    if head[..n].starts_with(&[0x1a, 0x45, 0xdf, 0xa3]) {
        Ok(Box::new(rpv_mkv::MkvDemuxer::open(path)?))
    } else if n >= 8 && matches!(&head[4..8], b"ftyp" | b"moov" | b"mdat" | b"free" | b"wide") {
        Ok(Box::new(rpv_mp4::Mp4Demuxer::open(path)?))
    } else {
        Err(Error::Unsupported("unknown container".into()))
    }
}

/// Столько байт видео можно прочитать вперёд, пока ищем в файле звук.
const PENDING: usize = 64 << 20;
/// Метки времени в файлах округлены: кадр чуть раньше места перемотки — тот самый.
const EDGE: Duration = Duration::from_millis(2);
/// Точный кадр ближе этого появится и так быстро: промежуточный только мелькнёт.
const NEAR: Duration = Duration::from_millis(250);

trait Software: VideoDecoder {
    fn finish(&mut self) -> Result<()>;
    /// Время точного кадра, пока декодер к нему идёт: остальные он не готовит к показу.
    fn aim(&mut self, target: Option<i64>);
}
impl Software for rpv_h264sw::Decoder {
    fn finish(&mut self) -> Result<()> {
        rpv_h264sw::Decoder::finish(self)
    }
    fn aim(&mut self, target: Option<i64>) {
        self.set_seeking(target.is_some());
        self.set_seek_target(target);
    }
}
impl Software for rpv_hevcsw::Decoder {
    fn finish(&mut self) -> Result<()> {
        self.drain()
    }
    fn aim(&mut self, target: Option<i64>) {
        self.set_seek_target(target);
    }
}
impl Software for rpv_vp9sw::Decoder {
    fn finish(&mut self) -> Result<()> {
        self.drain()
    }
    fn aim(&mut self, target: Option<i64>) {
        self.set_seek_target(target);
    }
}
impl Software for rpv_av1sw::Decoder {
    fn finish(&mut self) -> Result<()> {
        self.drain()
    }
    fn aim(&mut self, target: Option<i64>) {
        self.set_seek_target(target);
    }
}

enum Decoder {
    Gpu(Box<VkDecoder>),
    #[cfg(feature = "intel-vaapi")]
    Vaapi(Box<super::vaapi::Decoder>),
    Cpu(Box<dyn Software>),
}

impl Decoder {
    fn kind(&self) -> DecoderKind {
        match self {
            Self::Gpu(_) => DecoderKind::Vulkan,
            #[cfg(feature = "intel-vaapi")]
            Self::Vaapi(_) => DecoderKind::Vaapi,
            Self::Cpu(_) => DecoderKind::Cpu,
        }
    }

    fn after_vulkan(info: &StreamInfo) -> Result<Self> {
        #[cfg(feature = "intel-vaapi")]
        if std::env::var_os("CONCHY_PLAY_SOFTWARE").is_none()
            && let Some(d) = super::vaapi::Decoder::new(info)
        {
            return Ok(Self::Vaapi(d));
        }
        Self::software(info)
    }

    fn software(info: &StreamInfo) -> Result<Self> {
        let threads = std::thread::available_parallelism().map_or(4, |n| n.get().clamp(1, 8));
        let decoder: Box<dyn Software> = match &info.codec {
            Codec::H264 => {
                let mut d = rpv_h264sw::Decoder::new(info)?;
                d.set_threads(threads)?;
                Box::new(d)
            }
            Codec::Hevc => Box::new(rpv_hevcsw::Decoder::with_threads(info, threads)?),
            Codec::Vp9 => {
                let mut d = rpv_vp9sw::Decoder::new();
                d.set_threads(threads);
                Box::new(d)
            }
            Codec::Av1 => {
                let mut d = rpv_av1sw::Decoder::new(info)?;
                d.set_threads(threads);
                Box::new(d)
            }
            other => return Err(Error::Unsupported(format!("video codec {other:?}"))),
        };
        Ok(Self::Cpu(decoder))
    }

    fn send(&mut self, packet: &Packet) -> Result<()> {
        match self {
            Self::Gpu(d) => d.send(packet),
            #[cfg(feature = "intel-vaapi")]
            Self::Vaapi(d) => d.send(packet),
            Self::Cpu(d) => d.send(packet),
        }
    }

    fn finish(&mut self) -> Result<()> {
        match self {
            Self::Gpu(d) => d.finish(),
            #[cfg(feature = "intel-vaapi")]
            Self::Vaapi(d) => d.finish(),
            Self::Cpu(d) => d.finish(),
        }
    }

    fn flush(&mut self) {
        match self {
            Self::Gpu(d) => d.flush(),
            #[cfg(feature = "intel-vaapi")]
            Self::Vaapi(d) => d.flush(),
            Self::Cpu(d) => d.flush(),
        }
    }

    fn aim(&mut self, target: Option<i64>) {
        if let Self::Cpu(d) = self {
            d.aim(target);
        }
    }

    fn receive(&mut self) -> Result<Option<(i64, Picture)>> {
        Ok(match self {
            Self::Gpu(d) => d.receive()?.map(|f| (f.pts, Picture::Gpu(Box::new(f)))),
            #[cfg(feature = "intel-vaapi")]
            Self::Vaapi(d) => d.receive()?.map(|f| (f.pts, Picture::Cpu(Box::new(f)))),
            Self::Cpu(d) => d.receive()?.map(|f| (f.pts, Picture::Cpu(Box::new(f)))),
        })
    }
}

/// Пропорции картинки с учётом неквадратных пикселей и поворота.
fn display_size(demux: &dyn Demuxer, info: &StreamInfo) -> (u32, u32) {
    let (mut w, mut h) = (info.width.max(1), info.height.max(1));
    if let Some([sw, sh]) = demux
        .display_shape(info.index)
        .filter(|s| s[0] > 0 && s[1] > 0)
    {
        w = (u64::from(h) * u64::from(sw) / u64::from(sh)).max(1) as u32;
        h = h.max(1);
    }
    if demux.rotation_degrees(info.index) % 180 == 90 {
        (h, w)
    } else {
        (w, h)
    }
}

/// Номера дорожек из файлов рядом с видео: у дорожек внутри таких больших не бывает.
const BESIDE: u32 = 1 << 24;

/// Дорожки с понятными человеку названиями.
fn tracks<'a>(streams: impl Iterator<Item = &'a StreamInfo>) -> Vec<Track> {
    streams
        .enumerate()
        .map(|(i, s)| {
            let language = s.language.as_deref().and_then(language);
            let parts: Vec<_> = language.into_iter().chain(s.title.as_deref()).collect();
            Track {
                id: s.index,
                label: if parts.is_empty() {
                    format!("{} {}", tr("Track", "Дорожка"), i + 1)
                } else {
                    parts.join(" · ")
                },
            }
        })
        .collect()
}

fn language(code: &str) -> Option<&str> {
    Some(match code.split('-').next()? {
        "" | "und" => return None,
        "ru" | "rus" => "Русский",
        "en" | "eng" => "English",
        "uk" | "ukr" => "Українська",
        "be" | "bel" => "Беларуская",
        "kk" | "kaz" => "Қазақша",
        "ja" | "jpn" => "日本語",
        "de" | "deu" | "ger" => "Deutsch",
        "fr" | "fra" | "fre" => "Français",
        "es" | "spa" => "Español",
        "it" | "ita" => "Italiano",
        "pl" | "pol" => "Polski",
        "zh" | "zho" | "chi" => "中文",
        "ko" | "kor" => "한국어",
        "nl" | "nld" | "dut" => "Nederlands",
        "pt" | "por" => "Português",
        "vi" | "vie" => "Tiếng Việt",
        "tr" | "tur" => "Türkçe",
        "cs" | "ces" | "cze" => "Čeština",
        "sv" | "swe" => "Svenska",
        "fi" | "fin" => "Suomi",
        "ar" | "ara" => "العربية",
        "he" | "heb" => "עברית",
        "hi" | "hin" => "हिन्दी",
        _ => code,
    })
}

pub struct Opened {
    feed: Arc<Feed>,
    demux: Box<dyn Demuxer>,
    info: StreamInfo,
    start: Duration,
    audio: Option<audio::Decoder>,
    /// Поворот картинки по часовой стрелке в градусах.
    pub rotation: u16,
}

impl Opened {
    pub fn new(path: &Path, shared: &Shared, feed: &Arc<Feed>) -> Result<Self> {
        let demux = open(path)?;
        let info = demux
            .streams()
            .iter()
            .filter(|s| s.kind == StreamKind::Video && demux.attached_picture(s.index).is_none())
            .max_by_key(|s| s.default)
            .ok_or_else(|| Error::Unsupported("no video in the file".into()))?
            .clone();
        let audio = audio::Decoder::open(demux.as_ref(), feed.clone(), None);
        let beside = subtitles::beside(path);
        let of = |kind| demux.streams().iter().filter(move |s| s.kind == kind);
        let texts = || of(StreamKind::Subtitle).filter(|s| subtitles::supported(&s.codec));
        // Файл рядом с видео положили нарочно: он важнее дорожек внутри.
        let first = beside.first().map(|_| BESIDE);
        let chosen = first.or_else(|| texts().find(|s| s.default).map(|s| s.index));
        shared.update(|s| {
            s.status.audio = tracks(of(StreamKind::Audio));
            s.status.audio_id = audio.as_ref().map(|a| a.info.index);
            s.status.subtitles = tracks(texts());
            s.status.subtitles_id = chosen;
            s.cues = texts().map(|t| (t.index, Vec::new())).collect();
            for (id, (label, cues)) in (BESIDE..).zip(beside) {
                s.status.subtitles.push(Track { id, label });
                s.cues.push((id, cues));
            }
            s.has_audio = audio.is_some();
            s.audio_leads = audio.is_some();
            s.status.sound = audio.is_some();
            s.status.duration = demux.duration();
            s.status.size = Some(display_size(demux.as_ref(), &info));
        });
        Ok(Self {
            feed: feed.clone(),
            start: demux.start_time().unwrap_or_default(),
            rotation: demux.rotation_degrees(info.index),
            demux,
            info,
            audio,
        })
    }

    pub fn has_audio(&self) -> bool {
        self.audio.is_some()
    }

    fn time(&self, pts: i64) -> Duration {
        self.time_in(&self.info, pts).saturating_sub(self.start)
    }

    fn time_in(&self, info: &StreamInfo, pts: i64) -> Duration {
        let base = info.time_base;
        let ns =
            i128::from(pts) * i128::from(base.num) * 1_000_000_000 / i128::from(base.den.max(1));
        Duration::from_nanos(u64::try_from(ns).unwrap_or(0))
    }

    fn pts(&self, at: Duration) -> i64 {
        let base = self.info.time_base;
        ((at + self.start).as_secs_f64() * base.den as f64 / base.num.max(1) as f64) as i64
    }

    /// Работает до закрытия файла. Для каждого потока сначала пробуем Vulkan Video.
    pub fn run(
        mut self,
        gpu: Option<Arc<DeviceContext>>,
        shared: &Shared,
        feed: &Feed,
    ) -> Result<()> {
        let mut decoder = match gpu.and_then(|ctx| VkDecoder::new(&ctx, &self.info).ok()) {
            Some(d) => Decoder::Gpu(Box::new(d)),
            None => Decoder::after_vulkan(&self.info)?,
        };
        shared.update(|s| s.status.decoder = decoder.kind());
        let mut work = Work::default();
        loop {
            let task = {
                let mut state = shared.lock();
                loop {
                    if state.quit {
                        return Ok(());
                    }
                    if let Some(to) = state.seek.take() {
                        break Task::Seek(to);
                    }
                    while state.queue.len() < QUEUE
                        && let Some(item) = work.ready.pop_front()
                    {
                        state.queue.push_back(item);
                        shared.wake();
                    }
                    let hungry = self.audio.is_some() && feed.hungry();
                    if let Some(task) = work.next(hungry) {
                        break task;
                    }
                    state = shared.wait(state);
                }
            };
            let sent = match task {
                Task::Seek(to) => {
                    decoder.flush();
                    self.switch_audio(shared);
                    self.rewind(to, &mut work, feed)?;
                    shared.update(|s| {
                        for (id, cues) in &mut s.cues {
                            if *id < BESIDE {
                                cues.clear();
                            }
                        }
                    });
                    decoder.aim(Some(self.pts(to)));
                    continue;
                }
                Task::Read => {
                    self.read(&mut work, shared, feed)?;
                    continue;
                }
                Task::Decode => match work.pending.pop_front() {
                    Some(packet) => {
                        work.bytes -= packet.data.len();
                        let at = packet.pts.map(|pts| self.time(pts));
                        let needless = if work.seeking {
                            at.is_some_and(|at| at + EDGE < work.skip)
                        } else {
                            at.is_some_and(|at| shared.behind(at))
                        };
                        if needless && skip::disposable(&self.info, &packet) {
                            if !work.seeking {
                                shared.update(|s| s.status.dropped += 1);
                            }
                            continue;
                        }
                        decoder.send(&packet)
                    }
                    None => {
                        work.finished = true;
                        decoder.finish()
                    }
                },
            };
            // Некоторые драйверы узнают профиль только из первого пакета.
            // Отказ возможен как при подаче пакета, так и при выдаче кадра.
            let sent = match sent {
                // Повреждённый пакет пропускаем, но забираем уже готовые кадры.
                Err(e @ Error::Unsupported(_)) => Err(e),
                Err(e) => {
                    eprintln!("conchy-play: {e}");
                    Ok(())
                }
                Ok(()) => Ok(()),
            };
            let decoded = sent.and_then(|()| {
                while let Some((pts, picture)) = decoder.receive()? {
                    let at = self.time(pts);
                    if at + EDGE >= work.skip {
                        if std::mem::take(&mut work.seeking) {
                            decoder.aim(None);
                        }
                        work.ready.push_back(Item::Frame(at, picture));
                    } else if std::mem::take(&mut work.preview) && at + NEAR < work.skip {
                        work.ready.push_back(Item::Preview(picture));
                    }
                }
                Ok(())
            });
            match decoded {
                Err(Error::Unsupported(reason)) if decoder.kind() != DecoderKind::Cpu => {
                    if std::env::var_os("CONCHY_PLAY_STATS").is_some() {
                        eprintln!("conchy-play: {:?}: {reason}", decoder.kind());
                    }
                    decoder = match decoder {
                        Decoder::Gpu(_) => Decoder::after_vulkan(&self.info)?,
                        _ => Decoder::software(&self.info)?,
                    };
                    shared.update(|s| s.status.decoder = decoder.kind());
                    shared.retry();
                    continue;
                }
                Err(e) => return Err(e),
                Ok(()) => {}
            }
            if work.finished {
                work.ready.push_back(Item::End);
            }
        }
    }

    /// Если пользователь выбрал другую дорожку звука, дальше читаем её.
    fn switch_audio(&mut self, shared: &Shared) {
        let wanted = shared.lock().status.audio_id;
        if wanted.is_none() || self.audio.as_ref().map(|a| a.info.index) == wanted {
            return;
        }
        if let Some(audio) = audio::Decoder::open(self.demux.as_ref(), self.feed.clone(), wanted) {
            let id = audio.info.index;
            self.audio = Some(audio);
            shared.update(|s| s.status.audio_id = Some(id));
            shared.notify_ui();
        }
    }

    fn subtitle(&self, packet: &Packet, shared: &Shared) {
        let streams = self.demux.streams();
        let Some(info) = streams.iter().find(|s| s.index == packet.stream) else {
            return;
        };
        if info.kind != StreamKind::Subtitle {
            return;
        }
        let at = |units: i64| self.time_in(info, units);
        let start = at(packet.pts.unwrap_or(0)).saturating_sub(self.start);
        let cue = subtitles::cue(&info.codec, &packet.data, start, packet.duration.map(at));
        if let Some(cue) = cue {
            let mut state = shared.lock();
            if let Some((_, cues)) = state.cues.iter_mut().find(|(id, _)| *id == info.index) {
                cues.push(cue);
            }
        }
    }

    /// Декодируем от ключевого кадра, но показываем только с нужного места.
    fn rewind(&mut self, to: Duration, work: &mut Work, feed: &Feed) -> Result<()> {
        self.demux.seek(to + self.start, SeekMode::Keyframe)?;
        if let Some(audio) = &mut self.audio {
            audio.flush();
        }
        feed.restart(to);
        *work = Work {
            skip: to,
            seeking: true,
            preview: true,
            ..Default::default()
        };
        Ok(())
    }

    /// Читает один пакет: звук декодируется сразу, видео ждёт своей очереди.
    fn read(&mut self, work: &mut Work, shared: &Shared, feed: &Feed) -> Result<()> {
        match self.demux.read_packet()? {
            Some(packet) if packet.stream == self.info.index => {
                work.bytes += packet.data.len();
                work.pending.push_back(packet);
            }
            Some(packet) => {
                if let Some(audio) = &mut self.audio
                    && packet.stream == audio.info.index
                {
                    audio.send(&packet, self.start);
                } else {
                    self.subtitle(&packet, shared);
                }
            }
            None => {
                work.eof = true;
                feed.end();
            }
        }
        Ok(())
    }
}

/// Что прочитано, но ещё не показано.
#[derive(Default)]
struct Work {
    pending: VecDeque<Packet>,
    bytes: usize,
    ready: VecDeque<Item>,
    skip: Duration,
    /// Ещё идём от ключевого кадра к нужному месту.
    seeking: bool,
    /// Первый же кадр показать сразу, не дожидаясь точного.
    preview: bool,
    /// Файл прочитан до конца.
    eof: bool,
    /// Декодер отдал последние кадры.
    finished: bool,
}

#[derive(Debug, PartialEq)]
enum Task {
    Seek(Duration),
    Read,
    Decode,
}

impl Work {
    /// Звук важнее: пропажа кадра незаметна, а провал в звуке слышен.
    fn next(&self, hungry: bool) -> Option<Task> {
        if hungry && !self.eof && self.bytes < PENDING {
            return Some(Task::Read);
        }
        if !self.ready.is_empty() || self.finished {
            return None;
        }
        if self.pending.is_empty() && !self.eof {
            Some(Task::Read)
        } else {
            Some(Task::Decode)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sound_far_from_its_picture_is_still_read() {
        let mut work = Work {
            ready: VecDeque::from([Item::End]),
            ..Default::default()
        };
        // Кадры готовы, но звука мало: читаем дальше, иначе плеер замрёт.
        assert_eq!(work.next(true), Some(Task::Read));
        assert_eq!(work.next(false), None);
        work.bytes = PENDING;
        assert_eq!(work.next(true), None);
        work.ready.clear();
        work.eof = true;
        assert_eq!(work.next(true), Some(Task::Decode));
        work.finished = true;
        assert_eq!(work.next(true), None);
    }

    /// CONCHY_PLAY_TEST_FILES — ролики через двоеточие; CONCHY_PLAY_SOFTWARE — процессором.
    #[test]
    #[ignore]
    fn random_seeks_land_on_the_same_frames_as_playback() {
        let files = std::env::var("CONCHY_PLAY_TEST_FILES").unwrap();
        for file in files.split(':') {
            check_seeks(Path::new(file));
        }
    }

    fn digest(picture: &Picture) -> [u8; 16] {
        let hash = |planes: &[rpv_core::Plane]| {
            let bytes: Vec<u8> = planes.iter().flat_map(|p| p.data.iter().copied()).collect();
            rpv_core::md5::md5(&bytes)
        };
        match picture {
            Picture::Gpu(f) => hash(&f.download().planes),
            Picture::Cpu(f) => hash(&f.planes),
        }
    }

    fn check_seeks(file: &Path) {
        let shared = Arc::new(Shared::new(futures::channel::mpsc::unbounded().0));
        let feed = Arc::new(Feed::new(shared.clone()));
        let mut opened = Opened::new(file, &shared, &feed).unwrap();
        opened.audio = None;
        let gpu = std::env::var_os("CONCHY_PLAY_SOFTWARE")
            .is_none()
            .then(DeviceContext::headless)
            .and_then(|ctx| ctx.ok())
            .map(Arc::new);
        let next = || {
            let mut state = shared.lock();
            loop {
                if let Some(item) = state.queue.pop_front() {
                    shared.wake();
                    return item;
                }
                state = shared.wait(state);
            }
        };
        std::thread::scope(|scope| {
            scope.spawn(|| opened.run(gpu, &shared, &feed).unwrap());
            let mut frames = Vec::new();
            while let Item::Frame(at, picture) = next() {
                frames.push((at, digest(&picture)));
            }
            println!("декодер: {:?}", shared.lock().status.decoder);
            let mut random = 12345usize;
            let (mut quick, mut exact) = (Vec::new(), Vec::new());
            for _ in 0..60 {
                random = random.wrapping_mul(1103515245).wrapping_add(12345) % (1 << 31);
                let wanted = random % frames.len();
                let start = std::time::Instant::now();
                shared.seek(frames[wanted].0);
                loop {
                    match next() {
                        Item::Preview(_) => quick.push(start.elapsed()),
                        Item::Frame(at, picture) => {
                            exact.push(start.elapsed());
                            assert_eq!(at, frames[wanted].0, "не то место");
                            assert_eq!(digest(&picture), frames[wanted].1, "не тот кадр: {at:?}");
                            break;
                        }
                        Item::End => panic!("кадра нет: {wanted}"),
                    }
                }
            }
            shared.update(|s| s.quit = true);
            quick.sort();
            exact.sort();
            println!(
                "{}: кадров {}, 60 перемоток верны; сразу {:.0?} (худший {:.0?}), точно {:.0?} (худший {:.0?})",
                file.file_name().unwrap().display(),
                frames.len(),
                quick.get(quick.len() / 2).copied().unwrap_or_default(),
                quick.last().copied().unwrap_or_default(),
                exact[exact.len() / 2],
                exact[exact.len() - 1],
            );
        });
    }
}
