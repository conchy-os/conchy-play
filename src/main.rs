//! conchy-play — плеер Conchy OS.

mod engine;
mod folder;
mod glass;
mod lang;
mod theme;
mod view;

use std::path::PathBuf;

use gpui::{
    App, AppContext as _, Bounds, WindowBackgroundAppearance, WindowBounds, WindowOptions, px, size,
};

const HELP: &str = "conchy-play — плеер Conchy OS

Использование: conchy-play [ФАЙЛ]

  Пробел           пауза
  ← →              перемотка на 5 секунд
  Shift+← →        перемотка на минуту
  ↑ ↓              громкость
  M                выключить звук
  T                звук и субтитры
  V                субтитры: следующие или выключить
  PgUp PgDn        соседнее видео в папке
  Home             в начало
  F, двойной клик  полный экран
  Ctrl+O           открыть файл
  Esc, Q           выйти

Цвета берутся из темы Conchy (~/.config/conchy/theme.kdl).";

fn main() {
    let mut path = None;
    for arg in std::env::args_os().skip(1) {
        match arg.to_str() {
            Some("-h" | "--help") => return println!("{HELP}"),
            _ => {
                let arg = PathBuf::from(arg);
                path = Some(std::path::absolute(&arg).unwrap_or(arg));
            }
        }
    }

    gpui_platform::application()
        .with_assets(assets::Assets)
        .run(move |cx: &mut App| {
            theme::init(cx);
            ui::init(cx);
            cx.on_window_closed(|cx, _| {
                if cx.windows().is_empty() {
                    cx.quit();
                }
            })
            .detach();
            let bounds = Bounds::centered(None, size(px(1100.), px(700.)), cx);
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                app_id: Some("conchy-play".into()),
                window_min_size: Some(size(px(360.), px(240.))),
                window_background: WindowBackgroundAppearance::Transparent,
                ..Default::default()
            };
            let opened = cx.open_window(options, |window, cx| {
                cx.new(|cx| view::Player::new(path, window, cx))
            });
            if let Err(err) = opened {
                eprintln!("conchy-play: {err:#}");
                cx.quit();
            }
            cx.activate(true);
        });
}
