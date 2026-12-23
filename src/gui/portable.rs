//! Platform services outside macOS, with stubs for unsupported features.

use crate::settings::config::AltGr;
use winit::event_loop::EventLoopBuilder;
use winit::window::{Window, WindowAttributes};

/// The modifier a chord is named by here, which is what the windows
/// write when they name one.
pub const ACCEL: &str = "Ctrl";

pub fn monospace_families() -> &'static [fontdb::Family<'static>] {
    use fontdb::Family::{Monospace, Name};
    if cfg!(target_os = "windows") {
        &[Name("Consolas"), Name("Cascadia Mono"), Monospace]
    } else {
        &[
            Monospace,
            Name("DejaVu Sans Mono"),
            Name("Liberation Mono"),
            Name("Noto Sans Mono"),
        ]
    }
}

/// Nothing routes a URL, so a link press does nothing.
pub fn open_external(_url: &str) {}

pub fn activate_on_launch<T>(_builder: &mut EventLoopBuilder<T>, _activate: bool) {}

pub fn window_attributes(attributes: WindowAttributes, _altgr: AltGr) -> WindowAttributes {
    attributes
}

pub fn set_option_as_alt(_window: &Window, _altgr: AltGr) {}

#[cfg(target_os = "linux")]
pub mod clipboard {
    use arboard::{Clipboard, Error};
    use image::{ExtendedColorType, ImageEncoder, codecs::png::PngEncoder};
    use std::cell::RefCell;

    // Keep the selection owner alive between events so other apps can paste.
    thread_local! {
        static CLIPBOARD: RefCell<Option<Clipboard>> = const { RefCell::new(None) };
    }

    fn with_clipboard<T>(action: impl FnOnce(&mut Clipboard) -> Result<T, Error>) -> Option<T> {
        CLIPBOARD.with_borrow_mut(|slot| {
            if slot.is_none() {
                *slot = Clipboard::new().ok();
            }
            action(slot.as_mut()?).ok()
        })
    }

    pub fn read_text() -> Option<String> {
        with_clipboard(Clipboard::get_text)
    }

    pub fn write_text(text: &str) {
        let _ = with_clipboard(|clipboard| clipboard.set_text(text));
    }

    #[cfg_attr(test, allow(dead_code))]
    pub fn read_image() -> Option<(String, Vec<u8>)> {
        let image = with_clipboard(Clipboard::get_image)?;
        let mut bytes = Vec::new();
        PngEncoder::new(&mut bytes)
            .write_image(
                &image.bytes,
                image.width.try_into().ok()?,
                image.height.try_into().ok()?,
                ExtendedColorType::Rgba8,
            )
            .ok()?;
        Some(("png".into(), bytes))
    }
}

#[cfg(not(target_os = "linux"))]
pub mod clipboard {
    pub fn read_text() -> Option<String> {
        None
    }

    pub fn write_text(_text: &str) {}

    #[cfg_attr(test, allow(dead_code))]
    pub fn read_image() -> Option<(String, Vec<u8>)> {
        None
    }
}

pub mod codes {
    /// Nowhere to hand a verification code, so one found in a message is
    /// left where the reader can read it: on the message.
    pub fn deliver(_title: &str, _body: &str, _identifier: &str) {}
}

pub mod icon {
    pub fn apply_app_icon() {}

    pub fn set_badge(_marks: &[crate::rules::badge::Mark]) {}
}

pub mod keys {
    use crate::settings::config::AltGr;
    use winit::event::{KeyEvent, Modifiers};
    use winit::keyboard::Key;

    /// Nothing composes a chord's key into another one, so the press's own
    /// key is the unmodified key.
    pub fn key_without_option(_event: &KeyEvent, _modifiers: &Modifiers, _alt: bool) -> Option<Key> {
        None
    }

    /// Here AltGr is its own modifier (ISO Level3 Shift), never reported as
    /// Alt, so the summary flag already means what it says.
    pub fn alt_is_meta(_event: &KeyEvent, modifiers: &Modifiers, _altgr: AltGr) -> bool {
    modifiers.state().alt_key()
}

pub struct Typed {
    pub key: Key,
    pub text: String,
    pub leading: bool,
}

/// The window reports AltGr and dead-key composition in the event's
/// own text, so there is nothing for the layout to add.
pub fn layout_text(_event: &KeyEvent, _modifiers: &Modifiers, _alt: bool) -> Option<Typed> {
    None
}
}

pub mod links {
    /// Nothing registers the scheme here, so no URL arrives.
    pub fn install(_dispatch: impl Fn(String) + 'static) {}
}

pub mod menu {
    use crate::gui::menu::MenuCommand;

    /// No menu bar to build, so no item to pick and nothing to dispatch.
    pub fn install(_keymap: &crate::gui::keys::Keymap, _dispatch: impl Fn(MenuCommand) + 'static) {}
}

pub mod open_panel {
    use std::path::PathBuf;

    /// Without a panel to ask with, nothing is chosen; files still reach the
    /// composer by being dropped on it.
    #[cfg_attr(test, allow(dead_code))]
    pub fn files() -> Vec<PathBuf> {
        Vec::new()
    }

    /// Without a panel to ask with, the files land in the Downloads
    /// folder.
    #[cfg_attr(test, allow(dead_code))]
    pub fn directory(_message: &str) -> Option<PathBuf> {
        crate::content::downloads::folder()
    }
}

pub mod save_panel {
    use std::path::PathBuf;

    /// Without a panel to ask with, the file keeps the name the message gave
    /// it and lands in the Downloads folder, beside a numbered copy when that
    /// name is taken.
    pub fn destination(suggested: &str) -> Option<PathBuf> {
        let folder = crate::content::downloads::folder()?;
        Some(crate::content::downloads::free_path(&folder, &crate::content::downloads::bare_name(suggested)))
    }
}

pub mod titlebar {
    use winit::window::Window;

    /// The title bar is the system's to paint here.
    pub fn tint(_window: &Window) {}
}

pub mod webview {
    use crate::gui::draw::Rect;
    use crate::gui::webview::{Blocking, Still};
    use winit::window::Window;

    /// No native HTML view, so message bodies fall back to the canvas's own
    /// rendering: this one never constructs.
    pub struct HtmlView {}

    impl HtmlView {
        pub fn new(_window: &std::sync::Arc<Window>) -> Option<Self> {
            None
        }
        pub fn take_linked_part(&self) -> Option<String> {
            None
        }
        pub fn set_frame(&self, _rect: Rect, _scale: f64) {}
        pub fn set_visible(&self, _visible: bool) {}
        pub fn load(&mut self, _id: i64, _html: &str, _blocking: Blocking) {}
        pub fn replace(&mut self, _id: i64, _html: &str, _blocking: Blocking) {}
        pub fn loaded(&self) -> Option<(i64, Blocking)> {
            None
        }
        pub fn showing(&self) -> Option<(i64, Blocking)> {
            None
        }
        pub fn awaiting_page(&self) -> bool {
            false
        }
        pub fn scroll_by(&self, _points: f64) {}
        pub fn follow_line(&mut self, _line: usize) {}
        pub fn capture_still(&self, _window: &std::sync::Arc<Window>) {}
        pub fn still(&self) -> Option<std::rc::Rc<Still>> {
            None
        }
        pub fn clear_still(&self) {}
        pub fn watch_selection(&mut self) {}
        pub fn selection_html(&self) -> Option<String> {
            None
        }
    }
}

/// The operating system's release: `PRETTY_NAME` from `/etc/os-release`
/// where there is one, and nothing anywhere else yet.
pub fn os_version() -> Option<String> {
    let release = std::fs::read_to_string("/etc/os-release").ok()?;
    let line = release.lines().find_map(|line| line.strip_prefix("PRETTY_NAME="))?;
    let value = line.trim().trim_matches('"');
    (!value.is_empty()).then(|| value.to_string())
}
