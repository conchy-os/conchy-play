//! Проверка декодера без окна: скорость и точность.
//!
//! `decode-bench видео` — сколько кадров в секунду успевает видеокарта.
//! `decode-bench видео --md5` — контрольная сумма каждого кадра, чтобы сверить с эталоном.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rpv_core::{Demuxer, Error, Result, StreamKind};
use rpv_vkvideo::{DeviceContext, GpuFrame, VkDecoder};

/// Столько готовых кадров держим, как это делал бы плеер.
const QUEUE: usize = 4;

fn open(path: &Path) -> Result<Box<dyn Demuxer>> {
    match path.extension().and_then(|e| e.to_str()) {
        Some("mkv" | "webm") => Ok(Box::new(rpv_mkv::MkvDemuxer::open(path)?)),
        Some("mp4" | "mov") => Ok(Box::new(rpv_mp4::Mp4Demuxer::open(path)?)),
        _ => Err(Error::Unsupported("unknown container".into())),
    }
}

struct Sink {
    ctx: Arc<DeviceContext>,
    md5: bool,
    queue: VecDeque<GpuFrame>,
    frames: usize,
}

impl Sink {
    fn push(&mut self, frame: GpuFrame) -> Result<()> {
        self.queue.push_back(frame);
        while self.queue.len() > QUEUE {
            self.pop()?;
        }
        Ok(())
    }

    fn pop(&mut self) -> Result<()> {
        let Some(frame) = self.queue.pop_front() else {
            return Ok(());
        };
        if self.md5 {
            let planes = frame.download().planes;
            let bytes: Vec<u8> = planes.into_iter().flat_map(|p| p.data).collect();
            println!("{}", rpv_core::md5::md5_hex(&bytes));
        } else {
            let (semaphores, values) = ([frame.ready.0], [frame.ready.1]);
            let wait = ash::vk::SemaphoreWaitInfo::default()
                .semaphores(&semaphores)
                .values(&values);
            unsafe { self.ctx.device.wait_semaphores(&wait, 5_000_000_000) }
                .map_err(|e| Error::Invalid(format!("frame wait: {e}")))?;
        }
        self.frames += 1;
        Ok(())
    }
}

/// Время процессора, потраченное программой.
fn cpu_time() -> Duration {
    let stat = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
    let ticks: u64 = stat
        .rsplit(')')
        .next()
        .into_iter()
        .flat_map(|s| s.split_whitespace().skip(11).take(2))
        .filter_map(|v| v.parse::<u64>().ok())
        .sum();
    Duration::from_millis(ticks * 10)
}

fn run() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let path = args
        .next()
        .ok_or_else(|| Error::Invalid("usage: decode-bench <file> [--md5]".into()))?;
    let md5 = args.next().as_deref() == Some("--md5");
    let mut demux = open(Path::new(&path))?;
    let info = demux
        .streams()
        .iter()
        .find(|s| s.kind == StreamKind::Video)
        .ok_or_else(|| Error::Unsupported("no video stream".into()))?
        .clone();
    let start = Instant::now();
    let ctx = Arc::new(DeviceContext::headless()?);
    let mut decoder = VkDecoder::new(&ctx, &info)?;
    let ready = start.elapsed();
    let mut sink = Sink {
        ctx: ctx.clone(),
        md5,
        queue: VecDeque::new(),
        frames: 0,
    };

    let (start, cpu) = (Instant::now(), cpu_time());
    while let Some(packet) = demux.read_packet()? {
        if packet.stream == info.index {
            decoder.send(&packet)?;
            while let Some(frame) = decoder.receive()? {
                sink.push(frame)?;
            }
        }
    }
    decoder.finish()?;
    while let Some(frame) = decoder.receive()? {
        sink.push(frame)?;
    }
    while !sink.queue.is_empty() {
        sink.pop()?;
    }
    let time = start.elapsed();
    let cpu = cpu_time() - cpu;
    let rss = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let rss = rss
        .lines()
        .find_map(|l| l.strip_prefix("VmHWM:"))
        .map_or(0, |v| v.trim_end_matches("kB").trim().parse().unwrap_or(0));
    eprintln!(
        "{:?} {}x{} на {}: {} кадров, {:.0} кадр/с, процессор {:.2} мс на кадр, запуск {:.0} мс, память {} МБ",
        info.codec,
        info.width,
        info.height,
        ctx.device_name(),
        sink.frames,
        sink.frames as f64 / time.as_secs_f64(),
        cpu.as_secs_f64() * 1000.0 / sink.frames.max(1) as f64,
        ready.as_secs_f64() * 1000.0,
        rss / 1024,
    );
    Ok(())
}

fn main() {
    if let Err(err) = run() {
        eprintln!("ошибка: {err}");
        std::process::exit(1);
    }
}
