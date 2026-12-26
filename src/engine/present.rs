//! Показ кадров вовремя на своей поверхности Wayland под окном интерфейса.
//!
//! Кадры не проходят через GPUI: интерфейс перерисовывается, только когда меняется сам.

use std::ffi::c_void;
use std::os::fd::{AsFd as _, AsRawFd as _};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context as _, bail};
use futures::channel::mpsc::UnboundedSender;
use raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle};
use rpv_vkvideo::DeviceContext;
use wayland_backend::client::{Backend, ObjectId};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{
    wl_buffer::WlBuffer, wl_compositor::WlCompositor, wl_output::Transform, wl_region::WlRegion,
    wl_registry::WlRegistry, wl_shm, wl_shm::WlShm, wl_shm_pool::WlShmPool,
    wl_subcompositor::WlSubcompositor, wl_subsurface::WlSubsurface, wl_surface::WlSurface,
};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy as _, QueueHandle, delegate_noop, event_created_child,
};
use wayland_protocols::wp::idle_inhibit::zv1::client::{
    zwp_idle_inhibit_manager_v1::ZwpIdleInhibitManagerV1, zwp_idle_inhibitor_v1::ZwpIdleInhibitorV1,
};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{
    zwp_linux_buffer_params_v1::{Flags, ZwpLinuxBufferParamsV1},
    zwp_linux_dmabuf_v1::{self, ZwpLinuxDmabufV1},
};
use wayland_protocols::wp::viewporter::client::{
    wp_viewport::WpViewport, wp_viewporter::WpViewporter,
};

use super::audio::{self, Feed};
use super::decode::Opened;
use super::shared::{Item, Picture, Shared, State};
use super::{Engine, Place, Status, gpu, software};

/// Картинок в обороте: одна на экране, одна в очереди у композитора и запас.
const BUFFERS: usize = 4;
/// Дольше этого ждать свободную картинку незачем: кадр всё равно опоздает.
const HOLD: Duration = Duration::from_millis(50);

/// Ссылки на соединение и поверхность окна, в которое встраивается видео.
pub struct Window {
    display: *mut c_void,
    surface: *mut c_void,
}

impl Window {
    pub fn of(window: &(impl HasWindowHandle + HasDisplayHandle)) -> anyhow::Result<Self> {
        match (
            HasDisplayHandle::display_handle(window)?.as_raw(),
            HasWindowHandle::window_handle(window)?.as_raw(),
        ) {
            (RawDisplayHandle::Wayland(d), RawWindowHandle::Wayland(w)) => Ok(Self {
                display: d.display.as_ptr(),
                surface: w.surface.as_ptr(),
            }),
            _ => bail!("Wayland is required"),
        }
    }
}

/// События нашей очереди.
#[derive(Default)]
struct Events {
    modifiers: Vec<u64>,
}

impl Dispatch<WlRegistry, GlobalListContents> for Events {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: <WlRegistry as wayland_client::Proxy>::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
impl Dispatch<ZwpLinuxDmabufV1, ()> for Events {
    fn event(
        state: &mut Self,
        _: &ZwpLinuxDmabufV1,
        event: zwp_linux_dmabuf_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwp_linux_dmabuf_v1::Event::Modifier {
            format,
            modifier_hi,
            modifier_lo,
        } = event
            && format == gpu::FOURCC
        {
            let modifier = u64::from(modifier_hi) << 32 | u64::from(modifier_lo);
            state.modifiers.push(modifier);
        }
    }
}
impl Dispatch<WlBuffer, Arc<AtomicBool>> for Events {
    fn event(
        _: &mut Self,
        _: &WlBuffer,
        _: <WlBuffer as wayland_client::Proxy>::Event,
        busy: &Arc<AtomicBool>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // Единственное событие — `release`.
        busy.store(false, Ordering::Release);
    }
}
impl Dispatch<ZwpLinuxBufferParamsV1, ()> for Events {
    fn event(
        _: &mut Self,
        _: &ZwpLinuxBufferParamsV1,
        _: <ZwpLinuxBufferParamsV1 as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
    event_created_child!(Events, ZwpLinuxBufferParamsV1, [
        0 => (WlBuffer, Arc::new(AtomicBool::new(false))),
    ]);
}
delegate_noop!(Events: ignore WlSurface);
delegate_noop!(Events: ignore WlShm);
delegate_noop!(Events: WlCompositor);
delegate_noop!(Events: WlRegion);
delegate_noop!(Events: WlShmPool);
delegate_noop!(Events: WlSubcompositor);
delegate_noop!(Events: WlSubsurface);
delegate_noop!(Events: WpViewporter);
delegate_noop!(Events: WpViewport);
delegate_noop!(Events: ZwpIdleInhibitManagerV1);
delegate_noop!(Events: ZwpIdleInhibitorV1);

/// Поверхность видео. Под замком: размещает её интерфейс, а кадры ставит поток показа.
struct Surface {
    surface: WlSurface,
    subsurface: WlSubsurface,
    viewport: WpViewport,
    placed: bool,
    idle: Option<ZwpIdleInhibitManagerV1>,
    /// Пока он есть, экран не гаснет.
    awake: Option<ZwpIdleInhibitorV1>,
    qh: QueueHandle<Events>,
}

impl Surface {
    fn keep_awake(&mut self, on: bool) {
        if !on {
            self.awake.take().inspect(|a| a.destroy());
        } else if let (None, Some(idle)) = (&self.awake, &self.idle) {
            self.awake = Some(idle.create_inhibitor(&self.surface, &self.qh, ()));
        }
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        self.keep_awake(false);
        self.viewport.destroy();
        self.subsurface.destroy();
        self.surface.destroy();
    }
}

pub struct Player {
    shared: Arc<Shared>,
    feed: Arc<Feed>,
    connection: Connection,
    surface: Arc<Mutex<Surface>>,
    thread: Option<JoinHandle<()>>,
}

impl Player {
    pub fn new(
        path: PathBuf,
        window: Window,
        changed: UnboundedSender<()>,
    ) -> anyhow::Result<Self> {
        // Соединение принадлежит GPUI и живёт дольше плеера: интерфейс закрывает его раньше окна.
        let backend = unsafe { Backend::from_foreign_display(window.display.cast()) };
        let connection = Connection::from_backend(backend);
        let (globals, mut queue) = registry_queue_init::<Events>(&connection)?;
        let qh = queue.handle();
        let compositor: WlCompositor = globals.bind(&qh, 4..=6, ())?;
        let subcompositor: WlSubcompositor = globals.bind(&qh, 1..=1, ())?;
        let viewporter: WpViewporter = globals.bind(&qh, 1..=1, ())?;
        let shm: WlShm = globals.bind(&qh, 1..=1, ())?;
        // Третья версия присылает раскладки памяти простым списком.
        let dmabuf: Option<ZwpLinuxDmabufV1> = globals.bind(&qh, 3..=3, ()).ok();
        let mut events = Events::default();
        queue.roundtrip(&mut events)?;

        let parent = unsafe { ObjectId::from_ptr(WlSurface::interface(), window.surface.cast()) }?;
        let parent = WlSurface::from_id(&connection, parent)?;
        let surface = compositor.create_surface(&qh, ());
        // Мышь проходит сквозь видео к интерфейсу.
        let nothing = compositor.create_region(&qh, ());
        surface.set_input_region(Some(&nothing));
        nothing.destroy();
        let subsurface = subcompositor.get_subsurface(&surface, &parent, &qh, ());
        subsurface.place_below(&parent);
        subsurface.set_desync();
        let viewport = viewporter.get_viewport(&surface, &qh, ());
        connection.flush()?;

        let surface = Arc::new(Mutex::new(Surface {
            surface,
            subsurface,
            viewport,
            placed: false,
            idle: globals.bind(&qh, 1..=1, ()).ok(),
            awake: None,
            qh: qh.clone(),
        }));
        let shared = Arc::new(Shared::new(changed));
        let feed = Arc::new(Feed::new(shared.clone()));
        let screen = Screen {
            shared: shared.clone(),
            feed: feed.clone(),
            connection: connection.clone(),
            surface: surface.clone(),
            queue,
            events,
            shm,
            dmabuf,
            converter: None,
            buffers: Vec::new(),
        };
        let thread = std::thread::Builder::new()
            .name("video".into())
            .spawn(move || {
                let shared = screen.shared.clone();
                if let Err(err) = screen.run(path) {
                    shared.fail(format!("{err:#}"));
                }
            })?;
        Ok(Self {
            shared,
            feed,
            connection,
            surface,
            thread: Some(thread),
        })
    }
}

impl Engine for Player {
    fn set_paused(&self, paused: bool) {
        self.shared.set_paused(paused);
        self.surface
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .keep_awake(!paused);
        let _ = self.connection.flush();
    }

    fn seek(&self, to: Duration) {
        self.shared.seek(to);
    }

    fn set_audio(&self, id: u32) {
        self.shared.set_audio(id);
    }

    fn set_subtitles(&self, id: Option<u32>) {
        self.shared.set_subtitles(id);
    }

    fn set_volume(&self, volume: f32) {
        self.feed.set_volume(volume);
    }

    fn place(&self, place: Place) {
        {
            let mut s = self.surface.lock().unwrap_or_else(|e| e.into_inner());
            s.subsurface.set_position(place.x, place.y);
            s.viewport
                .set_destination(place.width.max(1), place.height.max(1));
            s.surface.commit();
            s.placed = true;
        }
        let _ = self.connection.flush();
        self.shared.update(|_| {});
    }

    fn status(&self) -> Status {
        let state = self.shared.lock();
        let position = state.clock.now();
        Status {
            position: state.status.duration.map_or(position, |d| position.min(d)),
            ..state.status.clone()
        }
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.shared.update(|s| s.quit = true);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        if std::env::var_os("CONCHY_PLAY_STATS").is_some() {
            let s = &self.shared.lock().status;
            eprintln!(
                "показано {}, пропущено {}, {}",
                s.shown,
                s.dropped,
                match s.decoder {
                    super::DecoderKind::Cpu => "процессор",
                    super::DecoderKind::Vulkan => "Vulkan Video",
                    #[cfg(feature = "intel-vaapi")]
                    super::DecoderKind::Vaapi => "Intel VA-API",
                }
            );
        }
    }
}

enum Pixels {
    Gpu(gpu::Output),
    Cpu(software::Memory),
}

struct Buffer {
    buffer: WlBuffer,
    busy: Arc<AtomicBool>,
    pixels: Pixels,
    size: (u32, u32),
}

impl Drop for Buffer {
    fn drop(&mut self) {
        self.buffer.destroy();
    }
}

struct Screen {
    shared: Arc<Shared>,
    feed: Arc<Feed>,
    connection: Connection,
    surface: Arc<Mutex<Surface>>,
    queue: EventQueue<Events>,
    events: Events,
    shm: WlShm,
    dmabuf: Option<ZwpLinuxDmabufV1>,
    converter: Option<gpu::Converter>,
    buffers: Vec<Buffer>,
}

impl Screen {
    fn run(mut self, path: PathBuf) -> anyhow::Result<()> {
        let opened = Opened::new(&path, &self.shared, &self.feed)?;
        self.shared.notify_ui();
        // CONCHY_PLAY_SOFTWARE=1 — проверить путь без видеокарты.
        let context = if std::env::var_os("CONCHY_PLAY_SOFTWARE").is_some() {
            None
        } else {
            DeviceContext::headless().ok().map(Arc::new)
        };
        let context = context.filter(|ctx| {
            match gpu::Converter::new(ctx.clone(), &self.events.modifiers) {
                Ok(c) => self.converter = Some(c),
                Err(err) => eprintln!("conchy-play: видеокарта не подходит: {err:#}"),
            }
            self.converter.is_some()
        });
        let transform = match opened.rotation {
            90 => Transform::_90,
            180 => Transform::_180,
            270 => Transform::_270,
            _ => Transform::Normal,
        };
        if let Ok(s) = self.surface.lock() {
            s.surface.set_buffer_transform(transform);
        }

        let (shared, feed) = (self.shared.clone(), self.feed.clone());
        std::thread::scope(|scope| {
            if opened.has_audio() {
                scope.spawn(|| audio::run(&shared, &feed));
            }
            scope.spawn(|| {
                if let Err(err) = opened.run(context, &shared, &feed) {
                    shared.fail(err);
                }
            });
            let shown = self.show();
            // Ошибка показа останавливает и декодер.
            if shown.is_err() {
                shared.update(|s| s.quit = true);
            }
            shown
        })
    }

    fn show(&mut self) -> anyhow::Result<()> {
        let shared = self.shared.clone();
        // Первый кадр ставим, когда интерфейс уже отвёл место видео.
        let mut state = shared.lock();
        while !state.quit
            && !self
                .surface
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .placed
        {
            state = shared.wait_for(state, Duration::from_millis(100));
        }
        drop(state);
        loop {
            let Some((at, picture, generation)) = self.next(&shared)? else {
                return Ok(());
            };
            let size = match &picture {
                Picture::Gpu(f) => (f.width, f.height),
                Picture::Cpu(f) => (f.width, f.height),
            };
            let gpu = matches!(picture, Picture::Gpu(_));
            // Кадр, с которого всё начинается, пропустить нельзя: его ждём сколько нужно.
            let needed = || {
                let s = shared.lock();
                at.is_some() && s.first && s.generation == generation && !s.quit
            };
            let index = loop {
                match self.free_buffer(size, gpu)? {
                    Some(index) => break Some(index),
                    None if needed() => {}
                    None => break None,
                }
            };
            let Some(index) = index else {
                // Окно скрыто, и композитор не отдаёт картинки: время идёт, кадры пропускаем.
                shared.update(|s| s.status.dropped += 1);
                if let Some(at) = at {
                    shared.show_subtitle(at);
                }
                continue;
            };
            match (&mut self.buffers[index].pixels, &picture) {
                (Pixels::Gpu(o), Picture::Gpu(f)) => self
                    .converter
                    .as_ref()
                    .context("no converter")?
                    .draw(f, o)?,
                (Pixels::Cpu(m), Picture::Cpu(f)) => m.fill(f)?,
                _ => unreachable!("буфер выбран по виду кадра"),
            }
            drop(picture);
            let Some(at) = at else {
                // Промежуточный кадр: часы стоят и ждут точного.
                if shared.lock().generation == generation {
                    self.commit(index, None)?;
                }
                continue;
            };
            if !wait_until(&shared, at, generation) {
                continue;
            }
            self.commit(index, Some(at))?;
            shared.show_subtitle(at);
            self.keep_awake(!shared.lock().status.paused)?;
            let first = shared.update(|s| {
                s.status.shown += 1;
                let first = s.first && s.generation == generation;
                if first {
                    s.first = false;
                    // Со звуком часы пойдут, когда его станет слышно.
                    let running = !s.status.paused && !s.audio_leads;
                    s.clock.set(at, running);
                }
                first
            });
            if first {
                shared.notify_ui();
            }
        }
    }

    /// Следующий кадр, который стоит рисовать; опоздавшие пропускает.
    fn next(
        &mut self,
        shared: &Shared,
    ) -> anyhow::Result<Option<(Option<Duration>, Picture, u64)>> {
        let mut state = shared.lock();
        loop {
            if state.quit {
                return Ok(None);
            }
            while !state.first && late(&state) {
                state.queue.pop_front();
                state.status.dropped += 1;
            }
            // Кадры кончились, а звук ещё идёт: последний кадр остаётся на экране.
            let tail = matches!(state.queue.front(), Some(Item::End)) && state.audio_leads;
            if (state.first || !state.status.paused) && !(tail && !state.first) {
                match state.queue.pop_front() {
                    Some(Item::Frame(at, picture)) => {
                        let generation = state.generation;
                        drop(state);
                        shared.update(|_| {});
                        return Ok(Some((Some(at), picture, generation)));
                    }
                    Some(Item::Preview(picture)) => {
                        return Ok(Some((None, picture, state.generation)));
                    }
                    Some(Item::End) => {
                        state.status.ended = true;
                        state.status.paused = true;
                        let end = state.status.duration.unwrap_or_else(|| state.clock.now());
                        state.clock.set(end, false);
                        drop(state);
                        self.keep_awake(false)?;
                        shared.notify_ui();
                        state = shared.lock();
                        continue;
                    }
                    None => {}
                }
            }
            state = shared.wait(state);
        }
    }

    /// Буфер, который композитор уже отпустил; `None`, если он держит все.
    fn free_buffer(&mut self, size: (u32, u32), gpu: bool) -> anyhow::Result<Option<usize>> {
        let fits = |b: &Buffer| b.size == size && matches!(b.pixels, Pixels::Gpu(_)) == gpu;
        // Видео сменило размер: старые картинки больше не нужны.
        self.buffers
            .retain(|b| fits(b) || b.busy.load(Ordering::Acquire));
        let deadline = Instant::now() + HOLD;
        loop {
            self.queue.dispatch_pending(&mut self.events)?;
            let free = |b: &Buffer| fits(b) && !b.busy.load(Ordering::Acquire);
            if let Some(i) = self.buffers.iter().position(free) {
                return Ok(Some(i));
            }
            if self.buffers.iter().filter(|b| fits(b)).count() < BUFFERS {
                let buffer = self.create(size, gpu)?;
                self.buffers.push(buffer);
                return Ok(Some(self.buffers.len() - 1));
            }
            if Instant::now() > deadline {
                return Ok(None);
            }
            self.read_events(Duration::from_millis(4))?;
        }
    }

    fn read_events(&mut self, time: Duration) -> anyhow::Result<()> {
        self.connection.flush()?;
        if let Some(guard) = self.queue.prepare_read() {
            let mut poll = libc::pollfd {
                fd: guard.connection_fd().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // Без события чтение отменяется вместе с `guard`.
            if unsafe { libc::poll(&mut poll, 1, time.as_millis() as i32) } > 0 {
                let _ = guard.read();
            }
        }
        Ok(())
    }

    fn create(&self, size: (u32, u32), gpu: bool) -> anyhow::Result<Buffer> {
        let qh = self.queue.handle();
        let busy = Arc::new(AtomicBool::new(false));
        let (width, height) = (size.0 as i32, size.1 as i32);
        let (buffer, pixels) = if gpu {
            let mut output = self
                .converter
                .as_ref()
                .context("no converter")?
                .output(size)?;
            let dmabuf = self.dmabuf.as_ref().context("no dmabuf")?;
            let fd = output.fd.take().context("no dmabuf descriptor")?;
            let params = dmabuf.create_params(&qh, ());
            params.add(
                fd.as_fd(),
                0,
                output.offset,
                output.stride,
                (output.modifier >> 32) as u32,
                output.modifier as u32,
            );
            let buffer = params.create_immed(
                width,
                height,
                gpu::FOURCC,
                Flags::empty(),
                &qh,
                busy.clone(),
            );
            params.destroy();
            (buffer, Pixels::Gpu(output))
        } else {
            let memory = software::Memory::new(size)?;
            let pool = self
                .shm
                .create_pool(memory.fd.as_fd(), width * height * 4, &qh, ());
            let format = wl_shm::Format::Xrgb8888;
            let buffer = pool.create_buffer(0, width, height, width * 4, format, &qh, busy.clone());
            pool.destroy();
            (buffer, Pixels::Cpu(memory))
        };
        Ok(Buffer {
            buffer,
            busy,
            pixels,
            size,
        })
    }

    fn keep_awake(&self, on: bool) -> anyhow::Result<()> {
        let mut s = self.surface.lock().unwrap_or_else(|e| e.into_inner());
        if s.awake.is_some() != on {
            s.keep_awake(on);
            drop(s);
            self.connection.flush()?;
        }
        Ok(())
    }

    fn commit(&mut self, index: usize, at: Option<Duration>) -> anyhow::Result<()> {
        let b = &self.buffers[index];
        {
            let s = self.surface.lock().unwrap_or_else(|e| e.into_inner());
            if !s.placed {
                // Интерфейс ещё не решил, где место видео.
                return Ok(());
            }
            b.busy.store(true, Ordering::Release);
            s.surface.attach(Some(&b.buffer), 0, 0);
            s.surface.damage_buffer(0, 0, i32::MAX, i32::MAX);
            s.surface.commit();
        }
        self.connection.flush()?;
        if std::env::var_os("CONCHY_PLAY_TRACE").is_some() {
            let wall = std::time::UNIX_EPOCH.elapsed().unwrap_or_default();
            match at {
                Some(at) => eprintln!("кадр {:.4} {:.4}", at.as_secs_f64(), wall.as_secs_f64()),
                None => eprintln!("эскиз {:.4}", wall.as_secs_f64()),
            }
        }
        Ok(())
    }
}

/// Следующему кадру тоже пора: показывать первый уже незачем.
fn late(state: &State) -> bool {
    matches!(state.queue.get(1), Some(Item::Frame(at, _)) if *at <= state.clock.now())
}

/// Ждёт времени кадра. `false` — кадр устарел: перемотка или закрытие.
fn wait_until(shared: &Shared, at: Duration, generation: u64) -> bool {
    let mut state = shared.lock();
    loop {
        if state.quit || state.generation != generation {
            return false;
        }
        if state.first {
            return true;
        }
        let left = at.saturating_sub(state.clock.now());
        if state.status.paused {
            state = shared.wait(state);
        } else if left.is_zero() {
            return true;
        } else {
            state = shared.wait_for(state, left);
        }
    }
}
