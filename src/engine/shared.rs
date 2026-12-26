//! Общее состояние потоков движка: часы, очередь кадров, команды.

use std::collections::VecDeque;
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use futures::channel::mpsc::UnboundedSender;
use rpv_core::VideoFrame;
use rpv_vkvideo::GpuFrame;

use super::Status;
use super::subtitles::{self, Cue};

/// Кадров наготове: хватает сгладить тяжёлый кадр и не держит лишнюю видеопамять.
pub const QUEUE: usize = 4;

/// Отставание, с которого пора пропускать кадры. Меньшее догоняется само.
const LATE: Duration = Duration::from_millis(60);

pub enum Picture {
    Gpu(Box<GpuFrame>),
    Cpu(Box<VideoFrame>),
}

pub enum Item {
    Frame(Duration, Picture),
    /// Ближайший кадр к месту перемотки: на экран сразу, пока точный ещё декодируется.
    Preview(Picture),
    End,
}

/// Часы воспроизведения. Стоят на паузе и после перемотки, пока нет кадра.
#[derive(Default)]
pub struct Clock {
    base: Duration,
    since: Option<Instant>,
}

impl Clock {
    pub fn now(&self) -> Duration {
        self.base + self.since.map_or(Duration::ZERO, |s| s.elapsed())
    }

    pub fn set(&mut self, at: Duration, running: bool) {
        self.base = at;
        self.since = running.then(Instant::now);
    }

    pub fn running(&self) -> bool {
        self.since.is_some()
    }

    /// Сдвигает идущие часы: видео плавно догоняет звук или ждёт его.
    pub fn shift(&mut self, by: f64) {
        let now = self.now().as_secs_f64() + by;
        self.set(Duration::from_secs_f64(now.max(0.0)), self.running());
    }

    pub fn run(&mut self, running: bool) {
        if running != self.since.is_some() {
            self.set(self.now(), running);
        }
    }
}

#[derive(Default)]
pub struct State {
    pub status: Status,
    pub clock: Clock,
    pub queue: VecDeque<Item>,
    /// Куда перемотать: забирает поток декодера.
    pub seek: Option<Duration>,
    /// Растёт с каждой перемоткой: готовый кадр от прежнего места не покажут.
    pub generation: u64,
    /// Следующий кадр показать сразу и пустить от него часы.
    pub first: bool,
    /// Часы ведёт звук: пускает их только он, когда его действительно слышно.
    pub audio_leads: bool,
    /// В файле есть звук, который удалось открыть: после перемотки часы снова ведёт он.
    pub has_audio: bool,
    /// Реплики дорожек субтитров по их номерам.
    pub cues: Vec<(u32, Vec<Cue>)>,
    pub quit: bool,
}

pub struct Shared {
    state: Mutex<State>,
    wake: Condvar,
    changed: UnboundedSender<()>,
}

impl Shared {
    pub fn new(changed: UnboundedSender<()>) -> Self {
        Self {
            state: Mutex::new(State {
                first: true,
                ..Default::default()
            }),
            wake: Condvar::new(),
            changed,
        }
    }

    pub fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Меняет состояние и будит потоки.
    pub fn update<T>(&self, change: impl FnOnce(&mut State) -> T) -> T {
        let result = change(&mut self.lock());
        self.wake.notify_all();
        result
    }

    pub fn wake(&self) {
        self.wake.notify_all();
    }

    pub fn wait<'a>(&self, state: MutexGuard<'a, State>) -> MutexGuard<'a, State> {
        self.wake.wait(state).unwrap_or_else(|e| e.into_inner())
    }

    pub fn wait_for<'a>(
        &self,
        state: MutexGuard<'a, State>,
        time: Duration,
    ) -> MutexGuard<'a, State> {
        match self.wake.wait_timeout(state, time) {
            Ok((state, _)) => state,
            Err(e) => e.into_inner().0,
        }
    }

    pub fn notify_ui(&self) {
        let _ = self.changed.unbounded_send(());
    }

    pub fn fail(&self, error: impl std::fmt::Display) {
        self.update(|s| s.status.error = Some(error.to_string()));
        self.notify_ui();
    }

    pub fn seek(&self, to: Duration) {
        self.restart(Some(to));
    }

    /// Повторяем с той же позиции. Новая перемотка пользователя важнее.
    pub fn retry(&self) {
        self.restart(None);
    }

    fn restart(&self, target: Option<Duration>) {
        self.update(|s| {
            let to = target.or(s.seek).unwrap_or_else(|| s.clock.now());
            let to = s.status.duration.map_or(to, |d| to.min(d));
            s.seek = Some(to);
            s.generation += 1;
            s.first = true;
            s.queue.clear();
            s.clock.set(to, false);
            s.status.ended = false;
            s.audio_leads = s.has_audio;
        });
    }

    /// Обновляет текст субтитров для кадра `at`; окно узнаёт, только если текст сменился.
    pub fn show_subtitle(&self, at: Duration) {
        let mut state = self.lock();
        let chosen = state.status.subtitles_id;
        let cues = state.cues.iter().find(|(id, _)| Some(*id) == chosen);
        let text = cues.and_then(|(_, cues)| subtitles::at(cues, at));
        if text != state.status.subtitle {
            state.status.subtitle = text;
            drop(state);
            self.notify_ui();
        }
    }

    /// Кадр `at` уже опоздал: компьютер занят, и лишнее лучше не декодировать вовсе.
    pub fn behind(&self, at: Duration) -> bool {
        let state = self.lock();
        !state.first && state.clock.running() && at + LATE < state.clock.now()
    }

    pub fn set_subtitles(&self, id: Option<u32>) {
        let at = self.update(|s| {
            s.status.subtitles_id = id;
            s.clock.now()
        });
        self.show_subtitle(at);
    }

    /// Новая дорожка подхватывается так же, как перемотка: с текущего места.
    pub fn set_audio(&self, id: u32) {
        let at = self.update(|s| {
            s.status.audio_id = Some(id);
            s.clock.now()
        });
        self.seek(at);
    }

    pub fn set_paused(&self, paused: bool) {
        self.update(|s| {
            s.status.paused = paused;
            if paused || !(s.first || s.audio_leads) {
                s.clock.run(!paused);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shared() -> Shared {
        Shared::new(futures::channel::mpsc::unbounded().0)
    }

    #[test]
    fn clock_stands_still_on_pause_and_after_seek() {
        let s = shared();
        s.update(|s| {
            s.first = false;
            s.clock.set(Duration::from_secs(5), true);
        });
        s.set_paused(true);
        let at = s.lock().clock.now();
        std::thread::sleep(Duration::from_millis(5));
        assert_eq!(s.lock().clock.now(), at);
        s.seek(Duration::from_secs(9));
        s.set_paused(false);
        std::thread::sleep(Duration::from_millis(5));
        // Кадра ещё нет — время не идёт.
        assert_eq!(s.lock().clock.now(), Duration::from_secs(9));
    }

    #[test]
    fn with_sound_the_clock_waits_for_it() {
        let s = shared();
        s.update(|s| {
            s.first = false;
            s.has_audio = true;
            s.audio_leads = true;
        });
        s.set_paused(true);
        s.set_paused(false);
        assert!(!s.lock().clock.running());
        // Звук кончился раньше видео — дальше часы идут сами.
        s.update(|s| s.audio_leads = false);
        s.set_paused(true);
        s.set_paused(false);
        assert!(s.lock().clock.running());
        s.seek(Duration::ZERO);
        assert!(s.lock().audio_leads);
    }

    #[test]
    fn frames_are_late_only_while_the_clock_runs() {
        let s = shared();
        let at = Duration::from_secs(1);
        s.update(|s| s.clock.set(Duration::from_secs(5), true));
        assert!(!s.behind(at), "первый кадр нужен всегда");
        s.update(|s| s.first = false);
        assert!(s.behind(at));
        assert!(!s.behind(Duration::from_secs(5)));
        s.set_paused(true);
        assert!(!s.behind(at));
    }

    #[test]
    fn decoder_retry_preserves_pause_and_pending_seek() {
        let s = shared();
        s.set_paused(true);
        s.seek(Duration::from_secs(5));
        s.update(|s| {
            s.queue.push_back(Item::End);
            s.clock.set(Duration::from_secs(2), false);
        });
        s.retry();
        let state = s.lock();
        assert_eq!(state.seek, Some(Duration::from_secs(5)));
        assert!(state.status.paused && state.first && state.queue.is_empty());
    }

    #[test]
    fn seek_drops_ready_frames_and_stays_inside_the_file() {
        let s = shared();
        s.update(|s| {
            s.status.duration = Some(Duration::from_secs(10));
            s.queue.push_back(Item::End);
        });
        s.seek(Duration::from_secs(99));
        let state = s.lock();
        assert!(state.queue.is_empty());
        assert_eq!(state.seek, Some(Duration::from_secs(10)));
        assert_eq!(state.generation, 1);
    }
}
