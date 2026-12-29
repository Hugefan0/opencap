//! The icon in the status area (Linux) or the notification area (Windows), with what one wants of the app while it has no
//! window. The icon shows how the bundled engine is, by a shape and not by its colour alone.

use opentag_desktop_core::engine::Phase;
use opentag_desktop_core::{Action, State, BUNDLED};
use tauri::image::Image;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Wry};

use crate::HasShell;

const SHOW: &str = "show";
const LAST: &str = "last";
const START: &str = "start";
const STOP: &str = "stop";
const QUIT: &str = "quit";

pub struct Tray {
    icon: TrayIcon<Wry>,
    plain: Image<'static>,
    last: MenuItem<Wry>,
    engine: Option<EngineItems>,
}

/// What is there only when the app brings an engine.
struct EngineItems {
    status: MenuItem<Wry>,
    start: MenuItem<Wry>,
    stop: MenuItem<Wry>,
}

impl Tray {
    pub fn new(app: &AppHandle, state: &State) -> tauri::Result<Self> {
        let item = |id: &str, text: &str, enabled| MenuItem::with_id(app, id, text, enabled, None::<&str>);
        let line = || PredefinedMenuItem::separator(app);
        let menu = Menu::new(app)?;
        let engine = match &state.engine {
            Some(status) => Some(EngineItems {
                status: item("status", &status.text, false)?,
                start: item(START, "Start the engine", true)?,
                stop: item(STOP, "Stop the engine", true)?,
            }),
            None => None,
        };
        let last = item(LAST, "Open", false)?;
        menu.append_items(&[&item(SHOW, "Show opentag", true)?, &last, &line()?])?;
        if let Some(EngineItems { status, start, stop }) = &engine {
            menu.append_items(&[status, start, stop, &line()?])?;
        }
        menu.append(&item(QUIT, if engine.is_some() { "Quit and stop the engine" } else { "Quit" }, true)?)?;

        let plain = app.default_window_icon().cloned().ok_or(tauri::Error::WindowNotFound)?.to_owned();
        let icon = TrayIconBuilder::with_id("opentag")
            .icon(plain.clone())
            .tooltip("opentag")
            .menu(&menu)
            // on Windows a left click shows the launcher; the status area of Linux has only the menu
            .show_menu_on_left_click(false)
            .on_menu_event(|app, event| chosen(app, event.id().as_ref()))
            .on_tray_icon_event(|tray, event| {
                let click = matches!(
                    event,
                    TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. }
                );
                if click {
                    tray.app_handle().shell().windows.show_launcher();
                }
            })
            .build(app)?;
        let tray = Self { icon, plain, last, engine };
        tray.draw(state);
        Ok(tray)
    }

    /// On the main thread. What cannot be drawn is drawn the next time.
    pub fn draw(&self, state: &State) {
        let last = state.settings.last.as_ref();
        let _ = self.last.set_text(last.map_or("Open".into(), |last| format!("Open {}", last.name)));
        let _ = self.last.set_enabled(last.is_some());
        let (Some(items), Some(engine)) = (&self.engine, &state.engine) else { return };
        let first_line = engine.text.lines().next().unwrap_or_default();
        let _ = items.status.set_text(first_line);
        let _ = items.start.set_enabled(!matches!(engine.phase, Phase::Starting | Phase::Running));
        let _ = items.stop.set_enabled(!matches!(engine.phase, Phase::Stopped | Phase::Stopping | Phase::Failed));
        let _ = self.icon.set_tooltip(Some(format!("opentag · {first_line}")));
        let _ = self.icon.set_icon(Some(marked(&self.plain, Mark::of(engine.phase))));
    }

    pub fn hide(&self) {
        let _ = self.icon.set_visible(false);
    }
}

fn chosen(app: &AppHandle, item: &str) {
    let shell = app.shell();
    let act = |action| shell.in_background(move |shell| shell.act(action).map(|_| ()));
    match item {
        SHOW => shell.windows.show_launcher(),
        LAST => shell.in_background(|shell| {
            let last = shell.app.state().settings.last;
            shell.open(last.map_or(BUNDLED.into(), |last| last.id).as_str())
        }),
        START => act(Action::StartEngine),
        STOP => act(Action::StopEngine),
        QUIT => shell.quit(),
        _ => {}
    }
}

/// What is drawn over the lower right corner of the icon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mark {
    None,
    /// A disc: it runs.
    Disc,
    /// A ring: it is about to.
    Ring,
    /// A triangle: look at it.
    Triangle,
}

impl Mark {
    fn of(phase: Phase) -> Self {
        match phase {
            Phase::Stopped => Self::None,
            Phase::Running => Self::Disc,
            Phase::Starting | Phase::Stopping => Self::Ring,
            Phase::Waiting | Phase::Failed => Self::Triangle,
        }
    }

    fn colour(self) -> [u8; 4] {
        match self {
            Self::None => [0; 4],
            Self::Disc => [0x2e, 0xb3, 0x64, 0xff],
            Self::Ring => [0x4c, 0x9a, 0xf0, 0xff],
            Self::Triangle => [0xf0, 0x8c, 0x1a, 0xff],
        }
    }

    /// Whether the mark covers this place of a square from -1 to 1; y goes down.
    fn covers(self, x: f32, y: f32) -> bool {
        let radius = x.hypot(y);
        match self {
            Self::None => false,
            Self::Disc => radius <= 0.8,
            Self::Ring => (0.45..=0.85).contains(&radius),
            Self::Triangle => (-0.9..=0.8).contains(&y) && x.abs() <= (y + 0.9) * 0.55,
        }
    }
}

/// The icon with a mark, which is half as wide and stands on a white disc so that it is seen on any ground.
fn marked(plain: &Image<'_>, mark: Mark) -> Image<'static> {
    let (width, height) = (plain.width(), plain.height());
    let mut pixels = plain.rgba().to_vec();
    let half = width.min(height) as f32 / 4.0;
    let (cx, cy) = (width as f32 - half, height as f32 - half);
    if mark != Mark::None {
        for (n, pixel) in pixels.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let (column, row) = (n as u32 % width, n as u32 / width);
            let (x, y) = ((column as f32 + 0.5 - cx) / half, (row as f32 + 0.5 - cy) / half);
            if mark.covers(x, y) {
                pixel.copy_from_slice(&mark.colour());
            } else if x.hypot(y) <= 1.0 {
                pixel.fill(0xff);
            }
        }
    }
    Image::new_owned(pixels, width, height)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_marks_differ_without_their_colour() {
        let plain = Image::new_owned(vec![7; 32 * 32 * 4], 32, 32);
        let shape = |mark: Mark| -> Vec<bool> {
            let image = marked(&plain, mark);
            assert_eq!((image.width(), image.height(), image.rgba().len()), (32, 32, 32 * 32 * 4));
            image.rgba().as_chunks::<4>().0.iter().map(|pixel| *pixel == mark.colour()).collect()
        };
        let shapes = [Mark::Disc, Mark::Ring, Mark::Triangle].map(shape);
        for (n, one) in shapes.iter().enumerate() {
            assert!(one.iter().filter(|set| **set).count() > 50, "mark {n} is seen");
            for other in &shapes[n + 1..] {
                let differ = one.iter().zip(other).filter(|(a, b)| a != b).count();
                assert!(differ > 40, "marks look alike: {differ}");
            }
        }
        // the icon itself stays, in three of its four corners
        assert_eq!(marked(&plain, Mark::None).rgba(), plain.rgba());
        assert_eq!(marked(&plain, Mark::Disc).rgba()[..32 * 4 * 16], plain.rgba()[..32 * 4 * 16]);
    }
}
