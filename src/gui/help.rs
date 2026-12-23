//! What the help browser has to show.
//!
//! All but one topic is a Markdown file shipped in `docs/`, compiled in so
//! a running binary needs nothing on disk. The exception, Shortcuts, is
//! derived from [`shortcuts`] — the same aligned text the `? k` window
//! shows — so the key list has one source and the two views cannot drift
//! apart.
//!
//! A topic from a file carries the file's name, which is how a Markdown
//! link in one page — `[Configuration](configuration.md)` — finds the
//! topic it means. The name is the whole reason [`Topic::file`] exists:
//! the pages are read both here and in the repository, and a relative
//! link is what serves both.

use std::borrow::Cow;
use std::sync::OnceLock;

use crate::gui::keys::Keymap;
use crate::settings::keybindings::Command;

/// What the documentation windows write at the right end of their title
/// bar: the key that opens a search over what they are showing, named for
/// the keyboard in front of the reader and not for anybody else's.
pub fn search_hint() -> &'static str {
    static HINT: OnceLock<String> = OnceLock::new();
    HINT.get_or_init(|| crate::labels::help::search_hint(crate::gui::platform::ACCEL))
}

/// Where the key column ends and the descriptions begin, in characters.
/// The list is written aligned to it and written out aligned to it again,
/// since the modifier filled into a row is a character wider on one
/// keyboard than on another.
const KEYS_WIDTH: usize = 16;

/// The key list as the Shortcuts window and the Shortcuts topic show it:
/// [`crate::labels::help::SHORTCUTS`] with the accelerator named for this
/// keyboard, every command's keys as `keymap` binds them, and the key
/// column squared up around them. Built when a window asks for it, which
/// is seldom; the keys can change between two asks.
pub fn shortcuts(keymap: &Keymap) -> String {
    let text = crate::labels::help::SHORTCUTS.replace("{accel}", crate::gui::platform::ACCEL);
    aligned(&bound(&text, keymap))
}

/// `text` with each `{path}` replaced by the keys bound to the command at
/// that path. A row whose own keys name a command with no key is left
/// out, and its continuation lines with it.
fn bound(text: &str, keymap: &Keymap) -> String {
    let mut out = String::new();
    let mut dropping = false;
    let mut heading = true;
    for line in text.lines() {
        let row = if heading || line.is_empty() { None } else { split_row(line) };
        let continuation = !heading && !line.is_empty() && row.is_none();
        heading = line.is_empty();
        if continuation && dropping {
            continue;
        }
        dropping = false;
        let filled = match row {
            Some((keys, description)) => match fill(keys, keymap) {
                Some(keys) => format!("{keys}  {}", fill(description, keymap).unwrap_or_else(|| description.to_string())),
                None => {
                    dropping = true;
                    continue;
                }
            },
            None => fill(line, keymap).unwrap_or_else(|| line.to_string()),
        };
        out.push_str(&filled);
        out.push('\n');
    }
    out
}

/// `text` with its `{path}` references filled in; `None` when one of them
/// names a command with no key. Braces around anything else are kept.
fn fill(text: &str, keymap: &Keymap) -> Option<String> {
    let mut out = String::new();
    let mut rest = text;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        let command = after.find('}').and_then(|close| Some((Command::from_path(&after[..close])?, close)));
        match command {
            Some((command, close)) => {
                let sequences = keymap.sequences(command);
                if sequences.is_empty() {
                    return None;
                }
                out.push_str(&sequences.join(", "));
                rest = &after[close + 1..];
            }
            None => {
                out.push('{');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    Some(out)
}

/// Sets every row's description on [`KEYS_WIDTH`], and every continuation
/// line under it. A block's first line is its section's name; any other
/// line without the gap of a row continues the row above, however it is
/// indented.
fn aligned(text: &str) -> String {
    let mut out = String::new();
    let mut heading = true;
    for line in text.lines() {
        match split_row(line) {
            _ if heading || line.is_empty() => out.push_str(line),
            Some((keys, description)) => {
                out.push_str(&format!("{keys:<width$}{description}", width = KEYS_WIDTH));
            }
            None => {
                out.push_str(&format!("{:width$}{}", "", line.trim_start(), width = KEYS_WIDTH));
            }
        }
        heading = line.is_empty();
        out.push('\n');
    }
    out
}

/// One entry in the help browser's sidebar.
pub struct Topic {
    pub title: &'static str,
    /// The file under `docs/` this topic was compiled from, which a link
    /// naming it resolves to. `None` for a topic with no file behind it.
    pub file: Option<&'static str>,
    pub source: Cow<'static, str>,
}

impl Topic {
    fn from_file(title: &'static str, file: &'static str, source: &'static str) -> Self {
        Topic { title, file: Some(file), source: Cow::Borrowed(source) }
    }
}

/// The sidebar, in order, its key list spelled from `keymap`.
pub fn topics(keymap: &Keymap) -> Vec<Topic> {
    vec![
        Topic::from_file(
            crate::labels::help::TOPIC_BASICS,
            "basics.md",
            include_str!("../../docs/basics.md"),
        ),
        Topic {
            title: crate::labels::help::TOPIC_SHORTCUTS,
            file: None,
            source: Cow::Owned(shortcuts_markdown(&shortcuts(keymap))),
        },
        Topic::from_file(
            crate::labels::help::TOPIC_MESSAGE_RULES,
            "message-rules.md",
            include_str!("../../docs/message-rules.md"),
        ),
        Topic::from_file(
            crate::labels::help::TOPIC_DISPLAY_RULES,
            "display-rules.md",
            include_str!("../../docs/display-rules.md"),
        ),
        Topic::from_file(
            crate::labels::help::TOPIC_CONFIGURATION,
            "configuration.md",
            include_str!("../../docs/configuration.md"),
        ),
        Topic::from_file(
            crate::labels::help::TOPIC_EDITOR,
            "editor.md",
            include_str!("../../docs/editor.md"),
        ),
        Topic::from_file(
            crate::labels::help::TOPIC_MCP,
            "mcp.md",
            include_str!("../../docs/mcp.md"),
        ),
    ]
}

/// The aligned key list as Markdown: each section a heading, each row a
/// list item whose keys are a code span.
fn shortcuts_markdown(text: &str) -> String {
    let mut out = String::from(crate::labels::help::SHORTCUTS_HEADING);
    for block in text.split("\n\n") {
        let mut lines = block.lines();
        let Some(section) = lines.next() else { continue };
        out.push_str(&format!("\n## {section}\n\n"));
        for line in lines {
            match split_row(line) {
                Some((keys, description)) => {
                    out.push_str(&format!("- `{keys}` — {}\n", escape(description)));
                }
                // A continuation of the row above: one item, one paragraph.
                None => {
                    let trimmed = line.trim();
                    if !trimmed.is_empty() {
                        // Drop the newline the previous row ended with.
                        out.pop();
                        out.push_str(&format!(" {}\n", escape(trimmed)));
                    }
                }
            }
        }
    }
    out
}

/// A row's keys and what they do, split at the run of spaces between them.
/// `None` for a continuation line, which starts with the gap instead.
pub fn split_row(line: &str) -> Option<(&str, &str)> {
    if line.starts_with(' ') {
        return None;
    }
    let gap = line.find("  ")?;
    let (keys, rest) = line.split_at(gap);
    Some((keys.trim_end(), rest.trim_start()))
}

/// Keeps prose out of Markdown's way — the key list writes `*`, `_` and
/// backticks as themselves.
fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for character in text.chars() {
        if matches!(character, '*' | '_' | '`' | '[' | ']' | '<' | '>' | '\\') {
            out.push('\\');
        }
        out.push(character);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Where a line's description starts, in characters.
    fn description_column(line: &str) -> usize {
        match split_row(line) {
            Some((keys, _)) => {
                keys.chars().count()
                    + line[keys.len()..].chars().take_while(|c| *c == ' ').count()
            }
            None => line.chars().take_while(|c| *c == ' ').count(),
        }
    }

    #[test]
    fn the_key_list_names_the_accelerator_this_keyboard_takes() {
        let accel = crate::gui::platform::ACCEL;
        let list = shortcuts(&Keymap::default());

        assert!(!list.contains("{accel}"), "a row was left unfilled");
        assert!(list.contains(&format!("{accel}-S")), "no {accel}-S row");
        // A Command chord belongs to the keyboard that has a Command key,
        // and to no other.
        assert_eq!(list.contains("Cmd"), accel == "Cmd");
    }

    #[test]
    fn every_row_of_the_key_list_sets_its_description_on_one_column() {
        for line in shortcuts(&Keymap::default()).lines() {
            // Section names and the blank lines between blocks carry no
            // description to line up.
            if line.is_empty() || split_row(line).is_none() && !line.starts_with(' ') {
                continue;
            }
            assert_eq!(description_column(line), KEYS_WIDTH, "{line:?}");
        }
    }

    #[test]
    fn aligning_squares_up_rows_whatever_their_keys_measure() {
        let out = aligned("Windows\nCmd-W  Close it\nCtrl-Shift-Z  Redo\n     and again\n");

        let mut lines = out.lines();
        assert_eq!(lines.next(), Some("Windows"));
        for line in lines {
            assert_eq!(description_column(line), KEYS_WIDTH, "{line:?}");
        }
    }

    #[test]
    fn aligning_keeps_the_blank_line_that_separates_two_sections() {
        let out = aligned("Windows\nn n  New message\n\nHelp\n? ?  Help\n");
        assert_eq!(out.split("\n\n").count(), 2);
    }

    #[test]
    fn the_search_hint_names_the_key_this_keyboard_has_and_not_the_other_one() {
        let accel = crate::gui::platform::ACCEL;
        let hint = search_hint();
        assert!(hint.contains(&format!("{accel}-F")), "{hint} does not name {accel}-F");
        let elsewhere = if accel == "Cmd" { "Ctrl" } else { "Cmd" };
        assert!(!hint.contains(elsewhere), "{hint} names {elsewhere} as well");
    }

    #[test]
    fn a_section_becomes_a_heading_and_its_rows_become_items() {
        let markdown = shortcuts_markdown("Navigation\nj    Next message\nk    Previous\n");
        assert!(markdown.contains("## Navigation\n"));
        assert!(markdown.contains("- `j` — Next message\n"));
        assert!(markdown.contains("- `k` — Previous\n"));
    }

    #[test]
    fn a_continued_description_stays_with_its_row() {
        let markdown = shortcuts_markdown("Windows\nM ...   Same actions,\n        continued here\n");
        assert!(markdown.contains("- `M ...` — Same actions, continued here\n"));
    }

    #[test]
    fn every_section_of_the_key_list_reaches_the_markdown() {
        let list = shortcuts(&Keymap::default());
        let markdown = shortcuts_markdown(&list);
        for block in list.split("\n\n") {
            let section = block.lines().next().expect("a section names itself");
            assert!(markdown.contains(&format!("## {section}\n")), "{section} is missing");
        }
    }

    #[test]
    fn every_key_row_reaches_the_markdown() {
        let list = shortcuts(&Keymap::default());
        let markdown = shortcuts_markdown(&list);
        let rows = list.lines().filter_map(split_row);
        let mut counted = 0;
        for (keys, _) in rows {
            assert!(markdown.contains(&format!("- `{keys}` — ")), "{keys} is missing");
            counted += 1;
        }
        assert!(counted > 0, "the key list has rows to convert");
    }

    #[test]
    fn markdown_punctuation_in_a_description_is_written_as_itself() {
        let markdown = shortcuts_markdown("Windows\nx    a *star* and a `tick`\n");
        assert!(markdown.contains(r"a \*star\* and a \`tick\`"));
    }

    #[test]
    fn the_sidebar_offers_every_topic_with_something_to_show() {
        for topic in topics(&Keymap::default()) {
            assert!(!topic.title.is_empty());
            assert!(topic.source.contains('#'), "{} has no headings", topic.title);
        }
    }

    fn keymap(keys: &str) -> Keymap {
        Keymap::from_config(&crate::settings::config::Config::from_user_toml(keys).expect("test settings"))
    }

    #[test]
    fn the_key_list_names_the_keys_the_configuration_binds() {
        let list = shortcuts(&keymap("[keys]\npage_forward = \"Ctrl-D\"\n[keys.mark]\nread = \"x\"\n"));
        let row = |command: &str| {
            let (_, description) = crate::labels::help::SHORTCUTS.lines()
                .filter_map(split_row)
                .find(|(keys, _)| *keys == command)?;
            list.lines()
                .filter_map(split_row)
                .find(|(_, text)| *text == description)
                .map(|(keys, _)| keys.to_string())
        };
        assert_eq!(row("{mark.read}").as_deref(), Some("m x"));
        assert_eq!(row("{page_forward}, PgDn").as_deref(), Some("Ctrl-D, PgDn"));
        assert_eq!(row("{mark.unread}").as_deref(), Some("m u"));
    }

    #[test]
    fn a_command_with_no_key_leaves_the_list_with_its_continuation() {
        let keys = keymap("[keys.folder]\nhide = \"\"\n");
        let keep = "Folders\n{folder.ignore}  Ignore\n    Second continuation";
        let rows = "Folders\n{folder.hide}  Hide\n    First continuation\n{folder.ignore}  Ignore\n    Second continuation";
        assert_eq!(bound(rows, &keys), bound(keep, &Keymap::default()));
    }

    #[test]
    fn a_continuation_is_indented_under_its_description() {
        let list = shortcuts(&Keymap::default());
        let line = list.lines().find(|line| line.starts_with(' ')).expect("a continued row");
        assert_eq!(line.chars().take_while(|c| *c == ' ').count(), KEYS_WIDTH, "{line:?}");
    }

    #[test]
    fn a_prefix_with_no_key_takes_its_whole_sequence_out() {
        let keys = keymap("[keys.new]\nprefix = \"\"\n");
        let keep = "Commands\n{mark.read}  Read";
        let rows = "Commands\n{new.reply}  Reply\n{new.forward}  Forward\n{mark.read}  Read";
        assert_eq!(bound(rows, &keys), bound(keep, &Keymap::default()));
    }

    #[test]
    fn every_reference_in_the_key_list_names_a_command() {
        let list = shortcuts(&Keymap::default());
        assert!(!list.contains('{'), "an unfilled reference is left: {list}");
    }
}
