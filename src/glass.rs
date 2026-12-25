//! Стекло Conchy: полупрозрачный фон, под которым композитор размывает обои.
//!
//! Размытие программа просит сама (`ext-background-effect`), правила для неё не нужны.
//! Композитор не умеет — фон остаётся сплошным.

use gpui::{App, Hsla, Window};
use raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle};
use ui::ActiveTheme as _;
use wayland_backend::client::{Backend, ObjectId};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{
    wl_compositor::WlCompositor, wl_region::WlRegion, wl_registry::WlRegistry,
    wl_surface::WlSurface,
};
use wayland_client::{Connection, Dispatch, Proxy as _, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::ext::background_effect::v1::client::{
    ext_background_effect_manager_v1::{self, Capability, ExtBackgroundEffectManagerV1},
    ext_background_effect_surface_v1::ExtBackgroundEffectSurfaceV1,
};

#[derive(Default)]
struct Support {
    blur: bool,
}

impl Dispatch<WlRegistry, GlobalListContents> for Support {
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
impl Dispatch<ExtBackgroundEffectManagerV1, ()> for Support {
    fn event(
        state: &mut Self,
        _: &ExtBackgroundEffectManagerV1,
        event: ext_background_effect_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let ext_background_effect_manager_v1::Event::Capabilities { flags } = event {
            state.blur = matches!(flags, WEnum::Value(f) if f.contains(Capability::Blur));
        }
    }
}
delegate_noop!(Support: WlCompositor);
delegate_noop!(Support: ignore WlSurface);
delegate_noop!(Support: WlRegion);
delegate_noop!(Support: ExtBackgroundEffectSurfaceV1);

struct Effect {
    connection: Connection,
    surface: ExtBackgroundEffectSurfaceV1,
    /// Всё окно: лишнее композитор обрежет.
    everything: WlRegion,
}

/// Размытие под окном.
#[derive(Default)]
pub struct Glass {
    effect: Option<Effect>,
    on: bool,
}

impl Glass {
    pub fn new(window: &Window) -> Self {
        Self {
            effect: request(window),
            on: false,
        }
    }

    /// Включает размытие, если композитор умеет; применится со следующим кадром окна.
    /// Возвращает, стеклянный ли фон.
    pub fn set(&mut self, on: bool) -> bool {
        let Some(effect) = &self.effect else {
            return false;
        };
        if self.on != on {
            self.on = on;
            effect
                .surface
                .set_blur_region(on.then_some(&effect.everything));
            let _ = effect.connection.flush();
        }
        on
    }
}

fn request(window: &Window) -> Option<Effect> {
    let (RawDisplayHandle::Wayland(display), RawWindowHandle::Wayland(surface)) = (
        HasDisplayHandle::display_handle(window).ok()?.as_raw(),
        HasWindowHandle::window_handle(window).ok()?.as_raw(),
    ) else {
        return None;
    };
    // Соединение принадлежит GPUI и живёт дольше окна.
    let backend = unsafe { Backend::from_foreign_display(display.display.as_ptr().cast()) };
    let connection = Connection::from_backend(backend);
    let (globals, mut queue) = registry_queue_init::<Support>(&connection).ok()?;
    let qh = queue.handle();
    let manager: ExtBackgroundEffectManagerV1 = globals.bind(&qh, 1..=1, ()).ok()?;
    let compositor: WlCompositor = globals.bind(&qh, 1..=6, ()).ok()?;
    let mut support = Support::default();
    queue.roundtrip(&mut support).ok()?;
    if !support.blur {
        return None;
    }
    let id = unsafe { ObjectId::from_ptr(WlSurface::interface(), surface.surface.as_ptr().cast()) };
    let surface = WlSurface::from_id(&connection, id.ok()?).ok()?;
    let everything = compositor.create_region(&qh, ());
    everything.add(0, 0, i32::MAX / 2, i32::MAX / 2);
    let surface = manager.get_background_effect(&surface, &qh, ());
    Some(Effect {
        connection,
        surface,
        everything,
    })
}

/// Фон окна: то же стекло, что у оболочки, или сплошной цвет темы.
pub fn background(glass: bool, cx: &App) -> Hsla {
    let theme = cx.theme();
    if glass {
        theme.blurred_surface(None)
    } else {
        theme.colors().background
    }
}
