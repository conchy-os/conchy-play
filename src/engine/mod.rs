//! Движок плеера: всё, что интерфейс знает о видео.
//!
//! Интерфейс работает только с [`Engine`] и [`Status`], поэтому движок можно заменить,
//! не трогая окно. Картинку движок показывает сам — на своей поверхности под интерфейсом.

mod audio;
mod color;
mod decode;
mod gpu;
mod present;
mod shared;
mod skip;
mod software;
mod subtitles;
#[cfg(feature = "intel-vaapi")]
mod vaapi;

use std::path::PathBuf;
use std::time::Duration;

use futures::channel::mpsc::UnboundedSender;

pub use present::Window;

/// Прямоугольник видео в логических пикселях окна.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Place {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// Дорожка звука или субтитров, которую можно выбрать.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Track {
    pub id: u32,
    pub label: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DecoderKind {
    #[default]
    Cpu,
    Vulkan,
    #[cfg(feature = "intel-vaapi")]
    Vaapi,
}

#[derive(Clone, Debug, Default)]
pub struct Status {
    pub paused: bool,
    pub ended: bool,
    pub position: Duration,
    pub duration: Option<Duration>,
    /// Пропорции картинки; `None`, пока нет первого кадра.
    pub size: Option<(u32, u32)>,
    /// Какой декодер работает сейчас.
    pub decoder: DecoderKind,
    /// Есть звук, и его есть куда вывести.
    pub sound: bool,
    pub audio: Vec<Track>,
    pub audio_id: Option<u32>,
    pub subtitles: Vec<Track>,
    pub subtitles_id: Option<u32>,
    /// Текст, который сейчас нужно показать поверх видео.
    pub subtitle: Option<String>,
    pub shown: u64,
    pub dropped: u64,
    pub error: Option<String>,
}

pub trait Engine {
    fn set_paused(&self, paused: bool);
    fn seek(&self, to: Duration);
    fn set_audio(&self, id: u32);
    /// `None` — без субтитров.
    fn set_subtitles(&self, id: Option<u32>);
    /// Громкость от 0 до 1.
    fn set_volume(&self, volume: f32);
    fn place(&self, place: Place);
    fn status(&self) -> Status;
}

/// Открывает файл и начинает показ. `changed` сообщает, что [`Status`] стоит перечитать:
/// появился первый кадр, видео кончилось, случилась ошибка.
pub fn open(
    path: PathBuf,
    window: Window,
    changed: UnboundedSender<()>,
) -> anyhow::Result<Box<dyn Engine>> {
    Ok(Box::new(present::Player::new(path, window, changed)?))
}
