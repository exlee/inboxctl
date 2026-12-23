# Configuration

Everything inboxctl is told lives in one TOML file:

```
$XDG_CONFIG_HOME/inboxctl/config.toml      # ~/.config/inboxctl/config.toml
```

`c c` (or `Cmd-,`) opens it over the message pane; the editor validates
the TOML and applies it on `Cmd-S`, and `Esc` closes it; `editor` under `[general]` hands it to your own
editor instead (see [Editor](editor.md)).

## How the file is read

The binary carries the same file with every option documented. On startup
the two are merged and the result is written back over yours, so the file
on your disk holds every option this release knows, each under the prose
that explains it. Your values, the order you put them in and the notes you
wrote stay where they are.

Three kinds of comment live in the file:

```toml
##: The colors the windows are drawn in.
#: theme = "inboxctl"
# tried dark, too flat for me
theme = "violet"
```

`##:` is inboxctl's prose and `#:` is inboxctl's TOML, either the value
this release ships or an example of an option that has no value until you
give it one. Both are rewritten on every startup, so anything you write on
them is lost. A plain `#` line is yours and is never rewritten. Where you
have overridden a default, the shipped value is recorded on the `#:` line
above yours, so deleting your line puts it back.

Your file overrides the defaults key by key: tables merge, anything else
replaces. Arrays are not tables, so `families = ["Iosevka"]` replaces the
whole list instead of adding to it, and writing any `[[accounts]]` block
makes your set of accounts the complete one.

A key inboxctl does not know is kept as you wrote it. A value of the wrong
type stops the startup, naming the line, instead of your file being
rewritten around it.

Written for you on every startup, overwriting older copies:

| path                                       | what it is                             |
| ------------------------------------------ | -------------------------------------- |
| `~/.config/inboxctl.default.toml`          | the embedded defaults, to copy from    |
| `~/.config/inboxctl/editor/`               | Kakoune highlighters for the rule files |
| `~/.config/inboxctl/themes/*.default.toml` | the built-in theme definitions          |

None of them is read back.

## Backups

The files you write by hand — the rules, the display rules, the address lists
and this one — are copied to `~/.config/inboxctl/backups/<file>/` whenever
inboxctl opens one for editing, closes an editor over one, or applies one.

Each file keeps eight copies, named for how far back they reach: `1m`, `5m`,
`15m`, `1h`, `3h`, `8h`, `24h` and `48h`. A copy that has stood for longer than
its name says is replaced by the one below it, so `48h` holds roughly the file
of two days ago and `1m` the file before the last edit. Nothing reads them back
for you: they are plain files, to be copied over the original by hand.

## `[general]`

| key                 | type    | default | |
| ------------------- | ------- | ------- | --- |
| `poll_interval_secs` | integer | `300`   | Longest IMAP IDLE wait before a keepalive sync, and the polling interval for servers without IDLE. |
| `editor`            | string  | unset   | Command line that opens the rules, display-rules and settings files. Unset or blank keeps the built-in editor windows. |
| `verification_codes` | boolean | `true`  | Hand a one-time code an action program reports to the system, so a browser can offer it. |

`verification_codes` covers the codes a display rule's `action` program
reads out of a sign-in message (see [display rules](display-rules.md)).
macOS offers such a code to a browser by reading the notification the app
posts, so inboxctl posts one; the system asks once whether it may. Off, a
code stays on the message where the reader can read it.

`editor` splits on spaces, double quotes group an argument containing
spaces, and `{}` — where present — is where the file path goes instead of
last:

```toml
[general]
editor = "kitty kak"                  # kitty kak <file>
editor = "wezterm start -- hx"
editor = "kitty --hold kak {} -e nop"
```

## `[ui]`

| key                 | type    | default      | |
| ------------------- | ------- | ------------ | --- |
| `theme`             | string  | `"inboxctl"` | Colors the windows are drawn in. |
| `block_images`      | boolean | `true`       | Hold back remote images, stylesheets fonts and media in HTML mail until the per-message button is pressed. Images the message carries itself always show. |
| `block_1px`         | boolean | `true`       | Drop the source off images an HTML message sizes one pixel square. |
| `scroll_step_lines` | integer | `3`          | Lines the message pane scrolls per `Alt-J` / `Alt-K`. |
| `compose_mail`      | string  | `"pane"`     | Where a new message, a reply and a forward are written. |
| `confirm_send`      | boolean | `true`       | Ask before a message is sent. |
| `confirm_discard`   | boolean | `true`       | Ask whether to save or discard a message being closed. |
| `clock_format`      | string  | `"%Y-%m-%d %H:%M"` | The clock in the Folders title bar. |
| `separators`        | array of paths | `[]`  | Folders a blank line is drawn above. |
| `layout`            | string  | unset        | How the panes are arranged. |

`theme` takes `inboxctl` (dark surfaces carried toward the app icon's
purple, and accented in it), `dark`, `purple` (the icon's purple as the
field every pane is drawn on, its white as the ink and the selection), or
`violet` (a slate ground with violet chrome: the title bars, the selected
row and the mark carry the hue, and the message rows are written in a
neutral gray). A name matching a file at `~/.config/inboxctl/themes/<name>.toml` takes that
file instead; the built-in definitions sit next to it as
`<name>.default.toml`, so a theme of your own starts as a copy of one.

### `layout`

The window holds four panes, `folders`, `tags`, `message_list` and
`message`, and `layout` is an expression saying how they are stacked.
`|` puts what is on either side of it in columns, `/` puts them in rows,
and parentheses group. `/` separates the outermost pieces, so `a / b | c`
is two rows with the second one split into two columns; parentheses are
what turns that around.

```toml
[ui]
# The arrangement the window opens in: the sidebar down the left, the
# message list over the message.
layout = "( folders / tags ) | ( message_list / message )"

# Three columns: the sidebar, the list, the message.
layout = "( folders / tags ) | message_list | message"

# The list across the top, everything else under it.
layout = "message_list / ( folders | tags | message )"
```

A pane the expression leaves out is not drawn; a pane it names twice is
refused, and the settings editor says which one. Leaving the key out, or
emptying it, is the first arrangement above.

Some views open over a pane instead of beside it: the editors of
configuration files (`config_editor`, `message_rule_editor`,
`display_rule_editor`, `address_list_editor`), a message's source (`message_source`), a message
being written (`new_message`) and a message's links (`links`). `?` says
which pane one of them takes:

```toml
# The settings, rules and display-rules editors open over the message
# list; everything else opens over the message.
layout = "( folders / tags ) | ( message_list ? config / message ? dynamic )"

# The links, the editors and the composer replace the sidebar column
# whole, leaving the list and the message where they are.
layout = "message_list | message | ( folders | tags ) ? dynamic"
```

`config` stands for the configuration editors together and `dynamic` for every
view in the list. A clause naming a view by itself takes it from one naming
the group it belongs to, and where a pane names several the last one open
wins. A view no clause names at all opens over `message`.

A clause written on a parenthesized group replaces the whole group: its
panes are not drawn while the view is open, and it takes the room they had
between them.

Folders and Tags default to 240 logical points wide, including the splitter
gap. Stacking them shares that width; placing them side by side gives each
its own width. Mail panes share the remaining space. Small windows shrink
the sidebar widths to leave at least half the split for mail. Row heights
remain proportional.

Dragging a boundary overrides its default and is remembered in `layout.toml`.
Changing the layout preserves a dragged split when its position, axes and
panes match; rearranged splits use their defaults. A
file written by a version that chose between two arrangements with `o 2`
and `o 3` keeps the one it was left on until `layout` says otherwise.

`clock_format` is a `strftime` format — `%Y-%m-%d` date, `%H:%M` 24-hour
time, `%a` weekday, `%I:%M %p` 12-hour time — and what it writes sits at the
right end of the Folders title bar, in the local time zone. The window
repaints on its own every minute while a clock is set; an empty format
leaves the title bar without one and stops the repaints. A format the
system cannot read draws nothing, and says so in the debug log.

`separators` names folder paths the way the folder tree spells them
(`Archive`, `Work/Clients`); a blank line is drawn above each. A path names
a folder, so one entry reaches that folder in every account holding one,
and the folders rules file mail into, which belong to no account. The line
travels with the folder wherever the tree's own order puts it, and nothing
rests on it — the arrow keys step across.

`compose_mail` takes `pane` — the message is written in the message pane of
the main window, in place of the message being read, one at a time, and
asking for another while one is open leaves the one already there — or
`window`, which gives each message a window of its own, several of which
can be open at once.

`confirm_send` off sends the message the moment Send is pressed, with no
question first. `confirm_discard` off closes a composer with text in it
without asking whether to save the draft: the message is discarded. Both
are on unless the file says otherwise.

Mail whose images are safe to load anyway is named by a display rule
rather than by turning `block_images` off for everything —
`from:@github.com -> safe`, see [Display rules](display-rules.md).

`block_1px` is the part of the blocking no button releases. An `<img>` tag
that sizes itself one pixel square in both directions carries no picture.
Such a tag loses its `src` and `srcset` before the page reaches the
renderer, whatever `block_images` says, whether or not the reader pressed
the images button, and for mail a `safe` display rule speaks for.
Everything else about the tag, and about the document around it, is passed
through as written.

A tag has to settle both dimensions to be read as a pixel. `width` and
`height` attributes are read first, then an inline `style`; a size given as
a percentage, as `auto`, or not at all leaves the tag a picture.

### Message-list columns

```toml
[ui]
message_list_format = [["unread", "flag"], "date", "from", "subject"]
message_list_date_format = "%Y-%m-%d %H:%M"
```

A nested array groups fields without padding between them. `[]` hides every
field. Available fields are `unread`, `flag`, `date`, `from`, `subject`, `folder`
(the server folder), `attachment` (a paperclip when an attachment exists), and
`db_id` (the id the local store keeps the message under).
Each field may appear once.

A name written `:something` is a custom column: the list draws nothing
there itself, and a display rule's `column` action says what each row
holds (see [Display rules](display-rules.md)). It is as wide as the widest
text in it, and a column no rule fills in the current view takes no width
at all. Capitals do not matter, and each column may appear once:

```toml
message_list_format = [["unread", "flag"], "date", "from", "subject", ":github"]
```

`"|"` puts the remaining columns against the pane's right edge. Prefix a
name with `-` to align its text to its column's right edge:

```toml
message_list_format = [["unread", "flag"], "-from", "subject", "|", "attachment", "folder", "-date"]
message_list_date_format = "%d %b %H:%M"
```

The subject uses the remaining width and supports horizontal scrolling.
Date and sender widths can still be dragged. Dates use local time and
`strftime` syntax; an empty date format leaves the date text blank. Older
config files receive the defaults on load.

## `[ui.font]`

| key        | type             | default                                        | |
| ---------- | ---------------- | ---------------------------------------------- | --- |
| `families` | array of strings | `["JetBrains Mono", "JetBrainsMono Nerd Font"]` | Preference order; the first one installed wins. |
| `size`     | number           | `13.0`                                          | Point size. |

The platform's default monospace font is the implicit last resort.


## `[keyboard]`

| key     | type   | default   | |
| ------- | ------ | --------- | --- |
| `altgr` | string | `"right"` | Which Option key composes characters rather than acting as the Alt modifier. |

One of `"none"`, `"left"`, `"right"`, `"both"`. On a Polish layout AltGr-Z
types `ż`; the same physical press read as Alt would be the Alt-Z chord
instead. `"none"` gives both Option keys to the chords, `"both"` gives
neither.

ASCII punctuation a layout puts under Option types from either Option key,
whatever this is set to: German Option-L is `@`, Option-5 is `[`.

## `[keys]`

The keys the main window's commands answer to, one key per command. `""`
leaves a command without one.

```toml
[keys]
next_message = "j"
undo = "u"
redo = "U"

[keys.mark]
prefix = "m"
mark_all_prefix = "M"
read = "r"
```

A key is one character or a named key: `Space`, `Esc`, `Enter`, `Tab`,
`Backspace`, `Delete`, `Home`, `End`, `PageUp`, `PageDown`, `Up`, `Down`,
`Left`, `Right`. Modifiers come before it: `Ctrl-`, `Alt-`, `Cmd-`,
`Shift-`, and `Accel-`, which is Command on macOS and Control elsewhere.

- A capital letter alone is Shift with it: `"J"` is Shift-J.
- In a chord, Shift is written out: `"Ctrl-Shift-J"`. `"Ctrl-J"` is
  Control and J.
- Punctuation is bound as the character, on whichever key the layout
  puts it: `"?"` is Shift-/ on a US keyboard and Shift-ß on a German one.

A two-key sequence has a table of its own. Its `prefix` is the first key
and the other entries are the second: `[keys.mark]` with `prefix = "m"`
and `read = "r"` makes `m r` mark a message read. `mark_all_prefix` starts
the same actions for every message shown. `[keys.developer]` is reached
through `options.developer`, so it is a three-key sequence.

Fixed whatever `[keys]` says: Page Down and Page Up page the list,
Accel-Z undoes, Accel-Shift-Z redoes, and the digits after `mark.flag` and `actions.prefix` pick
a color and a button.

The bar along the foot of the message list, the key list (`? k`) and the
menu bar all name the keys set here. A key that cannot be read, or that
two commands in one table share, is reported on its line; the first
command in the shipped order keeps it.

## `[flags]`

The nine numbered flags, keyed by their digit. `m f` flags a message and a
digit pressed straight after gives it one of these; `flag:4` or `flag:` and
the name finds them again.

| key     | type   | default   | |
| ------- | ------ | --------- | --- |
| `name`  | string | the digit | What `flag:` matches. The digit works whatever this says. |
| `color` | string | see below | A palette name or `#rrggbb`, drawn on the flag in the list. |

```toml
[flags]
2 = { name = "urgent", color = "red" }
```

A digit left out keeps its default. Flags 1 to 6 travel to other mail
clients as the keywords Apple Mail and Thunderbird read, so a message keeps
its color there; 7, 8 and 9 have no color in either and show as a plain
flag, keeping their number only between inboxctl instances. A plain flag —
`m f` with no digit — is red in Apple Mail, which is why red is not one of
the nine.

## `[[accounts]]`

One block per account.

| key               | type             | default    | |
| ----------------- | ---------------- | ---------- | --- |
| `name`            | string           | required   | What the account is called, and how everything refers to it: the folder tree's heading, the store's rows, `account:` in a query. |
| `email_address`   | string           | required   | |
| `enabled`         | boolean          | `true`     | `false` leaves the account configured but unsynchronized. |
| `aliases`         | array of strings | `[]`       | Further addresses this account may send as. |
| `ignored_folders` | array of globs   | `[]`       | Folders neither synchronized nor listed. Still move targets, and mail that ends up in one is filed, tagged and counted by no rule. |
| `sync_after`      | date             | unset      | Download IMAP and JMAP mail received on or after the date, e.g. `sync_after = 2025-01-01`. Omit for all mail. Previously downloaded mail stays on the device. |
| `copy_to_sent`    | boolean          | `true`     | Puts a copy of each message sent from the account into its Sent folder: the one the server flags `\Sent`, or the one named like it. `false` for a server that files sent mail itself, as Gmail does. IMAP accounts only. |
| `incoming`        | table            | required   | |
| `outgoing`        | table            | required   | |
| `identities`      | array of tables  | `[]`       | |
| `use_identity`    | string           | `"reply-or-default"` | Which identity a composer opens on. See below. |
| `ui`              | table            | `{}`       | How the account's folders are presented. |

Folder globs are matched case-insensitively against the full IMAP path:
`*` matches any sequence including `/`, `?` matches one character. A
pattern in both `ignored_folders` and `ui.hidden_folders` stays ignored.

The folder pane says the same two things about one folder at a time: `F h`
hides the selected folder and `F i` takes it out of synchronization, and
`F .` draws the hidden folders so one can be put back. Those choices name
whole paths, are kept per account beside the pane's folds and order, and are
read on top of what this file declares, so a reloaded or hand-edited config
keeps them.

```toml
[[accounts]]
name = "Personal"
email_address = "jane@example.com"
aliases = ["jane+lists@example.com"]
ignored_folders = ["Spam", "Archive/Old*"]

[accounts.ui]
hidden_folders = ["[Gmail]/All Mail"]
```

### `[accounts.ui]`

| key              | type           | default | |
| ---------------- | -------------- | ------- | --- |
| `hidden_folders` | array of globs | `[]`    | Folders synchronized like any other — searchable, present in account-wide views — but kept off the folder list. The rules file stays out of them: mail sitting in one is filed, tagged and counted by no rule. |

A file written by a version that numbered its accounts still opens: `id` is
dropped, `display_name` becomes `name`, `hidden_folders` moves under
`[accounts.ui]`, and `separators` moves up to `[ui]`, all on load. The store follows — its rows are rekeyed from
the numbers to the names that file gave them, so nothing is refetched.

### `[accounts.incoming]` and `[accounts.outgoing]`

| key        | type    | |
| ---------- | ------- | --- |
| `protocol` | string  | `"imap"`, `"jmap"` or `"pop3"` incoming; `"smtp"` outgoing. |
| `host`     | string  | |
| `port`     | integer | |
| `security` | string  | `"tls"`, `"start_tls"` or `"none"`. |
| `username` | string  | |
| `auth`     | see below | |

`auth` is a stored password, a command, or an OAuth registration:

```toml
auth = "password"
auth = { password_command = "pass show mail/example" }
auth = { oauth2 = { client_id = "<id>.apps.googleusercontent.com" } }
```

What the command prints — trimmed — is the password. It runs once: the
result is kept in `$XDG_CACHE_HOME/inboxctl/credentials`, encrypted with
the identifier in `$XDG_CACHE_HOME/inboxctl/installation-id`, and the
command runs again only once either file is deleted.

Connection options are checked when the file loads. A combination that
cannot connect is refused where you can see it: POP3, which is not
implemented; IMAP over anything but TLS; an OAuth block with no client id.
A disabled account is left alone. `inboxctl-cli check` prints what each
account's options amount to, and `inboxctl-cli check --connect` dials them.

### OAuth 2.0

Gmail no longer takes a password over IMAP for most accounts, and Outlook
has stopped taking one at all. Both take an OAuth access token instead,
and so does Yahoo. inboxctl gets one the standard way: a browser login
once, a refresh token from then on.

```toml
[accounts.incoming]
protocol = "imap"
host = "imap.gmail.com"
port = 993
security = "tls"
username = "jane@gmail.com"
auth = { oauth2 = { client_id = "<id>.apps.googleusercontent.com", client_secret = "<secret>" } }

[accounts.outgoing]
protocol = "smtp"
host = "smtp.gmail.com"
port = 587
security = "start_tls"
username = "jane@gmail.com"
auth = { oauth2 = { client_id = "<id>.apps.googleusercontent.com", client_secret = "<secret>" } }
```

Then, once:

```
inboxctl-cli oauth login Personal
```

It prints a URL. Open it, approve the account, and the browser arrives at
a loopback page that says it is done: the login runs a listener on
`127.0.0.1` for exactly that one request. What comes back is a refresh
token, stored in the same encrypted credential cache the password commands
use. Every connection after that trades it for an access token by itself; access
tokens are held in memory for their stated lifetime and never written down.

`inboxctl-cli oauth status` says which accounts have signed in.
`inboxctl-cli oauth logout <account>` forgets the stored token here;
revoking the grant itself is done in the provider's own account settings.

Both halves of an account share one login when they share a provider and a
username, which is the usual case: signing in for `imap.gmail.com` signs in
for `smtp.gmail.com` too.

| key                     | | 
| ----------------------- | --- |
| `client_id`             | The application registration. Required. |
| `client_secret`         | Where the provider issues one. Google desktop clients do; the flow uses PKCE either way. |
| `client_secret_command` | The secret from a command instead, for a file you would rather not put it in. |
| `provider`              | `google`, `microsoft`, `yahoo` or `fastmail`. Read from the host when left out. |
| `tenant`                | The Microsoft directory. `common` unless the organization has its own. |
| `auth_url`, `token_url`, `scopes` | A provider inboxctl has never heard of. Give all three. |
| `refresh_token_command` | A refresh token obtained elsewhere. Nothing is stored or looked up in the credential cache, and `oauth login` has nothing to do. |
| `access_token_command`  | A ready access token, renewed by whatever prints it. Never cached, since a cached one would outlive a token you replaced. |

The client registration is yours to create, once, in the provider's
developer console. For Google that is APIs & Services, then Credentials, as
an OAuth client of type **Desktop app**; for Microsoft, App registrations,
as a public client with a loopback redirect. The login binds a port on
`127.0.0.1` and asks for `http://127.0.0.1:<port>/`, so register the
loopback redirect the provider offers; both Google and Microsoft accept any
port on it. inboxctl ships no client id of its own.

Providers issue a refresh token only when the login asks for one in their
own terms: Google wants a Desktop app client, Microsoft the
`offline_access` scope. Both are what the presets ask for. If the login
reports that none was issued, the registration is the thing to look at.

### JMAP

JMAP is worth preferring where the provider offers it: changes come back
account-wide in one call and the server pushes new-mail events, so mail
appears as it arrives instead of on the next folder poll. With an empty
`username` the secret goes out as a Bearer API token; otherwise username
and secret are tried as HTTP Basic first, falling back to Bearer. Fastmail
accepts Bearer API tokens only — an IMAP app password will not do — so
create one under Settings → Privacy & Security → Integrations and leave
`username` empty.

A JMAP server that speaks OAuth takes the same `oauth2` block as IMAP does;
the access token goes out as the Bearer token, and Basic is never tried.

```toml
[accounts.incoming]
protocol = "jmap"
host = "api.fastmail.com"
port = 443
security = "tls"
username = ""
auth = { password_command = "pass show mail/fastmail-api-token" }

[accounts.outgoing]
protocol = "smtp"
host = "smtp.example.com"
port = 587
security = "start_tls"
username = "jane@example.com"
auth = { password_command = "pass show mail/example" }
```

### `[[accounts.identities]]`

An identity is an address the account sends as together with what sending
as it settles.

| key                  | type   | default  | |
| -------------------- | ------ | -------- | --- |
| `name`               | string | required | How the identity is referred to — `work`, `list mail`. |
| `from`               | string | required | `"Jane Doe <jane@example.com>"`, or a bare address. |
| `signature`          | string | unset    | Placed below the `-- ` delimiter. |
| `signature_no_separator` | bool | `false` | Leaves the `-- ` delimiter out. The signature follows the body after a blank line. |
| `reply_all_include_self` | bool | `false` | A reply-all puts this identity's `from` on Cc, so the answer reaches its own mailbox too. Skipped when the To line already names it. |
| `inherit`            | string or array of strings | `[]` | Identities this one takes what it leaves out from. |
| `reply_line`         | string | `"On {date}, {sender} wrote:"` | The line a reply opens its quote with. |
| `signature_position` | string | `"after-quoted"` | `"after-quoted"` signs under the quoted original, `"before-quoted"` above it. |
| `reply_position`     | string | `"before"` | Where a reply is written: `"before"` the quoted original or `"after"` it. |
| `prefer_compose`     | string | `"none"` | `"html"` or `"text"` switches the composer's format when the identity is chosen; `"none"` keeps the one the last message was written in. |
| `options`            | table  | `{}`     | |

The keys and their values are also read spelled with dashes:
`reply-line`, `"before_quoted"`.

`[accounts.identities.options]`:

| key            | type             | |
| -------------- | ---------------- | --- |
| `reply_to`     | string           | Where answers go, when that is not the From address. |
| `bcc`          | array of strings | Blind copies every message from this identity carries. |
| `organization` | string           | The `Organization` header. |

The composer's From field completes against every enabled account's
identities (see [Basics](basics.md)).

```toml
[[accounts.identities]]
name = "work"
from = "Jane Doe <jane@example.com>"
signature = """
Jane Doe
Acme Corp"""

[accounts.identities.options]
reply_to = "team@example.com"
bcc = ["archive@example.com"]
organization = "Acme Corp"

[[accounts.identities]]
name = "lists"
from = "jane+lists@example.com"
```

#### Which identity a composer opens on

`use_identity` on the account decides.

| value                | a reply opens on | a new message opens on |
| -------------------- | ---------------- | ---------------------- |
| `"last"`             | the identity last chosen or sent as | the same |
| `"reply-or-last"`    | the identity the answered message was addressed to, To before Cc | the identity last chosen or sent as |
| `"reply-or-default"` | the identity the answered message was addressed to | the first identity listed |

A reply is written from the account its message was synchronized into; a
new message from the first enabled account with an identity. Where the
rule finds nothing — no identity was addressed, nothing was sent yet — the
first identity stands in. An identity counts as chosen the moment From is
switched to it, whether the message is then sent or discarded. Which
identity each account last used is kept in `compose-layout.toml`, beside
the composer's split.

#### Inheritance

`inherit` names identities to take missing keys from. A name is looked for
in the same account first and in the others after. Where two parents
disagree, the one listed first wins; the identity's own keys win over
both, and `options` are filled key by key. A parent's own `inherit` is
followed. An identity that is only inherited from may leave `from` out: it
is a template and is not offered in the From field. A name nothing answers
to, or a chain that comes back to itself, is refused as the file loads.

```toml
[[accounts.identities]]
name = "acme"
signature = "Jane Doe\nAcme Corp"
signature_position = "before-quoted"
prefer_compose = "html"

[accounts.identities.options]
organization = "Acme Corp"

[[accounts.identities]]
name = "work"
inherit = "acme"
from = "Jane Doe <jane@acme.example>"

[[accounts.identities]]
name = "sales"
inherit = ["work"]
from = "Acme Sales <sales@acme.example>"
reply_line = "{name} wrote on {date:%A, %d %B}:"
```

#### Reply lines

`reply_line` is text with fields in braces. A forward keeps its own line.

| field               | |
| ------------------- | --- |
| `{sender}`          | `Anna Roth <anna@example.test>`, or the bare address. |
| `{name}`            | The sender's name, or the address when there is none. |
| `{address}`         | The sender's address. |
| `{subject}`         | The answered message's subject. |
| `{date}`            | When it was sent, as `%Y-%m-%d %H:%M` local time. |
| `{date:<strftime>}` | The same in a `strftime` format of your own. |

`{{` and `}}` write a brace. An unknown field or a bad date format is
refused as the file loads. The line is written as the reply opens, with
the identity it opens on; choosing another identity afterwards changes
the signature and headers, not the line already written.

With `signature_position = "before-quoted"` the signature goes between
what you write and the quote, and moves under the quote when you switch
to an identity that signs there.

With `reply_position = "after"` a reply opens with the attribution and
the quote at the top, and the cursor on a line under the quote, a blank
line apart from it. A forward is written above what it forwards either
way. Like the reply line, the position is settled as the reply opens.

## The other files

`config.toml` has two neighbours under the same directory, in languages of
their own: `rules`, which classifies mail as it arrives (see
[Message rules](message-rules.md)), and `display-rules`, which restyles
the rows on screen (see [Display rules](display-rules.md)).
