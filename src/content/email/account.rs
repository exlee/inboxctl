//! An account as `config.toml` describes it: its folders' roles and the identities it sends as.

use super::*;

/// A configured mail account.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Account {
    /// What the account is called, and how everything else refers to it:
    /// the folder tree's heading, the store's rows, the keys a folder is
    /// selected by. It is the reader's own word for the account, so
    /// renaming one renames it everywhere at once.
    pub name: String,
    pub email_address: EmailAddress,
    pub incoming: ServerConfig,
    pub outgoing: ServerConfig,
    #[serde(default)]
    pub identities: Vec<Identity>,
    /// Which identity a composer opens on. See [`UseIdentity`].
    #[serde(default, alias = "use-identity")]
    pub use_identity: UseIdentity,
    /// Additional addresses this account may send as.
    #[serde(default)]
    pub aliases: Vec<EmailAddress>,
    /// Case-insensitive IMAP folder globs that should neither be synchronized
    /// nor shown. `*` matches any sequence and `?` matches one character.
    #[serde(default)]
    pub ignored_folders: Vec<String>,
    /// Earliest delivery date to download over IMAP or JMAP, inclusive.
    #[serde(default, alias = "sync-after", deserialize_with = "sync_date")]
    pub sync_after: Option<chrono::NaiveDate>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Whether a downloaded message stays in the POP3 mailbox. Leaving it
    /// there is the default, so a mailbox another reader also collects from
    /// is never emptied by inboxctl without being asked. Ignored by IMAP and
    /// JMAP accounts, which never remove anything to read it.
    #[serde(default = "default_true")]
    pub leave_on_server: bool,
    /// Whether a message sent from this account is also put into its Sent
    /// folder. SMTP delivers and keeps nothing, so without the copy the
    /// message exists only in the recipients' mailboxes. Off for a server
    /// that files sent mail itself, as Gmail does. Only an IMAP account
    /// has a folder to copy into.
    #[serde(default = "default_true")]
    pub copy_to_sent: bool,
    /// How this account's folders are presented, as opposed to which of
    /// them are fetched.
    #[serde(default)]
    pub ui: AccountUi,
    /// Whole folder paths the reader hid from the folder pane. The window
    /// keeps them beside the pane's fold and order state, away from the
    /// config file. See [`Account::take_folder_choices`].
    #[serde(skip)]
    pub chosen_hidden_folders: Vec<String>,
    /// Whole folder paths the reader took out of synchronization from the
    /// folder pane, kept in the same place.
    #[serde(skip)]
    pub chosen_ignored_folders: Vec<String>,
}

/// The presentation of one account's folder list: which folders it leaves
/// out. Where the list is broken up is `ui.separators`, which names folder
/// paths and reaches every account holding one.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct AccountUi {
    /// Case-insensitive IMAP folder globs that are synchronized like any
    /// other folder — their messages show up in searches and in every
    /// account-wide view — but which are left out of the folder list.
    /// Patterns that also match [`Account::ignored_folders`] stay ignored.
    #[serde(default)]
    pub hidden_folders: Vec<String>,
}

fn sync_date<'de, D: serde::Deserializer<'de>>(input: D) -> Result<Option<chrono::NaiveDate>, D::Error> {
    let date = toml::value::Date::deserialize(input)?;
    chrono::NaiveDate::from_ymd_opt(date.year.into(), date.month.into(), date.day.into())
        .map(Some)
        .ok_or_else(|| serde::de::Error::custom("Enter a valid date for sync_after."))
}

pub(crate) fn default_true() -> bool {
    true
}

/// How synchronization treats a folder discovered on the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FolderRole {
    /// Synchronized and shown in the folder list.
    Listed,
    /// Synchronized, but kept out of the folder list.
    Hidden,
    /// Not synchronized and not listed; still a move target.
    Ignored,
}

impl Account {
    /// The identity this account sends `address` as, matched
    /// case-insensitively the way mail addresses compare.
    pub fn identity_for(&self, address: &str) -> Option<&Identity> {
        self.identities
            .iter()
            .find(|identity| identity.from.address.0.eq_ignore_ascii_case(address.trim()))
    }

    /// True where this account is the one a message from `address` goes
    /// out through: one of its identities, the account's own address, or
    /// an alias declared on it.
    pub fn sends_as(&self, address: &str) -> bool {
        let address = address.trim();
        self.identity_for(address).is_some()
            || self.email_address.0.eq_ignore_ascii_case(address)
            || self.aliases.iter().any(|alias| alias.0.eq_ignore_ascii_case(address))
    }

    /// The identity a composer opens on. `answered` is every address the
    /// message being answered was sent to, To before Cc, and `None` for a
    /// message written from nothing; `last` is the name of the identity
    /// this account last chose in a composer or sent as. An identity that no longer exists is no
    /// answer, and the first identity stands in wherever the policy finds
    /// none.
    pub fn opening_identity(&self, answered: Option<&[String]>, last: Option<&str>) -> Option<&Identity> {
        let addressed = || answered.and_then(|addresses| addresses.iter().find_map(|address| self.identity_for(address)));
        let last = || last.and_then(|name| self.identities.iter().find(|identity| identity.name == name));
        let first = || self.identities.first();
        match self.use_identity {
            UseIdentity::Last => last().or_else(first),
            UseIdentity::ReplyOrLast => addressed().or_else(last).or_else(first),
            UseIdentity::ReplyOrDefault => addressed().or_else(first),
        }
    }

    /// What is wrong with this account's connection options or its
    /// identities, named the way the file names them.
    pub fn validate(&self) -> Result<(), String> {
        self.incoming
            .validate(crate::content::email::ServerRole::Incoming)
            .and_then(|()| self.outgoing.validate(crate::content::email::ServerRole::Outgoing))
            .and_then(|()| {
                self.identities.iter().try_for_each(|identity| {
                    identity
                        .validate()
                        .map_err(|error| format!("identities.{}: {error}", identity.name))
                })
            })
            .map_err(|error| format!("accounts.{}: {error}", self.name))
    }

    /// Takes on the folders the reader hid or ignored from the folder
    /// pane. They add to what the config file declares: the file names
    /// globs, these name whole paths, and both reach synchronization
    /// through [`Account::folder_role`], so neither sync path carries a
    /// rule of its own.
    pub fn take_folder_choices(&mut self, hidden: &[String], ignored: &[String]) {
        self.chosen_hidden_folders = hidden.to_vec();
        self.chosen_ignored_folders = ignored.to_vec();
    }

    /// The role of a discovered folder. `ignored_folders` wins over
    /// `ui.hidden_folders`: a folder nobody syncs cannot be a hidden one.
    /// What the folder pane was told is read the same way, by whole path.
    pub fn folder_role(&self, folder: &str) -> FolderRole {
        if matches_any(&self.ignored_folders, folder)
            || names_folder(&self.chosen_ignored_folders, folder)
        {
            FolderRole::Ignored
        } else if matches_any(&self.ui.hidden_folders, folder)
            || names_folder(&self.chosen_hidden_folders, folder)
        {
            FolderRole::Hidden
        } else {
            FolderRole::Listed
        }
    }
}

pub(crate) fn names_folder(paths: &[String], folder: &str) -> bool {
    paths.iter().any(|path| path.eq_ignore_ascii_case(folder))
}

pub(crate) fn matches_any(patterns: &[String], folder: &str) -> bool {
    patterns.iter().any(|pattern| crate::sync::folder_matches_glob(pattern, folder))
}

/// A sending persona: ties a From address to a signature and per-identity
/// options. The name is how the identity is referred to — in the config
/// file that declares it and in the composer's From suggestions — so it is
/// something the reader chose ("work", "list mail"), not a number.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Identity {
    pub name: String,
    pub from: Mailbox,
    /// Signature text, appended to the body below the `-- ` delimiter.
    pub signature: Option<String>,
    /// Leaves the `-- ` delimiter out: the signature follows the body
    /// after a blank line.
    #[serde(default, alias = "signature-no-separator")]
    pub signature_no_separator: bool,
    /// Copies this identity on a reply-all: its From address goes on Cc.
    #[serde(default, alias = "reply-all-include-self")]
    pub reply_all_include_self: bool,
    #[serde(default)]
    pub options: IdentityOptions,
    /// The line a reply opens its quote with, as a [`crate::content::reply_line`]
    /// format. `None` keeps the built-in one.
    #[serde(default, alias = "reply-line")]
    pub reply_line: Option<String>,
    /// Whether the signature goes above the quoted original or under it.
    #[serde(default, alias = "signature-position")]
    pub signature_position: SignaturePosition,
    /// Whether a reply is written above the quoted original or under it.
    #[serde(default, alias = "reply-position")]
    pub reply_position: ReplyPosition,
    /// What a Markdown body goes out as once this identity is in force.
    #[serde(default, alias = "prefer-compose")]
    pub prefer_compose: PreferCompose,
}

impl Identity {
    /// What is wrong with the identity's own settings.
    pub fn validate(&self) -> Result<(), String> {
        match &self.reply_line {
            Some(line) => crate::content::reply_line::check(line).map_err(|error| format!("reply_line: {error}")),
            None => Ok(()),
        }
    }
}

/// Which identity a composer opens on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum UseIdentity {
    /// The one last chosen in a composer, or sent a message as.
    Last,
    /// On a reply, the one the answered message was addressed to; the last
    /// one otherwise.
    #[serde(alias = "reply_or_last")]
    ReplyOrLast,
    /// On a reply, the one the answered message was addressed to; the
    /// account's first identity otherwise.
    #[default]
    #[serde(alias = "reply_or_default")]
    ReplyOrDefault,
}

/// Where an identity's signature sits in a reply or a forward. A message
/// with no quote has one place for it either way: the end.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SignaturePosition {
    /// Between what is written and the quote, where top-posting puts it.
    #[serde(alias = "before_quoted")]
    BeforeQuoted,
    /// At the very end, under the quote.
    #[default]
    #[serde(alias = "after_quoted")]
    AfterQuoted,
}

/// Where a reply's cursor opens: above the quote (top-posting) or under it
/// (bottom-posting).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ReplyPosition {
    #[default]
    Before,
    After,
}

/// The body format an identity switches the composer to.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PreferCompose {
    /// Leaves the format the last composer was left at.
    #[default]
    None,
    Html,
    Text,
}

/// What sending as an identity settles besides the From address. Each one
/// is a header the composer fills in when the identity is chosen, so the
/// writer sees what will go out and can still edit it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct IdentityOptions {
    /// Where answers should go when that is not the From address.
    #[serde(default)]
    pub reply_to: Option<Mailbox>,
    /// Addresses every message from this identity is blind-copied to — an
    /// archive, or the other half of a shared mailbox.
    #[serde(default)]
    pub bcc: Vec<Mailbox>,
    /// The `Organization` header, where the identity sends on behalf of one.
    #[serde(default)]
    pub organization: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An account carrying the given extra keys, parsed the way the config
    /// file is.
    fn account(extra: &str) -> Account {
        let server = "protocol = \"imap\"\nhost = \"h\"\nport = 993\n\
             security = \"tls\"\nusername = \"u\"\nauth = \"password\"\n";
        toml::from_str(&format!(
            "name = \"A\"\nemail_address = \"a@example.com\"\n{extra}\n\
             [incoming]\n{server}[outgoing]\n{server}"
        ))
        .expect("account should parse")
    }

    #[test]
    fn a_special_use_attribute_reads_with_or_without_its_backslash() {
        use super::SpecialUse;
        assert_eq!(SpecialUse::parse("\\All"), Some(SpecialUse::All));
        assert_eq!(SpecialUse::parse("Trash"), Some(SpecialUse::Trash));
        assert_eq!(SpecialUse::parse("\\junk"), Some(SpecialUse::Junk));
        assert_eq!(SpecialUse::parse("\\HasChildren"), None);
        assert_eq!(SpecialUse::parse(""), None);
        // What the store keeps is the attribute without its backslash, so
        // a role written out reads back as itself.
        for role in [SpecialUse::All, SpecialUse::Drafts, SpecialUse::Sent] {
            assert_eq!(SpecialUse::parse(role.as_str()), Some(role));
            assert_eq!(SpecialUse::parse(role.attribute()), Some(role));
        }
    }

    #[test]
    fn a_sent_copy_is_made_unless_the_account_says_otherwise() {
        assert!(account("").copy_to_sent);
        assert!(!account("copy_to_sent = false").copy_to_sent);
    }

    #[test]
    fn folders_default_to_listed_and_globs_pick_the_hidden_ones() {
        let account = account(
            "ignored_folders = [\"Spam\"]\n[ui]\nhidden_folders = [\"[Gmail]/*\", \"Spam\"]",
        );
        assert_eq!(account.folder_role("INBOX"), FolderRole::Listed);
        assert_eq!(account.folder_role("[Gmail]/All Mail"), FolderRole::Hidden);
        assert_eq!(account.folder_role("[gmail]/Sent"), FolderRole::Hidden);
        // Ignored wins: an unsynchronized folder cannot be a hidden one.
        assert_eq!(account.folder_role("spam"), FolderRole::Ignored);
    }

    #[test]
    fn what_the_pane_hid_or_ignored_joins_what_the_file_declares() {
        let mut account = account("ignored_folders = [\"Spam\"]");
        account.take_folder_choices(&["Notes".into()], &["Drafts".into()]);
        assert_eq!(account.folder_role("Notes"), FolderRole::Hidden);
        assert_eq!(account.folder_role("Drafts"), FolderRole::Ignored);
        assert_eq!(account.folder_role("Spam"), FolderRole::Ignored);
        assert_eq!(account.folder_role("INBOX"), FolderRole::Listed);
    }

    #[test]
    fn a_pane_choice_names_one_whole_folder_and_no_others() {
        let mut account = account("");
        account.take_folder_choices(&["Work".into()], &[]);
        assert_eq!(account.folder_role("Work/Clients"), FolderRole::Listed);
        assert_eq!(account.folder_role("Workshop"), FolderRole::Listed);
        assert_eq!(account.folder_role("work"), FolderRole::Hidden);
    }

    #[test]
    fn the_pane_choices_leave_when_they_are_replaced() {
        let mut account = account("");
        account.take_folder_choices(&["Notes".into()], &[]);
        account.take_folder_choices(&[], &[]);
        assert_eq!(account.folder_role("Notes"), FolderRole::Listed);
    }

    #[test]
    fn an_identity_is_named_and_carries_a_signature_and_its_options() {
        let account = account(
            "[[identities]]\nname = \"work\"\n\
             from = \"Jane Doe <jane@example.com>\"\n\
             signature = \"Jane Doe\\nAcme Corp\"\n\
             [identities.options]\n\
             reply_to = \"team@example.com\"\n\
             bcc = [\"archive@example.com\"]\n\
             organization = \"Acme Corp\"\n",
        );
        let identity = &account.identities[0];
        assert_eq!(identity.name, "work");
        assert_eq!(identity.from.name.as_deref(), Some("Jane Doe"));
        assert_eq!(identity.from.address.0, "jane@example.com");
        assert_eq!(identity.signature.as_deref(), Some("Jane Doe\nAcme Corp"));
        assert_eq!(
            identity.options.reply_to.as_ref().map(|m| m.address.0.as_str()),
            Some("team@example.com")
        );
        assert_eq!(identity.options.bcc.len(), 1);
        assert_eq!(identity.options.organization.as_deref(), Some("Acme Corp"));
    }

    #[test]
    fn an_identity_needs_only_a_name_and_an_address() {
        let account = account(
            "[[identities]]\nname = \"lists\"\nfrom = \"jane+lists@example.com\"\n",
        );
        let identity = &account.identities[0];
        assert_eq!(identity.from.name, None);
        assert_eq!(identity.signature, None);
        assert_eq!(identity.options, super::IdentityOptions::default());
    }

    #[test]
    fn the_account_finds_the_identity_an_address_sends_as() {
        let account = account(
            "[[identities]]\nname = \"work\"\nfrom = \"jane@example.com\"\n\
             [[identities]]\nname = \"lists\"\nfrom = \"jane+lists@example.com\"\n",
        );
        // Case and the spaces around it are the writing, not the address.
        assert_eq!(account.identity_for(" JANE@Example.com ").unwrap().name, "work");
        assert_eq!(account.identity_for("jane+lists@example.com").unwrap().name, "lists");
        assert!(account.identity_for("someone@elsewhere.test").is_none());
    }

    /// An account with a `work` and a `lists` identity, opening on them
    /// the way `use_identity` says.
    fn two_identities(policy: &str) -> super::Account {
        account(&format!(
            "use_identity = \"{policy}\"\n\
             [[identities]]\nname = \"work\"\nfrom = \"jane@example.com\"\n\
             [[identities]]\nname = \"lists\"\nfrom = \"jane+lists@example.com\"\n"
        ))
    }

    fn opening(account: &super::Account, answered: Option<&[&str]>, last: Option<&str>) -> String {
        let answered: Option<Vec<String>> =
            answered.map(|addresses| addresses.iter().map(|address| address.to_string()).collect());
        account.opening_identity(answered.as_deref(), last).map(|identity| identity.name.clone()).unwrap_or_default()
    }

    #[test]
    fn last_opens_on_the_identity_sent_as_last_and_ignores_who_was_answered() {
        let account = two_identities("last");
        assert_eq!(opening(&account, None, Some("lists")), "lists");
        assert_eq!(opening(&account, Some(&["jane@example.com"]), Some("lists")), "lists");
        // Nothing sent yet, or sent as an identity since removed.
        assert_eq!(opening(&account, None, None), "work");
        assert_eq!(opening(&account, None, Some("gone")), "work");
    }

    #[test]
    fn reply_or_last_answers_as_the_address_written_to() {
        let account = two_identities("reply-or-last");
        let answered: &[&str] = &["bob@example.test", "Jane+Lists@example.com"];
        assert_eq!(opening(&account, Some(answered), Some("work")), "lists");
        assert_eq!(opening(&account, Some(&["bob@example.test"]), Some("lists")), "lists");
        assert_eq!(opening(&account, None, Some("lists")), "lists");
    }

    #[test]
    fn reply_or_default_falls_back_to_the_first_identity() {
        let written = two_identities("reply_or_default");
        assert_eq!(opening(&written, Some(&["jane+lists@example.com"]), Some("work")), "lists");
        assert_eq!(opening(&written, None, Some("lists")), "work");
        // It is what an account that says nothing does.
        let silent = account("[[identities]]\nname = \"work\"\nfrom = \"jane@example.com\"\n\
                              [[identities]]\nname = \"lists\"\nfrom = \"jane+lists@example.com\"\n");
        assert_eq!(opening(&silent, Some(&["jane+lists@example.com"]), None), "lists");
        assert_eq!(opening(&silent, None, Some("lists")), "work");
    }

    #[test]
    fn identity_keys_read_in_either_spelling() {
        use super::{PreferCompose, ReplyPosition, SignaturePosition};
        let account = account(
            "[[identities]]\nname = \"work\"\nfrom = \"jane@example.com\"\n\
             reply_line = \"{name} wrote:\"\nsignature_position = \"before-quoted\"\nprefer_compose = \"text\"\n\
             reply_position = \"after\"\nsignature_no_separator = true\nreply_all_include_self = true\n\
             [[identities]]\nname = \"lists\"\nfrom = \"jane+lists@example.com\"\n\
             reply-line = \"{name}:\"\nsignature-position = \"before_quoted\"\nprefer-compose = \"html\"\n\
             reply-position = \"after\"\nsignature-no-separator = true\nreply-all-include-self = true\n\
             [[identities]]\nname = \"plain\"\nfrom = \"jane+plain@example.com\"\n",
        );
        let [work, lists, plain] = &account.identities[..] else { panic!("three identities") };
        assert_eq!(work.reply_position, ReplyPosition::After);
        assert_eq!(lists.reply_position, ReplyPosition::After);
        assert_eq!(plain.reply_position, ReplyPosition::Before);
        assert!(work.signature_no_separator && lists.signature_no_separator);
        assert!(!plain.signature_no_separator);
        assert!(work.reply_all_include_self && lists.reply_all_include_self);
        assert!(!plain.reply_all_include_self);
        assert_eq!(work.signature_position, SignaturePosition::BeforeQuoted);
        assert_eq!(work.prefer_compose, PreferCompose::Text);
        assert_eq!(lists.reply_line.as_deref(), Some("{name}:"));
        assert_eq!(lists.signature_position, SignaturePosition::BeforeQuoted);
        assert_eq!(lists.prefer_compose, PreferCompose::Html);
    }

    #[test]
    fn a_reply_line_that_cannot_be_written_is_refused_on_the_account() {
        let mut account = account(
            "[[identities]]\nname = \"work\"\nfrom = \"jane@example.com\"\nreply_line = \"{nmae} wrote:\"\n",
        );
        account.outgoing.protocol = super::Protocol::Smtp;
        let error = account.validate().unwrap_err();
        assert!(error.contains("identities.work: reply_line"), "{error}");
    }

    #[test]
    fn a_mailbox_is_written_as_a_header_or_as_its_parts() {
        use super::Mailbox;
        let named = Mailbox::parse("Jane Doe <jane@example.com>");
        assert_eq!(named.name.as_deref(), Some("Jane Doe"));
        assert_eq!(named.address.0, "jane@example.com");
        // A quoted display name, brackets alone, and a bare address.
        assert_eq!(Mailbox::parse("\"Doe, Jane\" <j@x.test>").name.as_deref(), Some("Doe, Jane"));
        assert_eq!(Mailbox::parse("<j@x.test>"), Mailbox::parse("j@x.test"));
        assert_eq!(Mailbox::parse(" j@x.test ").address.0, "j@x.test");

        // The table form says the same thing.
        let account = account(
            "[[identities]]\nname = \"work\"\n\
             from = { name = \"Jane Doe\", address = \"jane@example.com\" }\n",
        );
        assert_eq!(account.identities[0].from, named);
    }

    #[test]
    fn an_account_without_the_key_hides_nothing() {
        assert!(account("").ui.hidden_folders.is_empty());
        assert_eq!(account("").folder_role("[Gmail]/All Mail"), FolderRole::Listed);
    }
}
