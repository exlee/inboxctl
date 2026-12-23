//! The Connection Wizard: the modal that takes an account's server
//! settings and hands back the `[[accounts]]` block for them.
//!
//! It opens by itself on a start with no account configured, because a
//! folder tree with nothing in it is not somewhere a first reader can get
//! anywhere from. Four steps: the account, the server its mail is read
//! from, the server its mail is sent through, and what all of that came
//! to. Opened once accounts exist, it offers those first, so the same
//! sheet that adds one is the one that corrects one.
//!
//! The last step opens both conversations and stops after the login, so a
//! host, a port, a security setting or a password that is wrong is named
//! before it reaches the file.
//!
//! The window behind it is dimmed and the frame carries a shadow, so what
//! is in front and what is waiting are told apart at a glance. Every step
//! ends in two buttons, which are the last stop of the keyboard's Tab, so
//! the way on is on screen instead of remembered. A row that holds one of
//! a fixed set of values opens a menu of them.
//!
//! Only settings typed in by hand are collected here. Passwords do not go
//! into the file: the block names `auth = "password"` and the two secrets
//! travel back to the caller, which puts them in the credential cache.

use winit::keyboard::NamedKey;

use crate::labels::wizard as lb;

use super::super::draw::{Canvas, Color, Rect};
use super::super::font::TextRenderer;
use super::super::keys::KeyPress;
use super::text_input::{TextInput, TextInputAction};
use super::{style, CharWidths, Measure, UiMetrics};
use crate::shared::widgets::wrap::{wrap_each, BreakRule};
use crate::shared::widgets::focus;
use crate::shared::widgets::modal::{
    draw_button, draw_modal_frame, draw_modal_header, draw_scrim, modal_rect, ModalWidth,
};

/// Which value a row carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowKey {
    /// Which provider's servers to open on, or "Other" for typed-in ones.
    Provider,
    Name,
    Address,
    IncomingProtocol,
    IncomingHost,
    IncomingPort,
    IncomingSecurity,
    IncomingUsername,
    IncomingPassword,
    OutgoingHost,
    OutgoingPort,
    OutgoingSecurity,
    OutgoingUsername,
    OutgoingPassword,
}

/// The steps, in the order they are walked.
const ACCOUNT: usize = 0;
const INCOMING: usize = 1;
const OUTGOING: usize = 2;
const REVIEW: usize = 3;
const STEPS: usize = 4;

const STEP_TITLES: [&str; STEPS] =
    [lb::STEP_ACCOUNT, lb::STEP_INCOMING, lb::STEP_OUTGOING, lb::STEP_REVIEW];

/// The reading protocols offered, as they are drawn and as they are
/// written into the file.
const PROTOCOLS: [(&str, &str); 3] =
    [(lb::PROTOCOL_IMAP, "imap"), (lb::PROTOCOL_JMAP, "jmap"), (lb::PROTOCOL_POP3, "pop3")];

const SECURITIES: [(&str, &str); 3] =
    [(lb::SECURITY_TLS, "tls"), (lb::SECURITY_STARTTLS, "start_tls"), (lb::SECURITY_NONE, "none")];

/// The written form of the provider row when no preset is chosen.
const OTHER_PROVIDER: &str = lb::OTHER_PROVIDER;

/// How wide the sheet may be.
const WIDTH: ModalWidth = ModalWidth { share: 0.62, min: 420.0, max: 680.0 };

/// What the wizard hands back once its last step is taken: the block to
/// add to the settings file, and the two passwords, which are kept out of
/// it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Draft {
    /// The account's name, which is how the saved account is found again
    /// once the file has been read back.
    pub name: String,
    /// A `[[accounts]]` block, ready to append to the settings file.
    pub toml: String,
    pub incoming_password: String,
    pub outgoing_password: String,
    /// The account this replaces, as its place in the configured accounts.
    /// `None` adds one instead.
    pub replaces: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WizardAction {
    /// Something moved or changed; repaint.
    Changed,
    /// The last step was taken.
    Finish(Box<Draft>),
    /// The reader took up the link to the provider's password page. The
    /// caller opens it in a browser.
    OpenGuide(String),
    /// The reader asked whether the two servers answer. The caller opens
    /// the conversations off the event-loop thread and reports back
    /// through [`Wizard::probe_finished`].
    Test(Box<Draft>),
    /// The first step was left with this address. The caller looks its
    /// servers up off the event-loop thread and reports back through
    /// [`Wizard::discovery_finished`]. The rows already hold the preset
    /// or the derived guess, so nothing waits on the answer.
    Discover(String),
    /// The wizard was left.
    Cancel,
    Pass,
}

/// Where the keyboard is: on one of the step's rows, or on one of the two
/// buttons every step ends with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stop {
    Row(usize),
    /// A step back, and off the first step, out of the wizard.
    Back,
    /// The link to the provider's password page, where there is one.
    Guide,
    /// Opens both conversations and reports what they said. Review only.
    Test,
    /// A step on, and off the last step, the save.
    Next,
}

/// What the last connection test is doing, or said.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Probe {
    /// Nothing has been asked yet.
    Idle,
    /// Carries what it is waiting on.
    Running(String),
    Passed(String),
    Failed(String),
}

/// What the server lookup started on leaving the first step is doing, or
/// where its answer came from. A lookup that finds nothing goes back to
/// [`Lookup::Idle`]: the derived hosts are still on screen and still
/// editable, so there is nothing to report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lookup {
    Idle,
    Running,
    /// Where the settings now in the rows came from.
    Answered(String),
}

/// Which sheet the modal is showing: the accounts already configured, or
/// the form over one of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    /// The list the wizard opens on when accounts exist.
    Pick,
    Form,
}

/// One account already in the settings file, as the wizard needs it: what
/// to call it in the list, what to put in the rows, and how its two
/// servers say they log in.
pub struct Existing {
    /// Its place in the configured accounts, which is the block the save
    /// rewrites.
    index: usize,
    label: String,
    values: Vec<(RowKey, String)>,
    incoming_auth: String,
    outgoing_auth: String,
}

impl Existing {
    /// Reads one configured account into the shape the rows take. The
    /// password is not among the values: it is in the credential cache,
    /// which hands nothing back for display, so the field opens empty and
    /// an empty one leaves the stored password where it is.
    pub fn of(index: usize, account: &crate::content::email::Account) -> Self {
        let incoming = &account.incoming;
        let outgoing = &account.outgoing;
        Existing {
            index,
            label: format!("{} ({})", account.name, account.email_address.0),
            values: vec![
                (RowKey::Name, account.name.clone()),
                (RowKey::Address, account.email_address.0.clone()),
                (RowKey::IncomingProtocol, incoming.protocol.as_str().to_string()),
                (RowKey::IncomingHost, incoming.host.clone()),
                (RowKey::IncomingPort, incoming.port.to_string()),
                (RowKey::IncomingSecurity, incoming.security.as_str().to_string()),
                (RowKey::IncomingUsername, incoming.username.clone()),
                (RowKey::OutgoingHost, outgoing.host.clone()),
                (RowKey::OutgoingPort, outgoing.port.to_string()),
                (RowKey::OutgoingSecurity, outgoing.security.as_str().to_string()),
                (RowKey::OutgoingUsername, outgoing.username.clone()),
                (
                    RowKey::Provider,
                    crate::protocol::autoconfig::PRESETS
                        .iter()
                        .find(|preset| {
                            Some(preset.oauth_provider())
                                == incoming.auth.oauth2().and_then(|o| o.provider.as_deref())
                                || preset.incoming.host == incoming.host
                        })
                        .map(|preset| preset.label)
                        .unwrap_or(OTHER_PROVIDER)
                        .to_string(),
                ),
            ],
            incoming_auth: written_auth(&incoming.auth),
            outgoing_auth: written_auth(&outgoing.auth),
        }
    }
}

/// How an auth method is spelled in the settings file, so an account that
/// logs in by running a command keeps doing that when something else about
/// it is edited.
fn written_auth(auth: &crate::content::email::AuthMethod) -> String {
    use crate::content::email::AuthMethod;
    match auth {
        AuthMethod::Password => STORED_AUTH.to_string(),
        AuthMethod::PasswordCommand(command) => {
            format!("{{ password_command = {} }}", quoted(command))
        }
        AuthMethod::OAuth2(oauth) => oauth_auth(
            oauth.provider.as_deref().unwrap_or_default(),
            &oauth.client_id,
            oauth.client_secret.as_deref().unwrap_or_default(),
        ),
        AuthMethod::Other(name) => quoted(name),
    }
}

/// An `auth = { oauth2 = ... }` block. The provider settles the endpoints
/// and the scopes, so what the reader has to give is the registration
/// their own installation authenticates as.
fn oauth_auth(provider: &str, client_id: &str, client_secret: &str) -> String {
    let mut block = String::from("{ oauth2 = { ");
    if !provider.trim().is_empty() {
        block.push_str(&format!("provider = {}, ", quoted(provider.trim())));
    }
    block.push_str(&format!("client_id = {}", quoted(client_id.trim())));
    if !client_secret.trim().is_empty() {
        block.push_str(&format!(", client_secret = {}", quoted(client_secret.trim())));
    }
    block.push_str(" } }");
    block
}

fn quoted(text: &str) -> String {
    toml::Value::String(text.to_string()).to_string()
}

/// What a password the wizard collected is written as.
const STORED_AUTH: &str = "\"password\"";

/// The provider row's options: every preset, and then the one that leaves
/// the servers to be typed in.
fn provider_options() -> Vec<(String, String)> {
    crate::protocol::autoconfig::PRESETS
        .iter()
        .map(|preset| (preset.label.to_string(), preset.label.to_string()))
        .chain(std::iter::once((OTHER_PROVIDER.to_string(), OTHER_PROVIDER.to_string())))
        .collect()
}

enum Field {
    Text(TextInput),
    /// One of a set: what each is called, and what it is written as. Enter
    /// and a click open the menu; Left and Right walk the set without
    /// opening it.
    Choice { options: Vec<(String, String)>, chosen: usize },
}

struct Row {
    step: usize,
    key: RowKey,
    label: &'static str,
    field: Field,
    /// Whether the reader settled this row themselves, by typing in it,
    /// by walking its menu, or by taking up an account that already had
    /// it. A looked-up answer never writes over one of these.
    typed: bool,
}

impl Row {
    fn text(step: usize, key: RowKey, label: &'static str, value: &str) -> Self {
        Row {
            step,
            key,
            label,
            field: Field::Text(TextInput::new(value.to_string())),
            typed: false,
        }
    }

    fn secret(step: usize, key: RowKey, label: &'static str) -> Self {
        Row {
            step,
            key,
            label,
            field: Field::Text(TextInput::new(String::new()).mask()),
            typed: false,
        }
    }

    fn choice(
        step: usize,
        key: RowKey,
        label: &'static str,
        options: &[(&str, &str)],
        chosen: usize,
    ) -> Self {
        let options =
            options.iter().map(|(shown, written)| (shown.to_string(), written.to_string()));
        Row {
            step,
            key,
            label,
            field: Field::Choice { options: options.collect(), chosen },
            typed: false,
        }
    }

    /// The same, over options worked out at run time.
    fn from_options(
        step: usize,
        key: RowKey,
        label: &'static str,
        options: Vec<(String, String)>,
    ) -> Self {
        Row {
            step,
            key,
            label,
            field: Field::Choice { options, chosen: 0 },
            typed: false,
        }
    }

    /// What the row holds: the typed text, or the chosen option's written
    /// form.
    fn value(&self) -> &str {
        match &self.field {
            Field::Text(input) => input.text(),
            Field::Choice { options, chosen } => &options[*chosen].1,
        }
    }

    /// What the row shows: the same, except that a password is bullets and
    /// a choice is drawn under its own name.
    fn shown(&self) -> String {
        match &self.field {
            Field::Text(input) => input.display_text().into_owned(),
            Field::Choice { options, chosen } => options[*chosen].0.clone(),
        }
    }

    fn set_value(&mut self, value: &str) {
        match &mut self.field {
            Field::Text(input) => input.set_text(value.to_string()),
            Field::Choice { options, chosen } => {
                if let Some(index) = options.iter().position(|(_, written)| written == value) {
                    *chosen = index;
                }
            }
        }
    }

    fn is_choice(&self) -> bool {
        matches!(self.field, Field::Choice { .. })
    }
}

/// Where everything the modal draws goes, worked out once so that what is
/// drawn and what a click reaches cannot disagree.
struct Layout {
    frame: Rect,
    /// The line under the title bar naming the step and its number.
    step_line: Rect,
    /// The first row's rect; the rest follow at `pitch`.
    first_row: Rect,
    pitch: f64,
    /// Where a row's field starts, and how wide it is.
    field_x: f64,
    field_w: f64,
    /// What the provider says about its passwords, and the link to the
    /// page that issues one. Both are empty where there is no provider to
    /// say anything.
    note: Rect,
    note_lines: Vec<String>,
    guide: Rect,
    error: Rect,
    status: Option<(Vec<String>, Color)>,
    back: Rect,
    /// Between the two on the last step, and empty elsewhere.
    test: Rect,
    next: Rect,
}

impl Layout {
    fn row(&self, index: usize) -> Rect {
        Rect { y: self.first_row.y + index as f64 * self.pitch, ..self.first_row }
    }

    fn field(&self, index: usize) -> Rect {
        Rect { x: self.field_x, w: self.field_w, ..self.row(index) }
    }
}

pub struct Wizard {
    rows: Vec<Row>,
    stage: Stage,
    /// The accounts already configured, offered before a new one is made.
    existing: Vec<Existing>,
    /// Which entry of the opening list is under the selection: 0 is the
    /// new account, and the rest are `existing` in order.
    picked: usize,
    /// The account the save rewrites, once one has been taken up.
    editing: Option<usize>,
    /// How each server says it logs in, kept from the account being edited
    /// so that editing a host does not rewrite how it authenticates. A
    /// password typed into the form replaces it.
    incoming_auth: String,
    outgoing_auth: String,
    /// What the last connection test is doing, or said.
    probe: Probe,
    /// What the server lookup is doing, or where its answer came from.
    lookup: Lookup,
    /// The OAuth provider a lookup named for this address, for the case
    /// where the hosts belong to a provider but the domain is the
    /// reader's own and no preset covers it.
    step: usize,
    focus: Stop,
    /// The row whose menu is open, while one is, and which of its options
    /// the menu is highlighting.
    menu: Option<(usize, usize)>,
    /// Whether a port was typed in. A port nobody typed follows the
    /// protocol and the security setting; one that was typed stays.
    incoming_port_typed: bool,
    outgoing_port_typed: bool,
    /// What stopped the last attempt to move on, drawn under the rows.
    error: Option<String>,
}

impl Default for Wizard {
    fn default() -> Self {
        Self::new()
    }
}

impl Wizard {
    pub fn new() -> Self {
        let rows = vec![
            Row::text(ACCOUNT, RowKey::Address, lb::ROW_EMAIL_ADDRESS, ""),
            Row::from_options(ACCOUNT, RowKey::Provider, lb::ROW_PROVIDER, provider_options()),
            Row::text(ACCOUNT, RowKey::Name, lb::ROW_NAME, ""),
            Row::choice(INCOMING, RowKey::IncomingProtocol, lb::ROW_PROTOCOL, &PROTOCOLS, 0),
            Row::text(INCOMING, RowKey::IncomingHost, lb::ROW_SERVER, ""),
            Row::text(INCOMING, RowKey::IncomingPort, lb::ROW_PORT, "993"),
            Row::choice(INCOMING, RowKey::IncomingSecurity, lb::ROW_SECURITY, &SECURITIES, 0),
            Row::text(INCOMING, RowKey::IncomingUsername, lb::ROW_USERNAME, ""),
            Row::secret(INCOMING, RowKey::IncomingPassword, lb::ROW_PASSWORD),
            Row::text(OUTGOING, RowKey::OutgoingHost, lb::ROW_SERVER, ""),
            Row::text(OUTGOING, RowKey::OutgoingPort, lb::ROW_PORT, "587"),
            Row::choice(OUTGOING, RowKey::OutgoingSecurity, lb::ROW_SECURITY, &SECURITIES, 1),
            Row::text(OUTGOING, RowKey::OutgoingUsername, lb::ROW_USERNAME, ""),
            Row::secret(OUTGOING, RowKey::OutgoingPassword, lb::ROW_PASSWORD),
        ];
        let mut wizard = Wizard {
            rows,
            stage: Stage::Form,
            existing: Vec::new(),
            picked: 0,
            editing: None,
            incoming_auth: STORED_AUTH.to_string(),
            outgoing_auth: STORED_AUTH.to_string(),
            probe: Probe::Idle,
            lookup: Lookup::Idle,
            step: ACCOUNT,
            focus: Stop::Row(0),
            menu: None,
            incoming_port_typed: false,
            outgoing_port_typed: false,
            error: None,
        };
        // Nothing is presumed until an address says so.
        wizard.set_value(RowKey::Provider, OTHER_PROVIDER);
        wizard
    }

    /// The wizard as it opens over a configuration that already has
    /// accounts in it: the list of them first, so the way to correct one
    /// is the same sheet as the way to add one. With none, this is
    /// [`Wizard::new`]: a first run has nothing to offer and goes
    /// straight to the form.
    pub fn over(accounts: &[crate::content::email::Account]) -> Self {
        let mut wizard = Wizard::new();
        wizard.existing = accounts
            .iter()
            .enumerate()
            .map(|(index, account)| Existing::of(index, account))
            .collect();
        if !wizard.existing.is_empty() {
            wizard.stage = Stage::Pick;
        }
        wizard
    }

    /// How many entries the opening list holds: the new account, and each
    /// one already configured.
    fn pick_entries(&self) -> usize {
        self.existing.len() + 1
    }

    /// Takes up the entry the list is on: a new account, or one of the
    /// configured ones, whose settings fill the rows.
    fn take_picked(&mut self) -> WizardAction {
        self.stage = Stage::Form;
        self.step = ACCOUNT;
        self.error = None;
        self.probe = Probe::Idle;
        self.lookup = Lookup::Idle;
        self.focus = self.stops().first().copied().unwrap_or(Stop::Next);
        let Some(existing) = self.picked.checked_sub(1).and_then(|at| self.existing.get(at))
        else {
            return WizardAction::Changed;
        };
        self.editing = Some(existing.index);
        self.incoming_auth.clone_from(&existing.incoming_auth);
        self.outgoing_auth.clone_from(&existing.outgoing_auth);
        // A port already in the file is a decision, so it stays put when
        // the protocol or the security setting is walked.
        self.incoming_port_typed = true;
        self.outgoing_port_typed = true;
        for (key, value) in existing.values.clone() {
            self.set_value(key, &value);
            self.mark_typed(key);
        }
        WizardAction::Changed
    }

    /// What the running test is doing, for the line under the rows.
    pub fn probe_running(&mut self, doing: &str) {
        self.probe = Probe::Running(doing.to_string());
    }

    /// What a finished connection test said.
    pub fn probe_finished(&mut self, outcome: Result<String, String>) {
        self.probe = match outcome {
            Ok(message) => Probe::Passed(message),
            Err(message) => Probe::Failed(message),
        };
    }

    #[cfg(test)]
    fn step(&self) -> usize {
        self.step
    }

    pub fn value(&self, key: RowKey) -> &str {
        self.rows
            .iter()
            .find(|row| row.key == key)
            .map(Row::value)
            .unwrap_or_default()
    }

    pub fn set_value(&mut self, key: RowKey, value: &str) {
        if let Some(row) = self.rows.iter_mut().find(|row| row.key == key) {
            row.set_value(value);
        }
    }

    /// Records that the reader settled this row, so a looked-up answer
    /// leaves it alone.
    fn mark_typed(&mut self, key: RowKey) {
        if let Some(row) = self.rows.iter_mut().find(|row| row.key == key) {
            row.typed = true;
        }
    }

    fn was_typed(&self, key: RowKey) -> bool {
        self.rows.iter().find(|row| row.key == key).is_some_and(|row| row.typed)
    }

    /// Puts a looked-up value in a row the reader has not settled.
    fn offer(&mut self, key: RowKey, value: &str) {
        if !self.was_typed(key) {
            self.set_value(key, value);
        }
    }

    /// What the server lookup is doing, or where its answer came from.
    #[cfg(test)]
    pub fn lookup(&self) -> &Lookup {
        &self.lookup
    }

    /// What a finished server lookup found for `address`, or `None` where
    /// nothing answered. An answer for an address the rows no longer hold
    /// is dropped: the reader walked back and typed another one.
    ///
    /// Every row the reader has not settled takes the looked-up value;
    /// the rest stay as they are, and all of them stay editable.
    pub fn discovery_finished(
        &mut self,
        address: &str,
        found: Option<crate::protocol::autoconfig::Settings>,
    ) {
        if self.value(RowKey::Address).trim() != address.trim() {
            return;
        }
        let Some(settings) = found else {
            self.lookup = Lookup::Idle;
            return;
        };
        let protocol = settings.incoming.protocol.as_str();
        let accept_incoming = !self.was_typed(RowKey::IncomingProtocol)
            || self.value(RowKey::IncomingProtocol) == protocol;
        if accept_incoming {
            self.offer(RowKey::IncomingProtocol, protocol);
            self.offer(RowKey::IncomingHost, &settings.incoming.host);
            self.offer(RowKey::IncomingPort, &settings.incoming.port.to_string());
            self.offer(RowKey::IncomingSecurity, settings.incoming.security.as_str());
            let username = if protocol == "jmap" { "" } else { &settings.incoming.username };
            self.offer(RowKey::IncomingUsername, username);
            self.incoming_port_typed = true;
        }
        for (key, value) in [
            (RowKey::OutgoingHost, settings.outgoing.host.clone()),
            (RowKey::OutgoingPort, settings.outgoing.port.to_string()),
            (RowKey::OutgoingSecurity, settings.outgoing.security.as_str().to_string()),
            (RowKey::OutgoingUsername, settings.outgoing.username.clone()),
        ] {
            self.offer(key, &value);
        }
        self.outgoing_port_typed = true;
        self.lookup = Lookup::Answered(lb::settings_from(settings.source.describe()));
    }

    #[cfg(test)]
    fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// The row the keyboard is on, for a test to read.
    #[cfg(test)]
    fn focused_key(&self) -> Option<RowKey> {
        match self.focus {
            Stop::Row(index) => self.rows.get(index).map(|row| row.key),
            _ => None,
        }
    }

    /// The indices of the rows the current step shows.
    fn visible(&self) -> Vec<usize> {
        self.rows
            .iter()
            .enumerate()
            .filter(|(_, row)| row.step == self.step)
            .map(|(index, _)| index)
            .collect()
    }

    /// The provider the rows currently name, when it is one of the known
    /// ones.
    fn preset(&self) -> Option<&'static crate::protocol::autoconfig::Preset> {
        crate::protocol::autoconfig::labelled(self.value(RowKey::Provider))
    }

    /// What the step has to say about where this account's password comes
    /// from: the provider's note, and the page that issues one where there
    /// is such a page.
    ///
    /// None of these providers take the password their website takes, and
    /// the page that issues the one they do take is somewhere different
    /// for each of them. A password field with no answer to that beside it
    /// is a field most people fill in wrongly.
    fn guidance(&self) -> Option<(&'static str, &'static str)> {
        if self.stage != Stage::Form || !matches!(self.step, INCOMING | OUTGOING) {
            return None;
        }
        let preset = self.preset()?;
        Some((preset.note, preset.app_password_url))
    }

    /// The page to open, when the step is showing one.
    fn guide_url(&self) -> Option<&'static str> {
        match self.guidance() {
            Some((_, url)) if !url.is_empty() => Some(url),
            _ => None,
        }
    }

    /// Everywhere the keyboard can be on this step, in the order Tab walks
    /// them: the rows, then the two buttons. Review has no rows, so its
    /// buttons are all there is.
    fn stops(&self) -> Vec<Stop> {
        if self.stage == Stage::Pick {
            return vec![Stop::Back, Stop::Next];
        }
        let mut stops: Vec<Stop> = self.visible().into_iter().map(Stop::Row).collect();
        if self.guide_url().is_some() {
            stops.push(Stop::Guide);
        }
        stops.push(Stop::Back);
        if self.step == REVIEW {
            stops.push(Stop::Test);
        }
        stops.push(Stop::Next);
        stops
    }

    fn move_focus(&mut self, step: i64) {
        if let Some(stop) = focus::bounded(&self.stops(), self.focus, step) {
            self.focus = stop;
        }
    }

    /// What the two buttons say on this step. The first leaves the wizard
    /// from the first step and walks back from the others; the second saves
    /// on the last step and moves on from the others.
    fn button_labels(&self) -> (&'static str, &'static str) {
        let back = match self.stage {
            Stage::Pick => lb::BUTTON_CANCEL,
            // With accounts to go back to, the first step is not the first
            // sheet.
            Stage::Form if self.step == ACCOUNT && self.existing.is_empty() => lb::BUTTON_CANCEL,
            Stage::Form if self.step == ACCOUNT => lb::BUTTON_BACK,
            Stage::Form => lb::BUTTON_BACK,
        };
        let next = match self.stage {
            Stage::Pick => lb::BUTTON_CONTINUE,
            Stage::Form if self.step == REVIEW => lb::BUTTON_SAVE,
            Stage::Form => lb::BUTTON_CONTINUE,
        };
        (back, next)
    }

    /// What the test button says, which is also how it reports.
    fn test_label(&self) -> &'static str {
        match self.probe {
            Probe::Running(_) => lb::BUTTON_TESTING,
            _ => lb::BUTTON_TEST,
        }
    }

    /// Walks a choice row without opening its menu, and follows the port
    /// along when the protocol or the security setting is what moved.
    fn cycle(&mut self, index: usize, step: i64) {
        let Some(row) = self.rows.get(index) else { return };
        let Field::Choice { options, chosen } = &row.field else { return };
        let count = options.len() as i64;
        self.choose(index, (*chosen as i64 + step).rem_euclid(count) as usize);
    }

    fn choose(&mut self, index: usize, option: usize) {
        let Some(row) = self.rows.get_mut(index) else { return };
        let Field::Choice { options, chosen } = &mut row.field else { return };
        let Some((_, protocol)) = options.get(option) else { return };
        let switch_jmap = row.key == RowKey::IncomingProtocol
            && (options[*chosen].1 == "jmap") != (protocol == "jmap");
        *chosen = option;
        row.typed = true;
        if switch_jmap && self.editing.is_none() {
            let protocol = self.value(RowKey::IncomingProtocol);
            let jmap = protocol == "jmap";
            let address = self.value(RowKey::Address).to_string();
            let domain = address.split_once('@').map_or("", |(_, domain)| domain);
            let host = match self.preset() {
                Some(preset) if preset.incoming.protocol.as_str() == protocol => {
                    preset.incoming.host.to_string()
                }
                _ if jmap => domain.to_string(),
                _ => format!("{protocol}.{domain}"),
            };
            self.offer(RowKey::IncomingHost, &host);
            self.offer(RowKey::IncomingUsername, if jmap { "" } else { &address });
            self.offer(RowKey::IncomingSecurity, "tls");
            self.incoming_port_typed = self.was_typed(RowKey::IncomingPort);
        }
        self.follow_ports(self.rows[index].key);
    }

    fn follow_ports(&mut self, moved: RowKey) {
        if moved == RowKey::Provider {
            self.apply_provider();
            return;
        }
        if matches!(moved, RowKey::IncomingProtocol | RowKey::IncomingSecurity) {
            self.follow_incoming_port();
        }
        if moved == RowKey::OutgoingSecurity {
            self.follow_outgoing_port();
        }
    }

    /// Puts the chosen provider's servers in the rows, and its way of
    /// signing in on the row that settles that. Everything stays editable:
    /// an organization that runs its own server on a provider's domain is
    /// a field away from being told so.
    fn apply_provider(&mut self) {
        self.apply_provider_over(true);
    }

    /// The same, over the rows the reader has not settled themselves.
    /// Recognising a provider from an address is a suggestion; taking one
    /// up from the menu is an instruction, and only the second writes over
    /// a host somebody typed.
    fn apply_provider_over(&mut self, settle: bool) {
        let Some(preset) = crate::protocol::autoconfig::labelled(self.value(RowKey::Provider)) else {
            // "Other" leaves whatever is in the rows, which is either what
            // was typed or what the address's domain suggested.
            return;
        };
        for (key, value) in [
            (RowKey::IncomingProtocol, preset.incoming.protocol.as_str().to_string()),
            (RowKey::IncomingHost, preset.incoming.host.to_string()),
            (RowKey::IncomingPort, preset.incoming.port.to_string()),
            (RowKey::IncomingSecurity, preset.incoming.security.as_str().to_string()),
            (RowKey::OutgoingHost, preset.outgoing.host.to_string()),
            (RowKey::OutgoingPort, preset.outgoing.port.to_string()),
            (RowKey::OutgoingSecurity, preset.outgoing.security.as_str().to_string()),
        ] {
            if settle {
                self.set_value(key, &value);
            } else {
                self.offer(key, &value);
            }
        }
        // Keep the provider's ports until the incoming protocol changes.
        self.incoming_port_typed = true;
        self.outgoing_port_typed = true;
        // A JMAP session is opened with a token and no user name.
        if preset.incoming.protocol == crate::content::email::Protocol::Jmap {
            if settle {
                self.set_value(RowKey::IncomingUsername, "");
            } else {
                self.offer(RowKey::IncomingUsername, "");
            }
        }
    }

    /// Keeps the provider row in step with the address as it is typed.
    ///
    /// Someone who has written `jane@gmail.com` has said which provider
    /// this is; asking them to say it again on the row below is asking
    /// twice. A provider taken up from the menu stands whatever is typed
    /// afterwards, and a domain that matches nothing puts the row back to
    /// the one that presumes nothing.
    fn follow_address(&mut self) {
        if self.was_typed(RowKey::Provider) {
            return;
        }
        let address = self.value(RowKey::Address).trim().to_string();
        let recognised = crate::protocol::autoconfig::for_address(&address)
            .map(|preset| preset.label)
            .unwrap_or(OTHER_PROVIDER);
        if self.value(RowKey::Provider) == recognised {
            return;
        }
        self.set_value(RowKey::Provider, recognised);
        self.apply_provider_over(false);
    }

    fn follow_incoming_port(&mut self) {
        if self.incoming_port_typed {
            return;
        }
        let port = default_port(
            self.value(RowKey::IncomingProtocol),
            self.value(RowKey::IncomingSecurity),
        );
        self.set_value(RowKey::IncomingPort, &port.to_string());
    }

    fn follow_outgoing_port(&mut self) {
        if self.outgoing_port_typed {
            return;
        }
        let port = default_port("smtp", self.value(RowKey::OutgoingSecurity));
        self.set_value(RowKey::OutgoingPort, &port.to_string());
    }

    /// The chosen option of the focused row, when a choice is focused.
    fn focused_choice(&self) -> Option<(usize, usize)> {
        let Stop::Row(index) = self.focus else { return None };
        let row = self.rows.get(index)?;
        match &row.field {
            Field::Choice { chosen, .. } => Some((index, *chosen)),
            Field::Text(_) => None,
        }
    }

    /// The modal owns the keyboard while it is up.
    pub fn key(&mut self, press: &KeyPress) -> WizardAction {
        if self.menu.is_some() {
            return self.menu_key(press);
        }
        if self.stage == Stage::Pick {
            return self.pick_key(press);
        }
        match press.named() {
            Some(NamedKey::Escape) => return self.back(),
            Some(NamedKey::Enter) => {
                if let Some((index, chosen)) = self.focused_choice() {
                    self.menu = Some((index, chosen));
                    return WizardAction::Changed;
                }
                return match self.focus {
                    Stop::Back => self.back(),
                    Stop::Guide => self.open_guide(),
                    Stop::Test => self.start_test(),
                    _ => self.advance(),
                };
            }
            Some(NamedKey::Tab) => {
                self.move_focus(if press.shift { -1 } else { 1 });
                return WizardAction::Changed;
            }
            Some(NamedKey::ArrowDown) => {
                self.move_focus(1);
                return WizardAction::Changed;
            }
            Some(NamedKey::ArrowUp) => {
                self.move_focus(-1);
                return WizardAction::Changed;
            }
            Some(NamedKey::ArrowRight) | Some(NamedKey::ArrowLeft) => {
                let step = if press.named() == Some(NamedKey::ArrowRight) { 1 } else { -1 };
                if let Some((index, _)) = self.focused_choice() {
                    self.cycle(index, step);
                    return WizardAction::Changed;
                }
                // On a button, the arrows walk the row the way Tab does.
                if matches!(self.focus, Stop::Back | Stop::Guide | Stop::Test | Stop::Next) {
                    self.move_focus(step);
                    return WizardAction::Changed;
                }
            }
            _ => {}
        }
        if press.ctrl && !press.cmd && !press.alt && !press.shift {
            if press.key_is('n') {
                self.move_focus(1);
                return WizardAction::Changed;
            }
            if press.key_is('p') {
                self.move_focus(-1);
                return WizardAction::Changed;
            }
        }
        // The space bar takes up a button, and opens a choice row's menu.
        if press.plain() && press.key_is(' ') {
            if let Some((index, chosen)) = self.focused_choice() {
                self.menu = Some((index, chosen));
                return WizardAction::Changed;
            }
            match self.focus {
                Stop::Back => return self.back(),
                Stop::Guide => return self.open_guide(),
                Stop::Test => return self.start_test(),
                Stop::Next => return self.advance(),
                Stop::Row(_) => {}
            }
        }
        let Stop::Row(index) = self.focus else { return WizardAction::Pass };
        let Some(row) = self.rows.get_mut(index) else { return WizardAction::Pass };
        let key = row.key;
        let Field::Text(input) = &mut row.field else { return WizardAction::Pass };
        match input.key(press) {
            TextInputAction::Changed => {
                self.mark_typed(key);
                if key == RowKey::Address {
                    self.follow_address();
                }
                if key == RowKey::IncomingPort {
                    self.incoming_port_typed = true;
                }
                if key == RowKey::OutgoingPort {
                    self.outgoing_port_typed = true;
                }
                self.error = None;
                WizardAction::Changed
            }
            TextInputAction::Moved => WizardAction::Changed,
            // Escape and Enter are answered by the modal itself, above.
            TextInputAction::Cancel | TextInputAction::Submit | TextInputAction::Pass => {
                WizardAction::Pass
            }
        }
    }

    /// One press while the opening list of accounts is up.
    fn pick_key(&mut self, press: &KeyPress) -> WizardAction {
        let last = self.pick_entries() - 1;
        let move_by = |wizard: &mut Self, step: i64| {
            wizard.picked = (wizard.picked as i64 + step).clamp(0, last as i64) as usize;
            wizard.focus = Stop::Next;
            WizardAction::Changed
        };
        match press.named() {
            Some(NamedKey::Escape) => return WizardAction::Cancel,
            Some(NamedKey::Enter) => {
                return match self.focus {
                    Stop::Back => WizardAction::Cancel,
                    _ => self.take_picked(),
                };
            }
            Some(NamedKey::ArrowDown) => return move_by(self, 1),
            Some(NamedKey::ArrowUp) => return move_by(self, -1),
            Some(NamedKey::Tab) => {
                self.move_focus(if press.shift { -1 } else { 1 });
                return WizardAction::Changed;
            }
            Some(NamedKey::ArrowRight) => {
                self.move_focus(1);
                return WizardAction::Changed;
            }
            Some(NamedKey::ArrowLeft) => {
                self.move_focus(-1);
                return WizardAction::Changed;
            }
            _ => {}
        }
        if press.ctrl && !press.cmd && !press.alt && !press.shift {
            if press.key_is('n') {
                return move_by(self, 1);
            }
            if press.key_is('p') {
                return move_by(self, -1);
            }
        }
        if press.plain() && press.key_is(' ') {
            return match self.focus {
                Stop::Back => WizardAction::Cancel,
                _ => self.take_picked(),
            };
        }
        WizardAction::Pass
    }

    /// Asks the caller to open the provider's password page.
    fn open_guide(&mut self) -> WizardAction {
        match self.guide_url() {
            Some(url) => WizardAction::OpenGuide(url.to_string()),
            None => WizardAction::Pass,
        }
    }

    /// Asks the caller to open both conversations. What is being tested is
    /// the account the rows currently hold, so the checks the Continue button
    /// makes are made first.
    fn start_test(&mut self) -> WizardAction {
        if matches!(self.probe, Probe::Running(_)) {
            return WizardAction::Pass;
        }
        self.probe = Probe::Running(String::new());
        self.error = None;
        WizardAction::Test(Box::new(self.draft()))
    }

    /// One press while a choice row's menu is open. The menu owns every
    /// key it takes, so Escape closes it without walking back a step and
    /// Enter picks without moving on.
    fn menu_key(&mut self, press: &KeyPress) -> WizardAction {
        let Some((index, highlighted)) = self.menu else { return WizardAction::Pass };
        let count = self.options_of(index).len();
        let move_by = |step: i64, wizard: &mut Self| {
            let last = count as i64 - 1;
            let next = (highlighted as i64 + step).clamp(0, last) as usize;
            wizard.menu = Some((index, next));
        };
        match press.named() {
            Some(NamedKey::Escape) => {
                self.menu = None;
                return WizardAction::Changed;
            }
            Some(NamedKey::Enter) => {
                self.menu = None;
                self.choose(index, highlighted);
                return WizardAction::Changed;
            }
            Some(NamedKey::ArrowDown) => {
                move_by(1, self);
                return WizardAction::Changed;
            }
            Some(NamedKey::ArrowUp) => {
                move_by(-1, self);
                return WizardAction::Changed;
            }
            Some(NamedKey::Tab) => {
                move_by(if press.shift { -1 } else { 1 }, self);
                return WizardAction::Changed;
            }
            _ => {}
        }
        if press.ctrl && !press.cmd && !press.alt && !press.shift {
            if press.key_is('n') {
                move_by(1, self);
                return WizardAction::Changed;
            }
            if press.key_is('p') {
                move_by(-1, self);
                return WizardAction::Changed;
            }
        }
        if press.plain() && !press.shift {
            if press.key_is('j') {
                move_by(1, self);
                return WizardAction::Changed;
            }
            if press.key_is('k') {
                move_by(-1, self);
                return WizardAction::Changed;
            }
        }
        if press.plain() && press.key_is(' ') {
            self.menu = None;
            self.choose(index, highlighted);
            return WizardAction::Changed;
        }
        WizardAction::Pass
    }

    fn options_of(&self, index: usize) -> &[(String, String)] {
        match self.rows.get(index).map(|row| &row.field) {
            Some(Field::Choice { options, .. }) => options,
            _ => &[],
        }
    }

    /// A step back, and off the first step, out of the wizard.
    fn back(&mut self) -> WizardAction {
        if self.menu.take().is_some() {
            return WizardAction::Changed;
        }
        if self.step == ACCOUNT {
            if self.existing.is_empty() {
                return WizardAction::Cancel;
            }
            // The list the wizard opened on is what is behind the first
            // step, so a wrong account taken up is one press from the
            // right one.
            self.stage = Stage::Pick;
            self.editing = None;
            self.probe = Probe::Idle;
            self.lookup = Lookup::Idle;
            self.error = None;
            self.focus = Stop::Next;
            return WizardAction::Changed;
        }
        self.step -= 1;
        self.error = None;
        self.focus = self.stops().first().copied().unwrap_or(Stop::Next);
        WizardAction::Changed
    }

    /// Takes the current step: checks what it holds, fills in what the
    /// next one can work out for itself, and moves on. The last step
    /// hands the account back.
    fn advance(&mut self) -> WizardAction {
        let mut looking_up = None;
        match self.step {
            ACCOUNT => {
                let address = self.value(RowKey::Address).trim().to_string();
                if !is_address(&address) {
                    return self.refuse(
                        lb::REFUSE_ADDRESS,
                        RowKey::Address,
                    );
                }
                self.set_value(RowKey::Address, &address);
                if self.value(RowKey::Name).trim().is_empty() {
                    let local = address.split('@').next().unwrap_or(&address).to_string();
                    self.set_value(RowKey::Name, &local);
                }
                self.fill_servers_from(&address);
                // Editing an account that is already in the file: every
                // row it filled is a decision, so there is nothing for a
                // lookup to put anywhere.
                if self.editing.is_none() {
                    self.lookup = Lookup::Running;
                    looking_up = Some(address);
                }
            }
            INCOMING => {
                if self.value(RowKey::IncomingHost).trim().is_empty() {
                    return self
                        .refuse(lb::REFUSE_HOST, RowKey::IncomingHost);
                }
                if parse_port(self.value(RowKey::IncomingPort)).is_none() {
                    return self
                        .refuse(lb::REFUSE_PORT, RowKey::IncomingPort);
                }
                // The two servers of one account usually take the same
                // password, so the next step opens on it.
                let password = self.value(RowKey::IncomingPassword).to_string();
                if self.value(RowKey::OutgoingPassword).is_empty() {
                    self.set_value(RowKey::OutgoingPassword, &password);
                }
            }
            OUTGOING => {
                if self.value(RowKey::OutgoingHost).trim().is_empty() {
                    return self
                        .refuse(lb::REFUSE_HOST, RowKey::OutgoingHost);
                }
                if parse_port(self.value(RowKey::OutgoingPort)).is_none() {
                    return self
                        .refuse(lb::REFUSE_PORT, RowKey::OutgoingPort);
                }
            }
            _ => return WizardAction::Finish(Box::new(self.draft())),
        }
        self.step += 1;
        self.error = None;
        // Review has nothing to fill in, so the keyboard opens on the
        // button that saves.
        self.focus = if self.step == REVIEW {
            Stop::Next
        } else {
            self.stops().first().copied().unwrap_or(Stop::Next)
        };
        match looking_up {
            Some(address) => WizardAction::Discover(address),
            None => WizardAction::Changed,
        }
    }

    /// Says what is wrong and puts the keyboard on the row it is wrong in,
    /// so the correction is one keystroke away from the complaint.
    fn refuse(&mut self, reason: &str, row: RowKey) -> WizardAction {
        self.error = Some(reason.to_string());
        if let Some(index) = self.rows.iter().position(|entry| entry.key == row) {
            self.focus = Stop::Row(index);
        }
        WizardAction::Changed
    }

    /// Puts the servers of the address's own domain in front of the reader,
    /// leaving anything already typed where it is. `imap.` and `smtp.` in
    /// front of the domain is what most providers answer on, and a reader
    /// whose provider differs is looking at an editable field.
    fn fill_servers_from(&mut self, address: &str) {
        let domain = address.split('@').nth(1).unwrap_or_default().to_string();
        if domain.is_empty() {
            return;
        }
        // Returning from the server step must not restore IMAP defaults.
        if self.was_typed(RowKey::IncomingProtocol)
            && self.value(RowKey::IncomingProtocol) == "jmap"
        {
            return;
        }
        for key in [RowKey::IncomingUsername, RowKey::OutgoingUsername] {
            if self.value(key).trim().is_empty() {
                self.set_value(key, address);
            }
        }
        // A provider that serves this domain settles every server row at
        // once. The reader may have already named one on the provider
        // row, in which case that is the one that stands.
        if self.value(RowKey::Provider) == OTHER_PROVIDER
            && let Some(preset) = crate::protocol::autoconfig::for_address(address)
        {
            self.set_value(RowKey::Provider, preset.label);
        }
        if crate::protocol::autoconfig::labelled(self.value(RowKey::Provider)).is_some() {
            self.apply_provider();
            return;
        }
        for (key, prefix) in
            [(RowKey::IncomingHost, "imap."), (RowKey::OutgoingHost, "smtp.")]
        {
            if self.value(key).trim().is_empty() {
                self.set_value(key, &format!("{prefix}{domain}"));
            }
        }
    }

    fn draft(&self) -> Draft {
        Draft {
            name: self.value(RowKey::Name).trim().to_string(),
            toml: self.account_toml(),
            incoming_password: self.value(RowKey::IncomingPassword).to_string(),
            outgoing_password: self.value(RowKey::OutgoingPassword).to_string(),
            replaces: self.editing,
        }
    }

    /// The `[[accounts]]` block for what was typed. `auth = "password"`
    /// says the password is one this program keeps; the password itself
    /// never reaches the file.
    pub fn account_toml(&self) -> String {
        let quoted = |text: &str| toml::Value::String(text.to_string()).to_string();
        let mut block = String::from("\n[[accounts]]\n");
        block.push_str(&format!("name = {}\n", quoted(self.value(RowKey::Name).trim())));
        block.push_str(&format!(
            "email_address = {}\n",
            quoted(self.value(RowKey::Address).trim())
        ));
        for (heading, protocol, host, port, security, username, auth) in [
            (
                "incoming",
                self.value(RowKey::IncomingProtocol),
                RowKey::IncomingHost,
                RowKey::IncomingPort,
                RowKey::IncomingSecurity,
                RowKey::IncomingUsername,
                self.auth_for(RowKey::IncomingPassword, &self.incoming_auth),
            ),
            (
                "outgoing",
                "smtp",
                RowKey::OutgoingHost,
                RowKey::OutgoingPort,
                RowKey::OutgoingSecurity,
                RowKey::OutgoingUsername,
                self.auth_for(RowKey::OutgoingPassword, &self.outgoing_auth),
            ),
        ] {
            block.push_str(&format!("\n[accounts.{heading}]\n"));
            block.push_str(&format!("protocol = {}\n", quoted(protocol)));
            block.push_str(&format!("host = {}\n", quoted(self.value(host).trim())));
            block.push_str(&format!(
                "port = {}\n",
                parse_port(self.value(port)).unwrap_or_default()
            ));
            block.push_str(&format!("security = {}\n", quoted(self.value(security))));
            block
                .push_str(&format!("username = {}\n", quoted(self.value(username).trim())));
            block.push_str(&format!("auth = {auth}\n"));
        }
        block
    }

    /// How one server's login is written: what the account already said,
    /// unless a password was typed here, which is this program keeping it.
    fn auth_for(&self, password: RowKey, kept: &str) -> String {
        if self.value(password).is_empty() {
            kept.to_string()
        } else {
            STORED_AUTH.to_string()
        }
    }

    /// Reports what stopped a save, on the step it was tried from.
    pub fn report(&mut self, error: String) {
        self.error = Some(error);
    }

    /// The lines the Review step reads out.
    fn summary(&self) -> Vec<(&'static str, String)> {
        let server = |protocol: &str, host: RowKey, port: RowKey, security: RowKey| {
            lb::server_summary(
                protocol,
                self.value(host),
                self.value(port),
                self.value(security),
            )
        };
        vec![
            (lb::ROW_NAME, self.value(RowKey::Name).to_string()),
            (lb::ROW_EMAIL_ADDRESS, self.value(RowKey::Address).to_string()),
            (
                lb::ROW_INCOMING,
                server(
                    self.value(RowKey::IncomingProtocol),
                    RowKey::IncomingHost,
                    RowKey::IncomingPort,
                    RowKey::IncomingSecurity,
                ),
            ),
            (lb::ROW_USERNAME, self.value(RowKey::IncomingUsername).to_string()),
            (
                lb::ROW_OUTGOING,
                server(
                    "smtp",
                    RowKey::OutgoingHost,
                    RowKey::OutgoingPort,
                    RowKey::OutgoingSecurity,
                ),
            ),
            (lb::ROW_USERNAME, self.value(RowKey::OutgoingUsername).to_string()),
        ]
    }

    /// How many rows the frame holds on this step.
    fn body_rows(&self) -> usize {
        if self.stage == Stage::Pick {
            return self.pick_entries();
        }
        match self.step {
            REVIEW => self.summary().len(),
            _ => self.visible().len(),
        }
    }

    /// The status line under the rows: whatever stopped the last step, or
    /// what the connection test is doing.
    fn status(&self) -> Option<(String, Color)> {
        if let Some(error) = &self.error {
            return Some((error.clone(), style().marked_accent));
        }
        match &self.probe {
            Probe::Running(doing) => return Some((doing.clone(), style().dim_text)),
            Probe::Passed(message) => return Some((message.clone(), style().text)),
            Probe::Failed(message) => return Some((message.clone(), style().marked_accent)),
            Probe::Idle => {}
        }
        match &self.lookup {
            Lookup::Idle => None,
            Lookup::Running => {
                Some((lb::LOOKING_UP.to_string(), style().dim_text))
            }
            Lookup::Answered(source) => Some((source.clone(), style().dim_text)),
        }
    }

    /// Where everything goes. The frame is padded on every side, the rows
    /// stand apart, and the buttons have a band of their own at the foot,
    /// so the modal reads as a sheet instead of a list with a title.
    fn layout(&self, text: &dyn Measure, window: Rect, m: &UiMetrics) -> Layout {
        let gutter = (m.pad * 1.5).round();
        let pitch = m.row_height + (5.0 * m.scale).round();
        let button_h = (m.row_height * 1.15).round();
        let w = WIDTH.of(window, m);
        let mut widths = CharWidths::new(text, m.font_size);
        let mut wrap = |message: &str| {
            let mut lines = Vec::new();
            for line in message.lines() {
                wrap_each(line, w - 2.0 * gutter, &mut widths, BreakRule::Whitespace, |range| {
                    lines.push(line[range].trim_end().to_owned());
                });
            }
            lines
        };
        let note_lines = self.guidance().map(|(note, _)| wrap(note)).unwrap_or_default();
        let note_h = note_lines.len() as f64 * m.line_height;
        let status = self.status().map(|(message, ink)| (wrap(&message), ink));
        let error_h = status.as_ref().map_or(0.0, |(lines, _)| {
            m.row_height + lines.len().saturating_sub(1) as f64 * m.line_height
        });
        let guidance_h = match self.guidance() {
            None => 0.0,
            Some(_) => {
                gutter
                    + note_h
                    + if self.guide_url().is_some() { m.row_height } else { 0.0 }
            }
        };
        let step_h = m.row_height;
        let h = m.header_height
            + step_h
            + gutter
            + self.body_rows() as f64 * pitch
            + guidance_h
            + error_h
            + gutter
            + button_h
            + gutter;
        let frame = modal_rect(window, w, h, m);

        let step_line =
            Rect { x: frame.x, y: frame.y + m.header_height, w: frame.w, h: step_h };
        let first_row = Rect {
            x: frame.x + gutter,
            y: step_line.bottom() + gutter,
            w: frame.w - 2.0 * gutter,
            h: m.row_height,
        };
        let field_x = first_row.x + (frame.w * 0.32).clamp(120.0 * m.scale, 240.0 * m.scale);
        let field_w = (first_row.right() - field_x).max(0.0);
        let rows_bottom = first_row.y + self.body_rows() as f64 * pitch;
        let note = match self.guidance() {
            None => Rect { x: first_row.x, y: rows_bottom, w: first_row.w, h: 0.0 },
            Some(_) => Rect {
                x: first_row.x,
                y: rows_bottom + gutter,
                w: first_row.w,
                h: note_h,
            },
        };
        // The whole line is the link, so a click near the address takes it
        // instead of missing between the words.
        let guide = Rect {
            x: first_row.x,
            y: note.bottom(),
            w: first_row.w,
            h: if self.guide_url().is_some() { m.row_height } else { 0.0 },
        };
        let error = Rect {
            x: first_row.x,
            y: rows_bottom + guidance_h,
            w: first_row.w,
            h: error_h,
        };
        let button_w = (92.0 * m.scale).min(first_row.w / 3.0 - m.pad);
        let next = Rect {
            x: first_row.right() - button_w,
            y: frame.bottom() - gutter - button_h,
            w: button_w,
            h: button_h,
        };
        // The test goes beside the save, because it is what is done
        // before it; a step with no test to run leaves an empty rect that
        // nothing draws and no click reaches.
        let has_test = self.stage == Stage::Form && self.step == REVIEW;
        let test = if has_test {
            Rect { x: next.x - button_w - m.pad, ..next }
        } else {
            Rect { w: 0.0, h: 0.0, ..next }
        };
        let leftmost = if has_test { test.x } else { next.x };
        let back = Rect { x: leftmost - button_w - m.pad, ..next };
        Layout {
            frame,
            step_line,
            first_row,
            pitch,
            field_x,
            field_w,
            note,
            note_lines,
            guide,
            error,
            status,
            back,
            test,
            next,
        }
    }

    /// The menu of a choice row, laid out under its field and kept inside
    /// the window.
    fn menu_rect(&self, index: usize, layout: &Layout, window: Rect, m: &UiMetrics) -> Rect {
        let count = self.options_of(index).len() as f64;
        let at = self.visible().iter().position(|row| *row == index).unwrap_or(0);
        let field = layout.field(at);
        let h = count * m.row_height;
        let below = field.bottom();
        // Above the row instead, when there is no room under it.
        let y = if below + h <= window.bottom() { below } else { (field.y - h).max(window.y) };
        Rect { x: field.x, y, w: field.w, h }
    }

    /// A click focuses the row under it, opens a choice row's menu, or
    /// takes a button. Nothing dismisses the wizard by being clicked: what
    /// has been typed into it is worth more than a stray click.
    pub fn click(&mut self, text: &dyn Measure, x: f64, y: f64, window: Rect, m: &UiMetrics) -> WizardAction {
        let layout = self.layout(text, window, m);
        if let Some((index, _)) = self.menu {
            let rect = self.menu_rect(index, &layout, window, m);
            if rect.contains(x, y) {
                let option = ((y - rect.y) / m.row_height).floor() as usize;
                self.menu = None;
                self.choose(index, option);
                return WizardAction::Changed;
            }
            // A click anywhere else puts the menu away and goes no further.
            self.menu = None;
            return WizardAction::Changed;
        }
        if layout.back.contains(x, y) {
            self.focus = Stop::Back;
            return match self.stage {
                Stage::Pick => WizardAction::Cancel,
                Stage::Form => self.back(),
            };
        }
        if layout.guide.h > 0.0 && layout.guide.contains(x, y) {
            self.focus = Stop::Guide;
            return self.open_guide();
        }
        if layout.test.w > 0.0 && layout.test.contains(x, y) {
            self.focus = Stop::Test;
            return self.start_test();
        }
        if layout.next.contains(x, y) {
            self.focus = Stop::Next;
            return match self.stage {
                Stage::Pick => self.take_picked(),
                Stage::Form => self.advance(),
            };
        }
        if !layout.frame.contains(x, y) {
            return WizardAction::Pass;
        }
        if self.stage == Stage::Pick {
            for entry in 0..self.pick_entries() {
                if layout.row(entry).contains(x, y) {
                    self.picked = entry;
                    self.focus = Stop::Next;
                    return WizardAction::Changed;
                }
            }
            return WizardAction::Pass;
        }
        if self.step == REVIEW {
            return WizardAction::Pass;
        }
        let visible = self.visible();
        for (at, index) in visible.iter().enumerate() {
            if !layout.row(at).contains(x, y) {
                continue;
            }
            self.focus = Stop::Row(*index);
            if self.rows[*index].is_choice() {
                let chosen = match &self.rows[*index].field {
                    Field::Choice { chosen, .. } => *chosen,
                    Field::Text(_) => 0,
                };
                self.menu = Some((*index, chosen));
            }
            return WizardAction::Changed;
        }
        WizardAction::Pass
    }

    pub fn draw(&self, canvas: &mut Canvas, text: &mut TextRenderer, m: &UiMetrics, window: Rect) {
        let layout = self.layout(text, window, m);
        let frame = layout.frame;
        // The window behind goes dark, which is what says the wizard is in
        // front of it and has the keyboard.
        draw_scrim(canvas, window);
        self.draw_shadow(canvas, frame, m);

        let modal = super::modal_style();
        draw_modal_frame(canvas, frame, (1.0 * m.scale).max(1.0), &modal);
        draw_modal_header(canvas, text, m, frame, lb::TITLE, (m.pad * 1.5).round(), &modal);

        // The step and its number, so the sheet says how far along it is.
        let progress = match self.stage {
            Stage::Pick => lb::PICK_STEP.to_string(),
            Stage::Form => {
                lb::step_progress(self.step + 1, STEPS, STEP_TITLES[self.step])
            }
        };
        text.draw_text(
            canvas,
            &progress,
            layout.first_row.x,
            m.baseline_in(layout.step_line.y, layout.step_line.h),
            m.font_size,
            style().dim_text,
            layout.step_line,
        );

        match self.stage {
            Stage::Pick => self.draw_pick(canvas, text, m, &layout),
            Stage::Form if self.step == REVIEW => self.draw_summary(canvas, text, m, &layout),
            Stage::Form => self.draw_rows(canvas, text, m, &layout),
        }
        self.draw_guidance(canvas, text, m, &layout);
        if let Some((lines, ink)) = &layout.status {
            let baseline = m.baseline_in(layout.error.y, m.row_height);
            for (index, line) in lines.iter().enumerate() {
                text.draw_text(
                    canvas,
                    line,
                    layout.error.x,
                    baseline + index as f64 * m.line_height,
                    m.font_size,
                    *ink,
                    layout.error,
                );
            }
        }

        let (back, next) = self.button_labels();
        draw_button(canvas, text, m, layout.back, back, self.focus == Stop::Back, false, &modal);
        if layout.test.w > 0.0 {
            draw_button(
                canvas,
                text,
                m,
                layout.test,
                self.test_label(),
                self.focus == Stop::Test,
                false,
                &modal,
            );
        }
        draw_button(canvas, text, m, layout.next, next, self.focus == Stop::Next, true, &modal);

        if let Some((index, highlighted)) = self.menu {
            self.draw_menu(canvas, text, m, &layout, window, index, highlighted);
        }
    }

    /// What the provider says about its passwords, and the address of the
    /// page that issues one, drawn as a link and taken as one by a click
    /// or by Enter.
    fn draw_guidance(
        &self,
        canvas: &mut Canvas,
        text: &mut TextRenderer,
        m: &UiMetrics,
        layout: &Layout,
    ) {
        if layout.note.h <= 0.0 {
            return;
        }
        for (index, line) in layout.note_lines.iter().enumerate() {
            let row = Rect {
                y: layout.note.y + index as f64 * m.line_height,
                h: m.line_height,
                ..layout.note
            };
            text.draw_text(
                canvas,
                line,
                row.x,
                row.y + m.ascent,
                m.font_size,
                style().dim_text,
                row,
            );
        }
        let Some(url) = self.guide_url() else { return };
        let row = layout.guide;
        let baseline = m.baseline_in(row.y, row.h);
        let width = text.draw_text(
            canvas,
            url,
            row.x,
            baseline,
            m.font_size,
            style().link,
            row,
        ) - row.x;
        // An underline says it is a link, and the focus ring says the
        // keyboard is on it.
        canvas.fill_rect(
            Rect { x: row.x, y: baseline + (2.0 * m.scale).round(), w: width, h: (1.0 * m.scale).max(1.0) },
            style().link,
        );
        if self.focus == Stop::Guide {
            let ring = (1.0 * m.scale).max(1.0);
            for band in [
                Rect { x: row.x - ring, y: row.y, w: ring, h: row.h },
                Rect { x: row.x + width, y: row.y, w: ring, h: row.h },
                Rect { x: row.x - ring, y: row.y, w: width + 2.0 * ring, h: ring },
                Rect {
                    x: row.x - ring,
                    y: row.bottom() - ring,
                    w: width + 2.0 * ring,
                    h: ring,
                },
            ] {
                canvas.fill_rect(band, style().cursor_bg);
            }
        }
    }

    /// A few blended bands under and beside the frame. A modal that casts
    /// one is read as lying over the window instead of cut into it.
    fn draw_shadow(&self, canvas: &mut Canvas, frame: Rect, m: &UiMetrics) {
        let steps = 6;
        for step in 1..=steps {
            let spread = step as f64 * 2.0 * m.scale;
            canvas.blend_rect(
                Rect {
                    x: frame.x - spread,
                    y: frame.y - spread + 2.0 * m.scale,
                    w: frame.w + 2.0 * spread,
                    h: frame.h + 2.0 * spread,
                },
                Color::rgb(0, 0, 0),
                (28 / steps) as u8 + 4,
            );
        }
    }

    fn draw_rows(
        &self,
        canvas: &mut Canvas,
        text: &mut TextRenderer,
        m: &UiMetrics,
        layout: &Layout,
    ) {
        for (at, index) in self.visible().into_iter().enumerate() {
            let entry = &self.rows[index];
            let row = layout.row(at);
            let field = layout.field(at);
            let focused = self.focus == Stop::Row(index);
            text.draw_text(
                canvas,
                entry.label,
                row.x,
                m.baseline_in(row.y, row.h),
                m.font_size,
                if focused { style().text } else { style().dim_text },
                row,
            );
            // The focused field is ringed instead of filled, so the row
                // the keyboard is on is clear without a second highlight
            // colour fighting the cursor.
            if focused {
                let ring = (1.0 * m.scale).max(1.0);
                canvas.fill_rect(
                    Rect {
                        x: field.x - ring,
                        y: field.y - ring,
                        w: field.w + 2.0 * ring,
                        h: field.h + 2.0 * ring,
                    },
                    style().cursor_bg,
                );
            }
            match &entry.field {
                Field::Text(input) if focused => {
                    input.draw_on(canvas, text, m, field, style().field_bg, &super::input_style());
                }
                _ => {
                    canvas.fill_rect(field, style().field_bg);
                    text.draw_text(
                        canvas,
                        &entry.shown(),
                        field.x + m.pad,
                        m.baseline_in(field.y, field.h),
                        m.font_size,
                        style().text,
                        field,
                    );
                }
            }
            // A choice row carries the mark that says it opens a menu.
            if entry.is_choice() {
                text.draw_text(
                    canvas,
                    "v",
                    field.right() - m.pad * 2.0,
                    m.baseline_in(field.y, field.h),
                    m.font_size,
                    style().dim_text,
                    field,
                );
            }
        }
    }

    /// The list the wizard opens on: a new account first, then each one
    /// already configured.
    fn draw_pick(
        &self,
        canvas: &mut Canvas,
        text: &mut TextRenderer,
        m: &UiMetrics,
        layout: &Layout,
    ) {
        for entry in 0..self.pick_entries() {
            let row = layout.row(entry);
            let selected = entry == self.picked;
            if selected {
                canvas.fill_rect(row, style().selected_bg);
            }
            let label = match entry.checked_sub(1) {
                None => lb::NEW_ACCOUNT,
                Some(at) => self.existing[at].label.as_str(),
            };
            text.draw_text(
                canvas,
                label,
                row.x + m.pad,
                m.baseline_in(row.y, row.h),
                m.font_size,
                if selected { style().selected_text } else { style().text },
                row,
            );
        }
    }

    fn draw_summary(
        &self,
        canvas: &mut Canvas,
        text: &mut TextRenderer,
        m: &UiMetrics,
        layout: &Layout,
    ) {
        for (at, (label, value)) in self.summary().into_iter().enumerate() {
            let row = layout.row(at);
            let baseline = m.baseline_in(row.y, row.h);
            text.draw_text(
                canvas,
                label,
                row.x,
                baseline,
                m.font_size,
                style().dim_text,
                row,
            );
            text.draw_text(
                canvas,
                &value,
                layout.field_x,
                baseline,
                m.font_size,
                style().text,
                row,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_menu(
        &self,
        canvas: &mut Canvas,
        text: &mut TextRenderer,
        m: &UiMetrics,
        layout: &Layout,
        window: Rect,
        index: usize,
        highlighted: usize,
    ) {
        let rect = self.menu_rect(index, layout, window, m);
        self.draw_shadow(canvas, rect, m);
        draw_modal_frame(canvas, rect, (1.0 * m.scale).max(1.0), &super::modal_style());
        for (option, (label, _)) in self.options_of(index).iter().enumerate() {
            let row = Rect {
                x: rect.x,
                y: rect.y + option as f64 * m.row_height,
                w: rect.w,
                h: m.row_height,
            };
            let on = option == highlighted;
            if on {
                canvas.fill_rect(row, style().selected_bg);
            }
            text.draw_text(
                canvas,
                label,
                row.x + m.pad,
                m.baseline_in(row.y, row.h),
                m.font_size,
                if on { style().selected_text } else { style().text },
                row,
            );
        }
    }
}

/// The port a protocol answers on under a given security setting.
fn default_port(protocol: &str, security: &str) -> u16 {
    match (protocol, security) {
        ("jmap", _) => 443,
        ("imap", "tls") => 993,
        ("imap", _) => 143,
        ("pop3", "tls") => 995,
        ("pop3", _) => 110,
        ("smtp", "tls") => 465,
        ("smtp", "none") => 25,
        ("smtp", _) => 587,
        _ => 0,
    }
}

fn parse_port(text: &str) -> Option<u16> {
    match text.trim().parse::<u16>() {
        Ok(0) | Err(_) => None,
        Ok(port) => Some(port),
    }
}

/// Whether the text could be an address: one `@` with something either
/// side of it, and a dot in the domain.
fn is_address(text: &str) -> bool {
    let mut parts = text.split('@');
    let (Some(local), Some(domain), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    !local.is_empty()
        && domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
        && !domain.contains(char::is_whitespace)
}

#[cfg(test)]
mod tests {
    use super::super::fixtures::{metrics, press, Mono};
    use winit::keyboard::Key;

    use super::*;

    fn window() -> Rect {
        Rect { x: 0.0, y: 0.0, w: 1200.0, h: 800.0 }
    }

    fn tap(wizard: &mut Wizard, named: NamedKey) -> WizardAction {
        let key = Key::Named(named);
        wizard.key(&press(&key, None))
    }

    fn enter(wizard: &mut Wizard) -> WizardAction {
        tap(wizard, NamedKey::Enter)
    }

    /// Takes the step from a text row, where Enter moves on.
    fn continue_step(wizard: &mut Wizard) -> WizardAction {
        wizard.focus = Stop::Next;
        enter(wizard)
    }

    /// Fills in what the wizard needs and takes it to the Review step.
    fn filled() -> Wizard {
        let mut wizard = Wizard::new();
        wizard.set_value(RowKey::Name, "Personal");
        wizard.set_value(RowKey::Address, "jane@example.com");
        continue_step(&mut wizard);
        wizard.set_value(RowKey::IncomingPassword, "in-secret");
        continue_step(&mut wizard);
        continue_step(&mut wizard);
        wizard
    }

    #[test]
    fn the_servers_of_the_address_domain_are_offered_and_stay_editable() {
        let mut wizard = Wizard::new();
        wizard.set_value(RowKey::Address, "jane@example.com");
        continue_step(&mut wizard);

        let domain = "example.com";
        assert!(wizard.value(RowKey::IncomingHost).ends_with(domain));
        assert!(wizard.value(RowKey::OutgoingHost).ends_with(domain));
        assert_ne!(wizard.value(RowKey::IncomingHost), wizard.value(RowKey::OutgoingHost));
        assert_eq!(wizard.value(RowKey::IncomingUsername), "jane@example.com");
        assert_eq!(wizard.value(RowKey::OutgoingUsername), "jane@example.com");
        // An address with no name of its own borrows the address's.
        assert_eq!(wizard.value(RowKey::Name), "jane");

        wizard.set_value(RowKey::IncomingHost, "mail.example.net");
        assert_eq!(wizard.value(RowKey::IncomingHost), "mail.example.net");
    }

    #[test]
    fn an_address_that_is_not_one_holds_the_first_step() {
        let mut wizard = Wizard::new();
        wizard.set_value(RowKey::Address, "jane");
        assert_eq!(continue_step(&mut wizard), WizardAction::Changed);
        assert_eq!(wizard.step(), ACCOUNT);
        assert!(wizard.error().is_some());
        // The complaint puts the keyboard on the row it is about.
        assert_eq!(wizard.focused_key(), Some(RowKey::Address));

        wizard.set_value(RowKey::Address, "jane@example.com");
        continue_step(&mut wizard);
        assert_eq!(wizard.step(), INCOMING);
        assert!(wizard.error().is_none());
    }

    #[test]
    fn a_host_or_a_port_the_server_cannot_be_reached_on_holds_its_step() {
        let mut wizard = Wizard::new();
        wizard.set_value(RowKey::Address, "jane@example.com");
        continue_step(&mut wizard);

        wizard.set_value(RowKey::IncomingHost, "");
        continue_step(&mut wizard);
        assert_eq!(wizard.step(), INCOMING);
        assert_eq!(wizard.focused_key(), Some(RowKey::IncomingHost));

        wizard.set_value(RowKey::IncomingHost, "imap.example.com");
        wizard.set_value(RowKey::IncomingPort, "0");
        continue_step(&mut wizard);
        assert_eq!(wizard.step(), INCOMING);
        assert_eq!(wizard.focused_key(), Some(RowKey::IncomingPort));

        wizard.set_value(RowKey::IncomingPort, "993");
        continue_step(&mut wizard);
        assert_eq!(wizard.step(), OUTGOING);
    }

    #[test]
    fn switching_to_jmap_keeps_imap_discovery_out_of_the_saved_account() {
        let address = "jane@hosted.example";
        let mut wizard = Wizard::new();
        wizard.set_value(RowKey::Address, address);
        continue_step(&mut wizard);
        let answer = looked_up(crate::protocol::autoconfig::Source::Ispdb, None);
        wizard.discovery_finished(address, Some(answer.clone()));
        assert_eq!(wizard.value(RowKey::IncomingHost), answer.incoming.host);
        enter(&mut wizard);
        tap(&mut wizard, NamedKey::ArrowDown);
        enter(&mut wizard);
        wizard.discovery_finished(address, Some(answer));

        continue_step(&mut wizard);
        continue_step(&mut wizard);
        let WizardAction::Finish(draft) = enter(&mut wizard) else {
            panic!("the review step finishes");
        };
        let dir = std::env::temp_dir().join(format!("inboxctl-jmap-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("config.toml");
        crate::shared::config_file::write_atomically(&path, &draft.toml).unwrap();
        let saved = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(dir).unwrap();

        let config = crate::settings::config::Config::from_user_toml(&saved).unwrap();
        let mut reopened = Wizard::over(&config.accounts);
        tap(&mut reopened, NamedKey::ArrowDown);
        enter(&mut reopened);
        continue_step(&mut reopened);
        assert_eq!(reopened.value(RowKey::IncomingProtocol), "jmap");
        assert_eq!(reopened.value(RowKey::IncomingHost), address.split_once('@').unwrap().1);
        assert_eq!(reopened.value(RowKey::IncomingPort), default_port("jmap", "tls").to_string());
        assert_eq!(reopened.value(RowKey::IncomingSecurity), "tls");
        assert!(reopened.value(RowKey::IncomingUsername).is_empty());
    }

    #[test]
    fn a_port_nobody_typed_follows_the_protocol_and_a_typed_one_stays() {
        let mut wizard = Wizard::new();
        wizard.set_value(RowKey::Address, "jane@example.com");
        continue_step(&mut wizard);

        // The protocol row is the first of the incoming step.
        let opened_on = wizard.value(RowKey::IncomingPort).to_string();
        tap(&mut wizard, NamedKey::ArrowRight);
        assert_eq!(wizard.value(RowKey::IncomingProtocol), "jmap");
        let followed = wizard.value(RowKey::IncomingPort).to_string();
        assert_ne!(followed, opened_on);

        tap(&mut wizard, NamedKey::ArrowDown);
        tap(&mut wizard, NamedKey::ArrowDown);
        wizard.set_value(RowKey::IncomingPort, "");
        type_in(&mut wizard, "10993");
        tap(&mut wizard, NamedKey::ArrowUp);
        tap(&mut wizard, NamedKey::ArrowUp);
        tap(&mut wizard, NamedKey::ArrowRight);
        assert_eq!(wizard.value(RowKey::IncomingProtocol), "pop3");
        assert_eq!(wizard.value(RowKey::IncomingPort), "10993");
    }

    #[test]
    fn enter_on_a_choice_row_opens_its_menu_rather_than_taking_the_step() {
        let mut wizard = Wizard::new();
        wizard.set_value(RowKey::Address, "jane@example.com");
        continue_step(&mut wizard);
        assert_eq!(wizard.focused_key(), Some(RowKey::IncomingProtocol));
        let was = wizard.value(RowKey::IncomingProtocol).to_string();

        enter(&mut wizard);
        assert!(wizard.menu.is_some(), "the menu opened");
        assert_eq!(wizard.step(), INCOMING, "the step did not move");
        assert_eq!(wizard.value(RowKey::IncomingProtocol), was, "nothing was chosen yet");

        // The menu walks and picks on its own; Escape closes it without
        // walking the step back.
        tap(&mut wizard, NamedKey::ArrowDown);
        enter(&mut wizard);
        assert!(wizard.menu.is_none());
        assert_ne!(wizard.value(RowKey::IncomingProtocol), was);
        assert_eq!(wizard.step(), INCOMING);
    }

    #[test]
    fn j_and_k_walk_an_open_menu_without_being_typed() {
        let mut wizard = Wizard::new();
        wizard.set_value(RowKey::Address, "jane@example.com");
        continue_step(&mut wizard);
        let was = wizard.value(RowKey::IncomingProtocol).to_string();

        enter(&mut wizard);
        let (row, highlighted) = wizard.menu.expect("the menu opened");
        let j = Key::Character("j".into());
        let k = Key::Character("k".into());
        assert_eq!(wizard.key(&press(&j, None)), WizardAction::Changed);
        assert_eq!(wizard.menu, Some((row, highlighted + 1)));
        assert_eq!(wizard.key(&press(&k, None)), WizardAction::Changed);
        assert_eq!(wizard.menu, Some((row, highlighted)));
        assert_eq!(wizard.value(RowKey::IncomingProtocol), was, "walking chose nothing");
    }

    #[test]
    fn escape_closes_an_open_menu_before_it_walks_the_step_back() {
        let mut wizard = Wizard::new();
        wizard.set_value(RowKey::Address, "jane@example.com");
        continue_step(&mut wizard);
        let was = wizard.value(RowKey::IncomingProtocol).to_string();

        enter(&mut wizard);
        tap(&mut wizard, NamedKey::ArrowDown);
        assert_eq!(tap(&mut wizard, NamedKey::Escape), WizardAction::Changed);
        assert!(wizard.menu.is_none());
        assert_eq!(wizard.step(), INCOMING, "the step stayed");
        assert_eq!(wizard.value(RowKey::IncomingProtocol), was, "nothing was chosen");

        assert_eq!(tap(&mut wizard, NamedKey::Escape), WizardAction::Changed);
        assert_eq!(wizard.step(), ACCOUNT);
    }

    #[test]
    fn the_block_it_writes_parses_back_into_the_account_that_was_typed() {
        let wizard = filled();
        let block = wizard.account_toml();
        let value: toml::Value = toml::from_str(&block).expect("the block parses");
        let accounts = value["accounts"].as_array().expect("an accounts array");
        assert_eq!(accounts.len(), 1);

        let account: crate::content::email::Account =
            accounts[0].clone().try_into().expect("the account reads back");
        assert_eq!(account.name, wizard.value(RowKey::Name));
        assert_eq!(account.email_address.0, wizard.value(RowKey::Address));
        assert_eq!(account.incoming.host, wizard.value(RowKey::IncomingHost));
        assert_eq!(
            account.incoming.port.to_string(),
            wizard.value(RowKey::IncomingPort)
        );
        assert_eq!(account.incoming.protocol.as_str(), wizard.value(RowKey::IncomingProtocol));
        assert_eq!(account.incoming.security.as_str(), wizard.value(RowKey::IncomingSecurity));
        assert_eq!(account.outgoing.protocol, crate::content::email::Protocol::Smtp);
        assert_eq!(account.outgoing.host, wizard.value(RowKey::OutgoingHost));
        // The password is kept out of the file.
        assert_eq!(account.incoming.auth, crate::content::email::AuthMethod::Password);
        assert!(!block.contains("in-secret"), "the block carries a password");
    }

    /// The block is appended to the reader's own settings file, so what
    /// has to hold is that the merged file still reads as a configuration
    /// with the account in it.
    #[test]
    fn the_block_appended_to_a_settings_file_reads_back_as_a_configuration() {
        let wizard = filled();
        let file = format!("[general]\npoll_interval_secs = 300\n{}", wizard.account_toml());
        let config = crate::settings::config::Config::from_user_toml(&file).expect("the file reads");
        let account = config
            .accounts
            .iter()
            .find(|account| account.name == wizard.value(RowKey::Name))
            .expect("the account is in the file");
        assert_eq!(account.email_address.0, wizard.value(RowKey::Address));
        assert_eq!(account.outgoing.host, wizard.value(RowKey::OutgoingHost));
        assert!(account.enabled);
    }

    #[test]
    fn the_outgoing_password_opens_on_the_incoming_one_and_can_differ() {
        let wizard = filled();
        assert_eq!(wizard.value(RowKey::OutgoingPassword), "in-secret");

        let mut wizard = Wizard::new();
        wizard.set_value(RowKey::Address, "jane@example.com");
        continue_step(&mut wizard);
        wizard.set_value(RowKey::IncomingPassword, "in-secret");
        wizard.set_value(RowKey::OutgoingPassword, "out-secret");
        continue_step(&mut wizard);
        assert_eq!(wizard.value(RowKey::OutgoingPassword), "out-secret");
    }

    #[test]
    fn a_password_row_shows_bullets_rather_than_what_was_typed() {
        let mut wizard = Wizard::new();
        wizard.set_value(RowKey::IncomingPassword, "hunter2");
        let row = wizard
            .rows
            .iter()
            .find(|row| row.key == RowKey::IncomingPassword)
            .expect("the password row");
        assert_eq!(row.value(), "hunter2");
        let shown = row.shown();
        assert!(!shown.contains("hunter2"));
        assert_eq!(shown.chars().count(), "hunter2".chars().count());
    }

    #[test]
    fn escape_walks_back_a_step_and_leaves_from_the_first_one() {
        let mut wizard = Wizard::new();
        wizard.set_value(RowKey::Address, "jane@example.com");
        continue_step(&mut wizard);
        assert_eq!(wizard.step(), INCOMING);

        assert_eq!(tap(&mut wizard, NamedKey::Escape), WizardAction::Changed);
        assert_eq!(wizard.step(), ACCOUNT);
        // What was typed survives the walk back.
        assert_eq!(wizard.value(RowKey::Address), "jane@example.com");
        assert_eq!(tap(&mut wizard, NamedKey::Escape), WizardAction::Cancel);
    }

    #[test]
    fn the_last_step_hands_back_the_account_and_the_two_passwords() {
        let mut wizard = filled();
        wizard.set_value(RowKey::OutgoingPassword, "out-secret");
        assert_eq!(wizard.step(), REVIEW);
        // Review opens on the button that saves, so Enter is the save.
        assert_eq!(wizard.focus, Stop::Next);
        let WizardAction::Finish(draft) = enter(&mut wizard) else {
            panic!("the review step finishes");
        };
        assert_eq!(draft.name, "Personal");
        assert_eq!(draft.incoming_password, "in-secret");
        assert_eq!(draft.outgoing_password, "out-secret");
        assert_eq!(draft.toml, wizard.account_toml());
    }

    #[test]
    fn tab_walks_the_rows_of_the_step_and_ends_on_the_two_buttons() {
        let mut wizard = Wizard::new();
        wizard.set_value(RowKey::Address, "jane@example.com");
        continue_step(&mut wizard);

        let rows = wizard.visible();
        assert_eq!(wizard.focus, Stop::Row(rows[0]));
        for _ in 0..rows.len() + 5 {
            tap(&mut wizard, NamedKey::Tab);
        }
        assert_eq!(wizard.focus, Stop::Next, "Tab ends on the button that moves on");

        let mut back = 0;
        while wizard.focus != Stop::Row(rows[0]) && back < rows.len() + 5 {
            let key = Key::Named(NamedKey::Tab);
            wizard.key(&KeyPress { shift: true, ..press(&key, None) });
            back += 1;
        }
        assert_eq!(wizard.focus, Stop::Row(rows[0]), "Shift-Tab walks back to the first row");
    }

    #[test]
    fn the_buttons_say_what_they_do_on_the_step_they_are_on() {
        let mut wizard = Wizard::new();
        // The first step has nothing to go back to, so the pair leaves.
        let (back, next) = wizard.button_labels();
        assert_ne!(back, "Back");
        assert_ne!(next, "Save");

        wizard.set_value(RowKey::Address, "jane@example.com");
        continue_step(&mut wizard);
        assert_eq!(wizard.button_labels().0, "Back");

        continue_step(&mut wizard);
        continue_step(&mut wizard);
        assert_eq!(wizard.step(), REVIEW);
        assert_eq!(wizard.button_labels().1, "Save");
    }

    #[test]
    fn typing_lands_in_the_focused_row_only() {
        let mut wizard = Wizard::new();
        // The address is what the sheet opens on, because it is what the
        // rest of the step is worked out from.
        assert_eq!(wizard.focused_key(), Some(RowKey::Address));
        let j = Key::Character("j".into());
        wizard.key(&press(&j, Some("j")));
        assert_eq!(wizard.value(RowKey::Address), "j");
        assert_eq!(wizard.value(RowKey::Name), "");

        // Walking to the name row puts the typing there, and nothing
        // reaches the row that was left.
        while wizard.focused_key() != Some(RowKey::Name) {
            tap(&mut wizard, NamedKey::ArrowDown);
        }
        wizard.key(&press(&j, Some("j")));
        assert_eq!(wizard.value(RowKey::Name), "j");
        assert_eq!(wizard.value(RowKey::Address), "j");

        // A choice row takes no text at all.
        while wizard.focused_key() != Some(RowKey::Provider) {
            tap(&mut wizard, NamedKey::ArrowUp);
        }
        let was = wizard.value(RowKey::Provider).to_string();
        wizard.key(&press(&j, Some("j")));
        assert_eq!(wizard.value(RowKey::Provider), was);
    }

    #[test]
    fn a_click_takes_the_button_it_lands_on() {
        let mut wizard = Wizard::new();
        wizard.set_value(RowKey::Address, "jane@example.com");
        let m = metrics();
        let layout = wizard.layout(&Mono, window(), &m);

        let next = layout.next;
        wizard.click(&Mono, next.x + next.w / 2.0, next.y + next.h / 2.0, window(), &m);
        assert_eq!(wizard.step(), INCOMING, "the button that moves on took the step");

        let layout = wizard.layout(&Mono, window(), &m);
        let back = layout.back;
        wizard.click(&Mono, back.x + back.w / 2.0, back.y + back.h / 2.0, window(), &m);
        assert_eq!(wizard.step(), ACCOUNT, "the other one walked it back");

        // From the first step that same button leaves the wizard.
        let layout = wizard.layout(&Mono, window(), &m);
        let back = layout.back;
        assert_eq!(
            wizard.click(&Mono, back.x + back.w / 2.0, back.y + back.h / 2.0, window(), &m),
            WizardAction::Cancel
        );
    }

    #[test]
    fn a_click_focuses_the_row_under_it_and_opens_a_choice_row_menu() {
        let mut wizard = Wizard::new();
        wizard.set_value(RowKey::Address, "jane@example.com");
        continue_step(&mut wizard);
        let m = metrics();
        let layout = wizard.layout(&Mono, window(), &m);

        // The second row of the incoming step is the server name.
        let server = layout.row(1);
        wizard.click(&Mono, server.x + 4.0, server.y + server.h / 2.0, window(), &m);
        assert_eq!(wizard.focused_key(), Some(RowKey::IncomingHost));
        assert!(wizard.menu.is_none(), "a text row opens no menu");

        // The first is the protocol, and clicking it opens the menu.
        let protocol = layout.row(0);
        let was = wizard.value(RowKey::IncomingProtocol).to_string();
        wizard.click(&Mono, protocol.x + 4.0, protocol.y + protocol.h / 2.0, window(), &m);
        assert!(wizard.menu.is_some());
        assert_eq!(wizard.value(RowKey::IncomingProtocol), was, "opening chooses nothing");

        // A click on an option in the menu takes it.
        let menu = wizard.menu_rect(wizard.menu.expect("open").0, &layout, window(), &m);
        wizard.click(&Mono, menu.x + 4.0, menu.y + m.row_height * 1.5, window(), &m);
        assert!(wizard.menu.is_none());
        assert_ne!(wizard.value(RowKey::IncomingProtocol), was);
    }

    #[test]
    fn a_click_beside_the_modal_leaves_what_was_typed_alone() {
        let mut wizard = Wizard::new();
        wizard.set_value(RowKey::Name, "Personal");
        let m = metrics();
        let outside = wizard.layout(&Mono, window(), &m).frame;
        assert_eq!(
            wizard.click(&Mono, outside.x - 20.0, outside.y - 20.0, window(), &m),
            WizardAction::Pass
        );
        assert_eq!(wizard.value(RowKey::Name), "Personal");
    }

    #[test]
    fn the_frame_gives_every_row_and_both_buttons_room_inside_it() {
        let mut wizard = Wizard::new();
        wizard.set_value(RowKey::Address, "jane@example.com");
        continue_step(&mut wizard);
        let m = metrics();
        let layout = wizard.layout(&Mono, window(), &m);
        let frame = layout.frame;

        // Every row stands inside the frame, clear of its edges.
        for at in 0..wizard.visible().len() {
            let row = layout.row(at);
            assert!(row.x > frame.x, "row {at} is flush with the left edge");
            assert!(row.right() < frame.right(), "row {at} runs past the right edge");
            assert!(row.y > frame.y + m.header_height, "row {at} is under the title bar");
            assert!(row.bottom() < layout.back.y, "row {at} runs into the buttons");
        }
        // The rows stand apart.
        assert!(layout.pitch > m.row_height);
        // Both buttons are inside the frame, and side by side.
        assert!(layout.back.x > frame.x);
        assert!(layout.next.right() < frame.right());
        assert!(layout.back.right() < layout.next.x);
        assert!(layout.next.bottom() < frame.bottom());
    }

    /// Reads an account back out of the block the wizard wrote.
    fn account_from(wizard: &Wizard) -> crate::content::email::Account {
        let value: toml::Value =
            toml::from_str(&wizard.account_toml()).expect("the block parses");
        value["accounts"].as_array().expect("the accounts")[0]
            .clone()
            .try_into()
            .expect("the account reads back")
    }

    /// Types `text` into the focused row a character at a time, the way a
    /// person does, so what the wizard answers to each keystroke is what
    /// the test sees.
    fn type_in(wizard: &mut Wizard, text: &str) {
        for character in text.chars() {
            let key = Key::Character(character.to_string().into());
            let typed = character.to_string();
            wizard.key(&press(&key, Some(&typed)));
        }
    }

    /// Writing the address is saying which provider this is. Being asked
    /// to say it again on the row below is being asked twice.
    #[test]
    fn the_provider_row_follows_the_address_as_it_is_typed() {
        let mut wizard = Wizard::new();
        assert_eq!(wizard.focused_key(), Some(RowKey::Address));
        assert_eq!(wizard.value(RowKey::Provider), OTHER_PROVIDER);

        type_in(&mut wizard, "jane@gmail.co");
        assert_eq!(wizard.value(RowKey::Provider), OTHER_PROVIDER, "not a domain yet");

        type_in(&mut wizard, "m");
        assert_eq!(wizard.value(RowKey::Provider), "Gmail");
        // The servers come with it, without leaving the step.
        let preset = crate::protocol::autoconfig::labelled("Gmail").expect("the preset");
        assert_eq!(wizard.value(RowKey::IncomingHost), preset.incoming.host);
        assert_eq!(wizard.value(RowKey::OutgoingHost), preset.outgoing.host);
    }

    #[test]
    fn an_address_that_stops_matching_puts_the_provider_row_back() {
        let mut wizard = Wizard::new();
        type_in(&mut wizard, "jane@icloud.com");
        assert_eq!(wizard.value(RowKey::Provider), "iCloud");

        // Correcting the domain to one nothing is known about takes the
        // provider back off, leaving no iCloud servers behind.
        for _ in 0.."icloud.com".len() {
            tap(&mut wizard, NamedKey::Backspace);
        }
        type_in(&mut wizard, "example.com");
        assert_eq!(wizard.value(RowKey::Provider), OTHER_PROVIDER);
    }

    /// A provider taken up from the menu is an instruction, so it stands
    /// whatever is typed into the address afterwards.
    #[test]
    fn a_provider_taken_up_by_hand_outranks_the_address() {
        let mut wizard = Wizard::new();
        let provider = wizard
            .rows
            .iter()
            .position(|row| row.key == RowKey::Provider)
            .expect("the provider row");
        let fastmail = wizard
            .options_of(provider)
            .iter()
            .position(|(shown, _)| shown == "Fastmail")
            .expect("Fastmail is offered");
        wizard.choose(provider, fastmail);
        assert_eq!(wizard.value(RowKey::Provider), "Fastmail");

        while wizard.focused_key() != Some(RowKey::Address) {
            tap(&mut wizard, NamedKey::ArrowUp);
        }
        type_in(&mut wizard, "jane@gmail.com");
        assert_eq!(wizard.value(RowKey::Provider), "Fastmail", "the choice stands");
    }

    /// A host somebody typed is theirs. Recognising a provider from the
    /// address offers its servers to the rows nobody has written in and
    /// leaves that one alone.
    #[test]
    fn recognising_a_provider_does_not_overwrite_a_typed_host() {
        let mut wizard = Wizard::new();
        while wizard.focused_key() != Some(RowKey::Address) {
            tap(&mut wizard, NamedKey::ArrowDown);
        }
        type_in(&mut wizard, "jane@example.com");
        continue_step(&mut wizard);
        while wizard.focused_key() != Some(RowKey::IncomingHost) {
            tap(&mut wizard, NamedKey::ArrowDown);
        }
        type_in(&mut wizard, "mail.example.com");
        let typed = wizard.value(RowKey::IncomingHost).to_string();

        tap(&mut wizard, NamedKey::Escape);
        while wizard.focused_key() != Some(RowKey::Address) {
            tap(&mut wizard, NamedKey::ArrowUp);
        }
        for _ in 0.."jane@example.com".len() {
            tap(&mut wizard, NamedKey::Backspace);
        }
        type_in(&mut wizard, "jane@gmail.com");

        assert_eq!(wizard.value(RowKey::Provider), "Gmail");
        assert_eq!(wizard.value(RowKey::IncomingHost), typed, "the typed host stands");
        // The rows nobody typed take the provider's own.
        let preset = crate::protocol::autoconfig::labelled("Gmail").expect("the preset");
        assert_eq!(wizard.value(RowKey::OutgoingHost), preset.outgoing.host);
    }

    #[test]
    fn an_address_at_a_known_provider_brings_its_servers_and_its_password_page() {
        let mut wizard = Wizard::new();
        wizard.set_value(RowKey::Address, "jane@gmail.com");
        continue_step(&mut wizard);

        assert_eq!(wizard.value(RowKey::Provider), "Gmail");
        let preset = crate::protocol::autoconfig::labelled("Gmail").expect("the preset");
        assert_eq!(wizard.value(RowKey::IncomingHost), preset.incoming.host);
        assert_eq!(wizard.value(RowKey::IncomingPort), preset.incoming.port.to_string());
        assert_eq!(wizard.value(RowKey::OutgoingHost), preset.outgoing.host);
        assert_eq!(wizard.value(RowKey::OutgoingPort), preset.outgoing.port.to_string());
        // Gmail refuses the account password, so the step says so and
        // offers the page that issues the one it takes.
        let (note, url) = wizard.guidance().expect("Gmail says where its password comes from");
        assert_eq!(note, preset.note);
        assert_eq!(url, preset.app_password_url);
        assert_eq!(wizard.guide_url(), Some(preset.app_password_url));
    }

    #[test]
    fn an_address_at_no_known_provider_is_left_to_the_domains_own_servers() {
        let mut wizard = Wizard::new();
        wizard.set_value(RowKey::Address, "jane@example.com");
        continue_step(&mut wizard);

        assert_eq!(wizard.value(RowKey::Provider), OTHER_PROVIDER);
        assert!(wizard.value(RowKey::IncomingHost).ends_with("example.com"));
        // Nothing is known about this domain's passwords, so the step
        // claims nothing about them.
        assert!(wizard.guidance().is_none());
        assert!(wizard.guide_url().is_none());
    }

    #[test]
    fn taking_up_a_provider_replaces_the_servers_that_were_there() {
        let mut wizard = Wizard::new();
        wizard.set_value(RowKey::Address, "jane@example.com");
        continue_step(&mut wizard);
        let typed = wizard.value(RowKey::IncomingHost).to_string();

        tap(&mut wizard, NamedKey::Escape);
        wizard.set_value(RowKey::Provider, "Fastmail");
        wizard.apply_provider();
        let preset = crate::protocol::autoconfig::labelled("Fastmail").expect("the preset");
        assert_ne!(wizard.value(RowKey::IncomingHost), typed);
        assert_eq!(wizard.value(RowKey::IncomingHost), preset.incoming.host);
        assert_eq!(wizard.value(RowKey::IncomingProtocol), preset.incoming.protocol.as_str());
    }

    /// The link is a stop the keyboard reaches and a line a click
    /// reaches, and taking it asks the caller to open that page.
    #[test]
    fn the_password_page_is_reachable_by_key_and_by_click() {
        let mut wizard = Wizard::new();
        wizard.set_value(RowKey::Address, "jane@gmail.com");
        continue_step(&mut wizard);
        let url = wizard.guide_url().expect("Gmail has a page");

        assert!(wizard.stops().contains(&Stop::Guide));
        wizard.focus = Stop::Guide;
        assert_eq!(enter(&mut wizard), WizardAction::OpenGuide(url.to_string()));

        let error = format!("line 353: accounts.Mailbox.org: {}", crate::labels::accounts::IMAP_SECURITY);
        wizard.report(error.clone());
        let m = metrics();
        let layout = wizard.layout(&Mono, window(), &m);
        for (source, lines, rect) in [
            (wizard.guidance().unwrap().0, &layout.note_lines, layout.note),
            (error.as_str(), &layout.status.as_ref().unwrap().0, layout.error),
        ] {
            assert_eq!(lines.join(" "), source);
            assert!(lines.iter().all(|line| Mono.measure_str(line, m.font_size) <= rect.w));
            assert!(lines.len() as f64 * m.line_height <= rect.h);
        }
        assert!(layout.guide.bottom() <= layout.error.y);
        assert!(layout.error.bottom() <= layout.back.y);
        assert!(layout.guide.h > 0.0, "the link has a line of its own");
        assert!(layout.note.h > 0.0, "the note has room above it");
        assert!(layout.note.bottom() <= layout.guide.y);
        assert!(layout.guide.bottom() <= layout.back.y, "the link clears the buttons");
        assert_eq!(
            wizard.click(&Mono, layout.guide.x + 4.0, layout.guide.y + layout.guide.h / 2.0, window(), &m),
            WizardAction::OpenGuide(url.to_string())
        );
    }

    /// Microsoft turned password logins off for personal accounts. There
    /// is no page to send anyone to, so the step says why instead of
    /// offering a link that would answer nothing.
    #[test]
    fn a_provider_with_no_password_page_says_so_and_offers_no_link() {
        let mut wizard = Wizard::new();
        wizard.set_value(RowKey::Address, "jane@outlook.com");
        continue_step(&mut wizard);

        let (note, url) = wizard.guidance().expect("Outlook still has something to say");
        assert!(!note.trim().is_empty());
        assert!(url.is_empty());
        assert!(wizard.guide_url().is_none());
        assert!(!wizard.stops().contains(&Stop::Guide));

        let m = metrics();
        let layout = wizard.layout(&Mono, window(), &m);
        assert!(layout.note.h > 0.0, "the reason is on screen");
        assert_eq!(layout.guide.h, 0.0, "no link line");
    }

    /// The wizard writes a password account whatever the provider is: the
    /// browser sign-in it used to offer needed a registration nobody has.
    #[test]
    fn a_known_provider_still_writes_a_password_account() {
        let mut wizard = Wizard::new();
        wizard.set_value(RowKey::Name, "Personal");
        wizard.set_value(RowKey::Address, "jane@gmail.com");
        continue_step(&mut wizard);
        wizard.set_value(RowKey::IncomingPassword, "app-password");
        continue_step(&mut wizard);
        continue_step(&mut wizard);
        assert_eq!(wizard.step(), REVIEW);

        let account = account_from(&wizard);
        assert_eq!(account.incoming.auth, crate::content::email::AuthMethod::Password);
        assert_eq!(account.outgoing.auth, crate::content::email::AuthMethod::Password);
        assert!(!wizard.account_toml().contains("app-password"));
    }

    /// One account read out of a settings file, for the tests that edit one.
    fn configured(auth: &str) -> Vec<crate::content::email::Account> {
        let file = format!(
            "[general]\npoll_interval_secs = 300\n\n\
             [[accounts]]\nname = \"Work\"\nemail_address = \"jane@work.example\"\n\n\
             [accounts.incoming]\nprotocol = \"imap\"\nhost = \"imap.work.example\"\n\
             port = 993\nsecurity = \"tls\"\nusername = \"jane\"\nauth = {auth}\n\n\
             [accounts.outgoing]\nprotocol = \"smtp\"\nhost = \"smtp.work.example\"\n\
             port = 587\nsecurity = \"start_tls\"\nusername = \"jane\"\nauth = {auth}\n"
        );
        crate::settings::config::Config::from_user_toml(&file).expect("the file reads").accounts
    }

    #[test]
    fn opening_over_accounts_offers_them_before_a_new_one() {
        let accounts = configured("\"password\"");
        let mut wizard = Wizard::over(&accounts);
        assert_eq!(wizard.stage, Stage::Pick);
        assert_eq!(wizard.pick_entries(), accounts.len() + 1);
        // The first entry is the new account, so the wizard opened on the
        // thing it did before there was anything to edit.
        assert_eq!(wizard.picked, 0);

        enter(&mut wizard);
        assert_eq!(wizard.stage, Stage::Form);
        assert_eq!(wizard.step(), ACCOUNT);
        assert_eq!(wizard.value(RowKey::Address), "", "a new account starts empty");
        assert_eq!(wizard.draft().replaces, None);

        // With nothing configured there is nothing to offer, so the form
        // is what opens.
        assert_eq!(Wizard::over(&[]).stage, Stage::Form);
    }

    #[test]
    fn taking_up_a_configured_account_fills_the_rows_and_rewrites_that_one() {
        let accounts = configured("\"password\"");
        let mut wizard = Wizard::over(&accounts);
        tap(&mut wizard, NamedKey::ArrowDown);
        assert_eq!(wizard.picked, 1);
        enter(&mut wizard);

        assert_eq!(wizard.stage, Stage::Form);
        assert_eq!(wizard.value(RowKey::Name), accounts[0].name);
        assert_eq!(wizard.value(RowKey::Address), accounts[0].email_address.0);
        assert_eq!(wizard.value(RowKey::IncomingHost), accounts[0].incoming.host);
        assert_eq!(wizard.value(RowKey::OutgoingPort), accounts[0].outgoing.port.to_string());
        // The password is in the credential cache, which hands nothing
        // back, so the field opens empty.
        assert_eq!(wizard.value(RowKey::IncomingPassword), "");
        assert_eq!(wizard.draft().replaces, Some(0));

        // Escape goes back to the list; it does not leave the wizard.
        assert_eq!(tap(&mut wizard, NamedKey::Escape), WizardAction::Changed);
        assert_eq!(wizard.stage, Stage::Pick);
        assert_eq!(tap(&mut wizard, NamedKey::Escape), WizardAction::Cancel);
    }

    /// An account that runs a command for its password keeps doing that
    /// when its host is corrected; only a password typed in here replaces
    /// how it logs in.
    #[test]
    fn editing_an_account_leaves_how_it_logs_in_alone() {
        let accounts = configured("{ password_command = \"pass show mail/work\" }");
        let mut wizard = Wizard::over(&accounts);
        wizard.picked = 1;
        wizard.take_picked();
        wizard.set_value(RowKey::IncomingHost, "mail.work.example");

        let account = account_from(&wizard);
        assert_eq!(account.incoming.host, "mail.work.example");
        assert_eq!(
            account.incoming.auth,
            crate::content::email::AuthMethod::PasswordCommand("pass show mail/work".into())
        );

        // Typing a password is what says the command is no longer how it
        // logs in.
        wizard.set_value(RowKey::IncomingPassword, "hunter2");
        assert_eq!(account_from(&wizard).incoming.auth, crate::content::email::AuthMethod::Password);
    }

    /// An OAuth account written by hand is not something the wizard
    /// offers to make, but correcting a host on one must not throw its
    /// registration away.
    #[test]
    fn editing_an_oauth_account_leaves_its_registration_where_it_is() {
        let accounts = configured(
            "{ oauth2 = { provider = \"google\", client_id = \"abc\", client_secret = \"shh\" } }",
        );
        let mut wizard = Wizard::over(&accounts);
        wizard.picked = 1;
        wizard.take_picked();
        wizard.set_value(RowKey::IncomingHost, "mail.work.example");

        let account = account_from(&wizard);
        assert_eq!(account.incoming.host, "mail.work.example");
        let oauth = account.incoming.auth.oauth2().cloned().expect("the oauth block survived");
        assert_eq!(oauth.client_id, "abc");
        assert_eq!(oauth.client_secret.as_deref(), Some("shh"));
    }

    #[test]
    fn the_test_button_is_offered_on_the_last_step_only() {
        let mut wizard = filled();
        assert_eq!(wizard.step(), REVIEW);
        assert!(wizard.stops().contains(&Stop::Test));

        let m = metrics();
        assert!(wizard.layout(&Mono, window(), &m).test.w > 0.0);

        tap(&mut wizard, NamedKey::Escape);
        assert!(!wizard.stops().contains(&Stop::Test));
        assert_eq!(wizard.layout(&Mono, window(), &m).test.w, 0.0);
    }

    #[test]
    fn asking_for_a_test_hands_the_account_over_and_says_it_is_running() {
        let mut wizard = filled();
        wizard.focus = Stop::Test;
        let WizardAction::Test(draft) = enter(&mut wizard) else {
            panic!("the test button asks for a test");
        };
        assert_eq!(draft.toml, wizard.account_toml());
        assert!(matches!(wizard.probe, Probe::Running(_)));
        // A second press while one is running asks for nothing more.
        assert_eq!(enter(&mut wizard), WizardAction::Pass);

        wizard.probe_finished(Err("Incoming (imap.example.com): refused".into()));
        let (line, _) = wizard.status().expect("the answer is on screen");
        assert!(line.contains("refused"));

        wizard.probe_finished(Ok("Both answered".into()));
        assert!(wizard.status().expect("the answer is on screen").0.contains("Both answered"));
    }

    #[test]
    fn a_menu_that_would_fall_out_of_the_window_opens_upward() {
        let mut wizard = Wizard::new();
        wizard.set_value(RowKey::Address, "jane@example.com");
        continue_step(&mut wizard);
        let m = metrics();

        let roomy = window();
        let layout = wizard.layout(&Mono, roomy, &m);
        let below = wizard.menu_rect(2, &layout, roomy, &m);
        assert!(below.y >= layout.field(0).bottom(), "there was room below");

        // A window with no room under the row puts the menu above it. A
        // window shorter than the frame puts the frame at the top, so the
        // rows are at the same height whatever height is chosen here.
        let options = wizard.options_of(2).len() as f64;
        let probe = wizard.layout(&Mono, Rect { h: 1.0, ..roomy }, &m);
        let tight = Rect { h: probe.field(0).bottom() + options * m.row_height - 1.0, ..roomy };
        let layout = wizard.layout(&Mono, tight, &m);
        let field = layout.field(0);
        assert!(
            field.bottom() + options * m.row_height > tight.bottom(),
            "the window has to be too short for the menu to fit under the row"
        );
        let above = wizard.menu_rect(2, &layout, tight, &m);
        assert!(above.bottom() <= field.y + 1.0, "the menu opened upward");
        assert!(above.y >= tight.y);
    }

    /// One answer a lookup could come back with, on hosts and ports no
    /// preset and no guess would produce, so a row that took it is told
    /// apart from a row that kept what it had.
    fn looked_up(
        source: crate::protocol::autoconfig::Source,
        oauth: Option<&'static str>,
    ) -> crate::protocol::autoconfig::Settings {
        use crate::content::email::{ConnectionSecurity, Protocol};
        let endpoint = |protocol, host: &str, port| crate::protocol::autoconfig::Endpoint {
            protocol,
            host: host.to_string(),
            port,
            security: ConnectionSecurity::StartTls,
            username: "jane.doe".to_string(),
            oauth_provider: oauth,
        };
        crate::protocol::autoconfig::Settings {
            source,
            incoming: endpoint(Protocol::Imap, "mail.hosted.example", 143),
            outgoing: endpoint(Protocol::Smtp, "send.hosted.example", 2525),
            display_name: None,
        }
    }

    /// Types one character into a row, which is the only way a row is
    /// settled by the reader rather than by the wizard.
    fn type_into(wizard: &mut Wizard, key: RowKey) {
        let index =
            wizard.rows.iter().position(|row| row.key == key).expect("the row is there");
        wizard.focus = Stop::Row(index);
        let character = Key::Character("x".into());
        wizard.key(&press(&character, Some("x")));
    }

    #[test]
    fn leaving_the_first_step_asks_for_a_lookup_and_takes_what_it_finds() {
        let mut wizard = Wizard::new();
        wizard.set_value(RowKey::Address, "jane@hosted.example");
        assert_eq!(
            continue_step(&mut wizard),
            WizardAction::Discover("jane@hosted.example".to_string())
        );
        // The step moved on over the derived hosts instead of waiting.
        assert_eq!(wizard.step(), INCOMING);
        assert_eq!(wizard.lookup(), &Lookup::Running);
        assert!(wizard.value(RowKey::IncomingHost).ends_with("hosted.example"));

        let answer = looked_up(crate::protocol::autoconfig::Source::Ispdb, None);
        wizard.discovery_finished("jane@hosted.example", Some(answer.clone()));
        assert_eq!(wizard.value(RowKey::IncomingHost), answer.incoming.host);
        assert_eq!(wizard.value(RowKey::IncomingPort), answer.incoming.port.to_string());
        assert_eq!(
            wizard.value(RowKey::IncomingSecurity),
            answer.incoming.security.as_str()
        );
        assert_eq!(wizard.value(RowKey::IncomingUsername), answer.incoming.username);
        assert_eq!(wizard.value(RowKey::OutgoingHost), answer.outgoing.host);
        assert_eq!(wizard.value(RowKey::OutgoingPort), answer.outgoing.port.to_string());

        // The line under the rows names the source that answered.
        let Lookup::Answered(said) = wizard.lookup() else {
            panic!("no source was named")
        };
        assert!(said.contains(&answer.source.describe()));
        assert!(wizard.status().is_some());

        // What the lookup filled is still a field to type in.
        wizard.set_value(RowKey::IncomingHost, "mail.elsewhere.example");
        assert_eq!(wizard.value(RowKey::IncomingHost), "mail.elsewhere.example");
    }

    #[test]
    fn a_row_the_reader_typed_in_survives_the_lookup() {
        let mut wizard = Wizard::new();
        wizard.set_value(RowKey::Address, "jane@hosted.example");
        continue_step(&mut wizard);
        type_into(&mut wizard, RowKey::IncomingHost);
        let typed = wizard.value(RowKey::IncomingHost).to_string();

        let answer = looked_up(crate::protocol::autoconfig::Source::Ispdb, None);
        assert_ne!(typed, answer.incoming.host);
        wizard.discovery_finished("jane@hosted.example", Some(answer.clone()));
        assert_eq!(wizard.value(RowKey::IncomingHost), typed);
        // A row nobody settled took the looked-up value all the same.
        assert_eq!(wizard.value(RowKey::OutgoingHost), answer.outgoing.host);
    }

    #[test]
    fn a_lookup_that_answers_nothing_leaves_the_derived_hosts_and_reports_nothing() {
        let mut wizard = Wizard::new();
        wizard.set_value(RowKey::Address, "jane@hosted.example");
        continue_step(&mut wizard);
        let derived = wizard.value(RowKey::IncomingHost).to_string();

        wizard.discovery_finished("jane@hosted.example", None);
        assert_eq!(wizard.value(RowKey::IncomingHost), derived);
        assert_eq!(wizard.lookup(), &Lookup::Idle);
        assert!(wizard.error().is_none());
        assert!(wizard.status().is_none(), "a lookup that found nothing said something");
    }

    #[test]
    fn an_answer_for_an_address_the_rows_no_longer_hold_is_dropped() {
        let mut wizard = Wizard::new();
        wizard.set_value(RowKey::Address, "jane@hosted.example");
        continue_step(&mut wizard);
        wizard.set_value(RowKey::Address, "jane@elsewhere.example");
        let host = wizard.value(RowKey::IncomingHost).to_string();

        wizard.discovery_finished(
            "jane@hosted.example",
            Some(looked_up(crate::protocol::autoconfig::Source::Ispdb, None)),
        );
        assert_eq!(wizard.value(RowKey::IncomingHost), host);
    }

    #[test]
    fn a_jmap_answer_leaves_no_user_name_to_open_the_session_with() {
        let mut wizard = Wizard::new();
        wizard.set_value(RowKey::Address, "jane@hosted.example");
        continue_step(&mut wizard);

        let mut answer = looked_up(crate::protocol::autoconfig::Source::Ispdb, Some("fastmail"));
        answer.incoming.protocol = crate::content::email::Protocol::Jmap;
        wizard.discovery_finished("jane@hosted.example", Some(answer));
        assert_eq!(
            wizard.value(RowKey::IncomingProtocol),
            crate::content::email::Protocol::Jmap.as_str()
        );
        assert_eq!(wizard.value(RowKey::IncomingUsername), "");
    }

    #[test]
    fn an_account_already_in_the_file_is_not_looked_up_again() {
        let accounts = configured("\"password\"");
        let mut wizard = Wizard::over(&accounts);
        wizard.picked = 1;
        wizard.take_picked();
        let host = wizard.value(RowKey::IncomingHost).to_string();

        assert_eq!(continue_step(&mut wizard), WizardAction::Changed);
        assert_eq!(wizard.lookup(), &Lookup::Idle);
        // And an answer that somehow arrived would find every row settled.
        let address = wizard.value(RowKey::Address).to_string();
        wizard.discovery_finished(
            &address,
            Some(looked_up(crate::protocol::autoconfig::Source::Ispdb, None)),
        );
        assert_eq!(wizard.value(RowKey::IncomingHost), host);
    }
}
