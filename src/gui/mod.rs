//! The inboxctl GUI: a winit window, a CPU-rasterized frame, and a wgpu
//! blit to the surface. Search and synchronization run on worker threads;
//! drawing and interaction stay on winit's UI thread.
//!
//! Everything the window needs from the operating system itself lives
//! behind `platform`: the menu bar, the Dock icon, the clipboard, the file
//! panels, the native HTML view. That module is `macos` on a macOS build
//! and `portable` everywhere else.

mod about;
mod app;
mod clipboard;
mod clock;
mod compose;
mod draw;
mod edited_file;
mod events;
#[cfg(feature = "external-editors")]
use crate::shared::editor_backend;
mod folder_state;
mod font;
pub mod gpubench;
mod help;
mod keys;
mod layout;
mod link;
mod layout_state;
mod menu;
mod message_details;
mod slow_query_log;
mod open_panel;
mod panes;
mod present;
pub(crate) mod reply;
mod scope;
mod settle;
mod stall;
mod sync_workers;
pub mod theme;
pub mod uibench;
mod undo;
mod view_state;
mod webview;
mod widgets;
mod window_state;
mod workers;

#[cfg(target_os = "macos")]
pub(crate) mod macos;
#[cfg(target_os = "macos")]
pub(crate) use macos as platform;

#[cfg(not(target_os = "macos"))]
pub(crate) mod portable;
#[cfg(not(target_os = "macos"))]
pub(crate) use portable as platform;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::error::Error;
use std::ops::Range;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use winit::application::ApplicationHandler;
use winit::dpi::{LogicalPosition, LogicalSize};
use winit::event::{
    ElementState, KeyEvent, Modifiers, MouseButton, MouseScrollDelta, TouchPhase, WindowEvent,
};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::NamedKey;
use winit::window::{CursorIcon, Window, WindowId};

use crate::protocol::autoconfig;
use crate::rules::badge::{Badge, BadgeRules, CountPaint};
use crate::rules::display_rules::{self, DisplayRules, Rewrite};
use crate::settings::config::{self, Config};
use crate::control;
use crate::content::email::{Account, FolderRole, Protocol};
use crate::labels::gui as lb;
use crate::content::markdown;
use crate::rules::rules_engine::{RuleSet, rules_file_path};
use crate::store::{CountSite, EmailStore, ListedRow, ShownMessage};
use crate::sync::{self, ProgressThrottle, SyncScope, SyncStage, SyncSummary};

use clock::Clock;
use compose::{ComposeLayout, ComposeState};
use draw::Canvas;
use font::TextRenderer;
use keys::{
    ConfigAction, DeveloperAction, FoldAction, FolderAction, FolderCommand, HelpAction, HintFor, KeyFlow, KeyPress,
    ListAction, MarkAction, MarkTarget, NewAction, OptionAction, SearchAction, SearchMode,
};
use crate::settings::layout_spec::{Dynamic, Layout as LayoutSpec, Pane};
use layout::{Content, Frame, Layouts, Splitter};
use present::Presenter;
use reply::ReplyKind;
use widgets::body::{BodyView, Saveable};
use widgets::confirm::{Confirm, ConfirmAction, ConfirmChoice, ConfirmClick};
use widgets::completion::{Candidate, UseRecord};
use widgets::editor::EditorView;
use widgets::links::LinksView;
use widgets::help::{Followed, HelpView};
use widgets::messages_list::MessagesList;
use widgets::picker::{Picker, PickerAction, PickerClick, PickerItem};
use widgets::prompt::{Prompt, PromptAction, PromptClick};
use widgets::message_box::{MessageBox, MessageBoxAction};
use widgets::wizard::{Draft, Wizard, WizardAction};
use widgets::screen_text::ScreenSelection;
use widgets::text_input::{ClipAction, EmacsMap, TextInput, TextInputAction};
use widgets::tree::{TreeClick, TreeGroup, TreeView};
use widgets::{UiMetrics, style};

use app::*;
use edited_file::*;
use events::*;
use scope::*;
use settle::*;
use sync_workers::*;
use undo::*;
use workers::*;

/// The arrangement to draw the panes in: what `[ui] layout` says, or the
/// one an older version's `o 3` was left on, or the one the window opens
/// in. An arrangement that cannot be read is reported and passed over, in
/// place of opening a window with no panes in it.
fn layout_spec_for(config: &Config, chosen: Option<&str>) -> LayoutSpec {
    match config.layout() {
        Ok(Some(layout)) => return layout,
        Ok(None) => {}
        Err(error) => crate::debug_log!("{}", crate::labels::diagnostics::warning_keeping_current_arrangement(&error)),
    }
    let Some(chosen) = chosen else { return LayoutSpec::default() };
    LayoutSpec::parse(chosen).unwrap_or_else(|error| {
        crate::debug_log!("{}", crate::labels::diagnostics::warning_restored_arrangement_not_readable(&error));
        LayoutSpec::default()
    })
}

/// Puts the named theme into effect. A name no built-in and no theme file
/// answers to leaves the colors as they are rather than refusing to start.
fn apply_theme(name: &str) {
    if let Err(error) = theme::set(name) {
        crate::debug_log!("{}", crate::labels::diagnostics::warning_keeping_current_theme(&error));
    }
}

/// Opens the window. `activate` is false for a run that must not take the
/// desktop's focus, such as a run started by a script.
pub fn run(config: Config, activate: bool) -> Result<(), Box<dyn Error>> {
    clipboard::install_platform();
    crate::shared::widgets::style::install(theme::widget_style);
    if let Err(error) = theme::materialize() {
        crate::debug_log!("{}", crate::labels::diagnostics::warning_theme_files_not_written(&error));
    }
    apply_theme(&config.ui.theme);
    config.apply_flags();
    // The writable open is what creates the store and runs its migrations;
    // it is dropped here, before the window exists. What the event loop
    // keeps is read-only, so no key press can end up behind a writer.
    drop(EmailStore::open_default()?);
    let store = EmailStore::open_read_only(EmailStore::default_path())?;
    let text = TextRenderer::load_with(&config.ui.font.families, platform::monospace_families())?;

    let mut event_loop_builder = EventLoop::<UserEvent>::with_user_event();
    platform::activate_on_launch(&mut event_loop_builder, activate);
    let event_loop = event_loop_builder.build()?;
    event_loop.set_control_flow(ControlFlow::Wait);
    let mut app = App::new(config, store, text, event_loop.create_proxy())?;
    // Before the loop runs: the URL that launched the app arrives while
    // the app finishes launching.
    install_link_handler(event_loop.create_proxy());
    spawn_file_watcher(
        "rules-watch",
        rules_file_path(),
        event_loop.create_proxy(),
        UserEvent::RulesFileChanged,
    );
    spawn_file_watcher(
        "display-rules-watch",
        display_rules::display_rules_file_path(),
        event_loop.create_proxy(),
        UserEvent::DisplayRulesFileChanged,
    );
    spawn_file_watcher(
        "config-watch",
        config::user_config_path(),
        event_loop.create_proxy(),
        UserEvent::ConfigFileChanged,
    );
    spawn_capture_watcher(event_loop.create_proxy());
    if app.config.remote.enabled {
        start_control_socket(&app.config.remote.socket, event_loop.create_proxy());
    }
    app.start()?;
    // A first start has no mail to show and no folder to show it in; the
    // wizard is what the window opens on until an account is configured.
    if app.config.accounts.is_empty() {
        app.open_connection_wizard();
    }
    // Messages a command-line sync (or a session that ended mid-run) left
    // queued are still waiting; classify them now rather than at whatever
    // mark or sync happens to come first.
    app.queue_reclassify();

    // Which accounts are past their first synchronization, so a routine
    // pass is not written where an empty list's rows would be.
    app.note_established_accounts();

    start_sync_workers(&app.config, event_loop.create_proxy(), &app.sync_epoch);
    event_loop.run_app(&mut app)?;
    match app.error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

/// Passes each `inboxctl://` URL the system hands the app to the window.
/// A URL that names nothing is logged and dropped.
fn install_link_handler(proxy: EventLoopProxy<UserEvent>) {
    platform::links::install(move |url| match link::parse(&url) {
        Some(link) => {
            if proxy.send_event(UserEvent::OpenLink(link)).is_err() {
                crate::debug_log!("{}", crate::labels::diagnostics::warning_link_dropped(&url));
            }
        }
        None => crate::debug_log!("{}", crate::labels::diagnostics::warning_link_not_understood(&url)),
    });
}

/// Opens the control socket and points it at this window.
///
/// A socket that cannot be opened is reported and nothing more: the window
/// is what the reader came for, and it opens with or without a way to be
/// scripted.
fn start_control_socket(configured: &str, proxy: EventLoopProxy<UserEvent>) {
    let path = match control::socket_path(configured) {
        Ok(path) => path,
        Err(error) => {
            crate::debug_log!("{}", crate::labels::diagnostics::warning_control_socket_no_usable_path(&error));
            return;
        }
    };
    let dispatch: control::Dispatch =
        Box::new(move |envelope| proxy.send_event(UserEvent::Control(envelope)).is_ok());
    match control::server::serve(&path, dispatch) {
        Ok(()) => crate::debug_log!("{}", crate::labels::diagnostics::control_socket_listening(path.display())),
        Err(error) => crate::debug_log!("{}", crate::labels::diagnostics::warning_control_socket_at_not_open(path.display(), &error)),
    }
}
