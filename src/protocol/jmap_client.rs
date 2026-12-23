//! Minimal JMAP (RFC 8620/8621) client, sized for Fastmail-style servers:
//! session discovery, mailbox listing, email query/changes/get, blob
//! download, keyword updates, and the EventSource push stream.

use std::error::Error;
use std::io::Read;
use std::time::Duration;

use serde_json::{json, Value};

use crate::content::email::{Account, AuthMethod, Credential, MessageFlags, Protocol};
use crate::protocol::net::url_encode;
use crate::protocol::progress::SyncStage;

const CORE: &str = "urn:ietf:params:jmap:core";
const MAIL: &str = "urn:ietf:params:jmap:mail";

/// How many emails one Email/get or Email/query request covers.
pub const GET_CHUNK: usize = 100;
pub const QUERY_CHUNK: usize = 500;

pub struct JmapClient {
    agent: ureq::Agent,
    authorization: String,
    pub api_url: String,
    download_url: String,
    event_source_url: Option<String>,
    /// The JMAP mail account id (a server-side string, unrelated to the
    /// numeric account id in the local configuration).
    pub account: String,
}

#[derive(Debug, Clone)]
pub struct JmapMailbox {
    pub id: String,
    /// Full hierarchy path with `/` separators, like an IMAP folder path.
    pub path: String,
    pub role: Option<String>,
}

#[derive(Debug, Clone)]
pub struct EmailMeta {
    pub received_at: Option<chrono::NaiveDate>,
    pub id: String,
    pub blob_id: String,
    pub size_bytes: u64,
    pub flags: MessageFlags,
    pub mailbox_ids: Vec<String>,
}

#[derive(Debug, Default)]
pub struct EmailChanges {
    pub created: Vec<String>,
    pub updated: Vec<String>,
    pub destroyed: Vec<String>,
    pub new_state: String,
}

/// Discovers the session at `https://<host>/.well-known/jmap` and resolves
/// the primary mail account. With an empty username the secret is sent as a
/// Bearer token (Fastmail API tokens); otherwise HTTP Basic is tried first
/// and, if the server refuses the scheme (Fastmail's JMAP API accepts only
/// Bearer), the same secret is retried as a Bearer token.
pub fn connect(account: &Account) -> Result<JmapClient, Box<dyn Error>> {
    connect_reporting(account, |_| {})
}

/// [`connect`], reporting how far the connection has got. Resolving the
/// credential and discovering the session are separate waits, and a caller
/// that draws the state says which of them is running.
pub fn connect_reporting(
    account: &Account,
    mut on_stage: impl FnMut(SyncStage),
) -> Result<JmapClient, Box<dyn Error>> {
    let server = &account.incoming;
    on_stage(SyncStage::Connecting);
    if server.protocol != Protocol::Jmap {
        return Err(format!("unsupported incoming protocol: {:?}", server.protocol).into());
    }
    // An OAuth account has nothing to try: the access token is a Bearer
    // token and Basic would only be a round trip spent being refused.
    let candidates = match server.credential()? {
        Some(Credential::Token(token)) => vec![format!("Bearer {token}")],
        Some(Credential::Password(secret)) => {
            let bearer = format!("Bearer {secret}");
            if server.username.is_empty() {
                vec![bearer]
            } else {
                let credentials = format!("{}:{secret}", server.username);
                vec![format!("Basic {}", crate::content::mime::base64(credentials.as_bytes())), bearer]
            }
        }
        None => return Err("auth method does not yield a password or token".into()),
    };

    let session_url = format!(
        "https://{}/.well-known/jmap",
        https_authority(&server.host, server.port)
    );

    // Redirects are followed manually (`get_authorized`): ureq drops the
    // Authorization header when it follows one itself, and Fastmail's
    // well-known URL redirects to the real session endpoint — the anonymous
    // second request would fail with 401.
    let agent = crate::protocol::net::http_agent_builder()?
        .timeout_connect(Duration::from_secs(30))
        .redirects(0)
        .build();

    // The session request carries the credential, so this is where a
    // refused token shows up.
    on_stage(SyncStage::Authenticating);
    crate::debug_log!("{}", crate::labels::diagnostics::discovering_jmap_session_at(&session_url));
    let mut session = None;
    let mut refusal = None;
    for authorization in candidates {
        match get_authorized(&agent, &session_url, &authorization, &[]) {
            Ok(response) => {
                session = Some((response.into_json::<Value>()?, authorization));
                break;
            }
            // Only a rejected credential is worth retrying with the next
            // scheme (`describe_http_error` prefixes the status).
            Err(error) if error.to_string().starts_with("HTTP 401") => refusal = Some(error),
            Err(error) => return Err(error),
        }
    }
    let Some((session, authorization)) = session else {
        let refusal = refusal.expect("candidate list is never empty");
        return Err(match server.auth {
            AuthMethod::OAuth2(_) => crate::protocol::oauth::token_refused(refusal, None),
            _ => format!(
                "{refusal}; authentication failed. For Fastmail, create an API token in \
                 Settings / Privacy & Security / Integrations. Enter the token as the \
                 password and leave the username empty."
            )
            .into(),
        });
    };

    let api_url = required_str(&session, "apiUrl")?.to_string();
    let download_url = required_str(&session, "downloadUrl")?.to_string();
    let event_source_url = session
        .get("eventSourceUrl")
        .and_then(Value::as_str)
        .map(str::to_string);
    let account = session
        .pointer(&format!("/primaryAccounts/{MAIL}"))
        .and_then(Value::as_str)
        .ok_or("JMAP session has no primary mail account")?
        .to_string();
    crate::debug_log!("{}", crate::labels::diagnostics::jmap_session_established_mail_account(&account));

    Ok(JmapClient {
        agent,
        authorization,
        api_url,
        download_url,
        event_source_url,
        account,
    })
}

impl JmapClient {
    /// Runs one method call and returns its response arguments.
    fn call(&self, method: &str, arguments: Value) -> Result<Value, Box<dyn Error>> {
        let request = json!({
            "using": [CORE, MAIL],
            "methodCalls": [[method, arguments, "0"]],
        });
        let body = request.to_string();
        // The session's apiUrl is normally final, but follow a relocation
        // rather than failing — with the same manual re-authorization as GETs.
        let mut url = self.api_url.clone();
        let mut response = None;
        for _ in 0..MAX_REDIRECTS {
            let attempt = self
                .agent
                .post(&url)
                .set("Authorization", &self.authorization)
                .set("Content-Type", "application/json")
                .send_string(&body)
                .map_err(describe_http_error)?;
            match redirect_target(&url, &attempt)? {
                Some(target) => url = target,
                None => {
                    response = Some(attempt);
                    break;
                }
            }
        }
        let response: Value = response.ok_or("too many redirects")?.into_json()?;
        let (name, arguments) = response
            .pointer("/methodResponses/0")
            .and_then(|entry| {
                Some((entry.get(0)?.as_str()?.to_string(), entry.get(1)?.clone()))
            })
            .ok_or("malformed JMAP response")?;
        if name == "error" {
            return Err(format!(
                "JMAP {method} failed: {}",
                arguments.get("type").and_then(Value::as_str).unwrap_or("unknown error")
            )
            .into());
        }
        Ok(arguments)
    }

    /// Every mailbox, with full paths built from the parent chain. Sorted
    /// like the IMAP folder list: INBOX first, then lexicographic.
    pub fn list_mailboxes(&self) -> Result<Vec<JmapMailbox>, Box<dyn Error>> {
        let arguments = self.call(
            "Mailbox/get",
            json!({
                "accountId": self.account,
                "ids": null,
                "properties": ["id", "name", "parentId", "role"],
            }),
        )?;
        let list = arguments
            .get("list")
            .and_then(Value::as_array)
            .ok_or("Mailbox/get returned no list")?;
        let mut mailboxes = mailboxes_with_paths(list)?;
        mailboxes.sort_by(|left, right| match (
            left.path.eq_ignore_ascii_case("INBOX"),
            right.path.eq_ignore_ascii_case("INBOX"),
        ) {
            (true, false) => std::cmp::Ordering::Less,
            (false, true) => std::cmp::Ordering::Greater,
            _ => left.path.cmp(&right.path),
        });
        Ok(mailboxes)
    }

    /// The current account-wide Email state token, without fetching anything.
    pub fn email_state(&self) -> Result<String, Box<dyn Error>> {
        let arguments = self.call(
            "Email/get",
            json!({ "accountId": self.account, "ids": [] }),
        )?;
        Ok(required_str(&arguments, "state")?.to_string())
    }

    /// One page of email ids in a mailbox, newest first.
    pub fn query_mailbox(
        &self,
        mailbox_id: &str,
        position: usize,
        sync_after: Option<chrono::NaiveDate>,
    ) -> Result<Vec<String>, Box<dyn Error>> {
        let mut filter = json!({ "inMailbox": mailbox_id });
        if let Some(date) = sync_after {
            filter["after"] = json!(format!("{date}T00:00:00Z"));
        }
        let arguments = self.call(
            "Email/query",
            json!({
                "accountId": self.account,
                "filter": filter,
                "sort": [{ "property": "receivedAt", "isAscending": false }],
                "position": position,
                "limit": QUERY_CHUNK,
            }),
        )?;
        Ok(string_array(arguments.get("ids")))
    }

    /// Metadata of up to `GET_CHUNK` emails. Unknown ids are omitted.
    pub fn get_email_meta(&self, ids: &[String]) -> Result<Vec<EmailMeta>, Box<dyn Error>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let arguments = self.call(
            "Email/get",
            json!({
                "accountId": self.account,
                "ids": ids,
                "properties": ["id", "blobId", "size", "keywords", "mailboxIds", "receivedAt"],
            }),
        )?;
        let list = arguments
            .get("list")
            .and_then(Value::as_array)
            .ok_or("Email/get returned no list")?;
        list.iter().map(parse_email_meta).collect()
    }

    /// Changes to the Email set since `state`, following `hasMoreChanges`
    /// until the delta is complete. `Err` includes the server asking for a
    /// full resynchronization (`cannotCalculateChanges`).
    pub fn email_changes(&self, state: &str) -> Result<EmailChanges, Box<dyn Error>> {
        let mut since = state.to_string();
        let mut changes = EmailChanges::default();
        loop {
            let arguments = self.call(
                "Email/changes",
                json!({ "accountId": self.account, "sinceState": since }),
            )?;
            changes.created.extend(string_array(arguments.get("created")));
            changes.updated.extend(string_array(arguments.get("updated")));
            changes.destroyed.extend(string_array(arguments.get("destroyed")));
            changes.new_state = required_str(&arguments, "newState")?.to_string();
            if !arguments.get("hasMoreChanges").and_then(Value::as_bool).unwrap_or(false) {
                return Ok(changes);
            }
            since = changes.new_state.clone();
        }
    }

    /// Downloads the raw RFC 5322 bytes of an email blob.
    pub fn download_blob(&self, blob_id: &str) -> Result<Vec<u8>, Box<dyn Error>> {
        let url = self
            .download_url
            .replace("{accountId}", &url_encode(&self.account))
            .replace("{blobId}", &url_encode(blob_id))
            .replace("{name}", "message.eml")
            .replace("{type}", "application%2Foctet-stream");
        let mut raw = Vec::new();
        get_authorized(&self.agent, &url, &self.authorization, &[])?
            .into_reader()
            .read_to_end(&mut raw)?;
        Ok(raw)
    }

    /// Applies local read/flagged changes to emails upstream.
    pub fn set_keywords(&self, updates: &[KeywordUpdate]) -> Result<(), Box<dyn Error>> {
        if updates.is_empty() {
            return Ok(());
        }
        let mut update = serde_json::Map::new();
        for (email_id, read, flagged, color) in updates {
            let mut patch = serde_json::Map::new();
            if let Some(read) = read {
                patch.insert("keywords/$seen".into(), keyword_patch(*read));
            }
            if let Some(flagged) = flagged {
                patch.insert("keywords/$flagged".into(), keyword_patch(*flagged));
            }
            // The numbered flag states its whole target, so the keywords a
            // previous color left behind are cleared in the same patch.
            if let Some(color) = color {
                let wanted = crate::content::email::keywords_for_flag_color(*color);
                for keyword in crate::content::email::flag_color_keywords() {
                    patch.insert(
                        format!("keywords/{keyword}"),
                        keyword_patch(wanted.contains(&keyword)),
                    );
                }
            }
            update.insert(email_id.clone(), Value::Object(patch));
        }
        let arguments = self.call(
            "Email/set",
            json!({ "accountId": self.account, "update": update }),
        )?;
        // Emails deleted upstream between queueing and pushing show up in
        // notUpdated; those queued changes are permanently obsolete, so only
        // report wholesale rejection (every update refused).
        let refused = arguments
            .get("notUpdated")
            .and_then(Value::as_object)
            .map(serde_json::Map::len)
            .unwrap_or(0);
        if refused == updates.len() {
            return Err("JMAP server refused every keyword update".into());
        }
        Ok(())
    }

    /// Moves emails upstream: each email's mailboxIds is replaced with its
    /// single target mailbox.
    pub fn set_mailboxes(&self, updates: &[(String, String)]) -> Result<(), Box<dyn Error>> {
        if updates.is_empty() {
            return Ok(());
        }
        let mut update = serde_json::Map::new();
        for (email_id, mailbox_id) in updates {
            update.insert(
                email_id.clone(),
                json!({ "mailboxIds": { mailbox_id.clone(): true } }),
            );
        }
        let arguments = self.call(
            "Email/set",
            json!({ "accountId": self.account, "update": update }),
        )?;
        // As with keyword pushes, emails deleted upstream between queueing
        // and pushing land in notUpdated; only wholesale rejection is an
        // error.
        let refused = arguments
            .get("notUpdated")
            .and_then(Value::as_object)
            .map(serde_json::Map::len)
            .unwrap_or(0);
        if refused == updates.len() {
            return Err("JMAP server refused every move".into());
        }
        Ok(())
    }

    /// Destroys emails upstream. Not a move to trash: the server removes
    /// them from every mailbox at once.
    pub fn destroy_emails(&self, email_ids: &[String]) -> Result<(), Box<dyn Error>> {
        if email_ids.is_empty() {
            return Ok(());
        }
        let arguments = self.call(
            "Email/set",
            json!({ "accountId": self.account, "destroy": email_ids }),
        )?;
        // An email already gone upstream lands in notDestroyed; only
        // wholesale rejection is an error.
        let refused = arguments
            .get("notDestroyed")
            .and_then(Value::as_object)
            .map(serde_json::Map::len)
            .unwrap_or(0);
        if refused == email_ids.len() {
            return Err("JMAP server refused every delete".into());
        }
        Ok(())
    }

    /// Opens the server's EventSource push stream, delivering a line-oriented
    /// reader over `text/event-stream`. Reads block for at most
    /// `read_timeout`; treat a timeout as a poll tick, not a failure.
    pub fn open_event_stream(
        &self,
        read_timeout: Duration,
    ) -> Result<Option<Box<dyn Read + Send>>, Box<dyn Error>> {
        let Some(template) = &self.event_source_url else {
            return Ok(None);
        };
        let url = template
            .replace("{types}", "Email")
            .replace("{closeafter}", "no")
            .replace("{ping}", "60");
        // A dedicated agent: the stream's read timeout must not apply to
        // ordinary API calls.
        let agent = crate::protocol::net::http_agent_builder()?
            .timeout_connect(Duration::from_secs(30))
            .timeout_read(read_timeout)
            .redirects(0)
            .build();
        let response = get_authorized(
            &agent,
            &url,
            &self.authorization,
            &[("Accept", "text/event-stream")],
        )?;
        Ok(Some(response.into_reader()))
    }
}

const MAX_REDIRECTS: usize = 5;

/// GETs a URL, following redirects manually so the Authorization header is
/// present on every hop (ureq's own redirect handling strips it).
fn get_authorized(
    agent: &ureq::Agent,
    url: &str,
    authorization: &str,
    headers: &[(&str, &str)],
) -> Result<ureq::Response, Box<dyn Error>> {
    let mut url = url.to_string();
    for _ in 0..MAX_REDIRECTS {
        let mut request = agent.get(&url).set("Authorization", authorization);
        for (name, value) in headers {
            request = request.set(name, value);
        }
        let response = request.call().map_err(describe_http_error)?;
        match redirect_target(&url, &response)? {
            Some(target) => url = target,
            None => return Ok(response),
        }
    }
    Err("too many redirects".into())
}

/// The absolute URL a 3xx response points to; `None` for non-redirects.
/// Only https targets are accepted — credentials never go out in clear text.
fn redirect_target(
    base: &str,
    response: &ureq::Response,
) -> Result<Option<String>, Box<dyn Error>> {
    if !(300..400).contains(&response.status()) {
        return Ok(None);
    }
    let location = response
        .header("Location")
        .ok_or("redirect without a Location header")?;
    Ok(Some(resolve_redirect(base, location)?))
}

fn resolve_redirect(base: &str, location: &str) -> Result<String, Box<dyn Error>> {
    if location.starts_with("https://") {
        return Ok(location.to_string());
    }
    if let Some(path) = location.strip_prefix('/') {
        let authority = base
            .strip_prefix("https://")
            .and_then(|rest| rest.split('/').next())
            .ok_or("cannot resolve redirect against a non-https base")?;
        return Ok(format!("https://{authority}/{path}"));
    }
    Err(format!("refusing insecure or relative redirect to {location}").into())
}

/// One queued keyword change: the email, its read and flagged state, and
/// the numbered flag to leave it carrying.
pub type KeywordUpdate = (String, Option<bool>, Option<bool>, Option<u8>);

fn keyword_patch(present: bool) -> Value {
    if present { Value::Bool(true) } else { Value::Null }
}

fn required_str<'a>(value: &'a Value, key: &str) -> Result<&'a str, Box<dyn Error>> {
    value
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("JMAP response is missing \"{key}\"").into())
}

fn string_array(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn parse_email_meta(entry: &Value) -> Result<EmailMeta, Box<dyn Error>> {
    let keywords = entry.get("keywords").and_then(Value::as_object);
    let keyword = |name: &str| {
        keywords.is_some_and(|keywords| {
            keywords.get(name).and_then(Value::as_bool).unwrap_or(false)
        })
    };
    Ok(EmailMeta {
        received_at: entry.get("receivedAt").and_then(Value::as_str)
            .map(chrono::DateTime::parse_from_rfc3339).transpose()?
            .map(|date| date.naive_utc().date()),
        id: required_str(entry, "id")?.to_string(),
        blob_id: required_str(entry, "blobId")?.to_string(),
        size_bytes: entry.get("size").and_then(Value::as_u64).unwrap_or(0),
        flags: MessageFlags {
            seen: keyword("$seen"),
            answered: keyword("$answered"),
            flagged: keyword("$flagged"),
            draft: keyword("$draft"),
            deleted: false,
            color: crate::content::email::flag_color_from_keywords(
                keywords.into_iter().flat_map(|keywords| {
                    keywords
                        .iter()
                        .filter(|(_, set)| set.as_bool().unwrap_or(false))
                        .map(|(name, _)| name.as_str())
                }),
            ),
        },
        mailbox_ids: entry
            .get("mailboxIds")
            .and_then(Value::as_object)
            .map(|mailboxes| {
                mailboxes
                    .iter()
                    .filter(|(_, present)| present.as_bool().unwrap_or(false))
                    .map(|(id, _)| id.clone())
                    .collect()
            })
            .unwrap_or_default(),
    })
}

/// Builds `/`-joined hierarchy paths from mailbox parent chains. Orphaned
/// parents (not in the list) truncate the chain rather than failing.
fn mailboxes_with_paths(list: &[Value]) -> Result<Vec<JmapMailbox>, Box<dyn Error>> {
    use std::collections::HashMap;
    let mut by_id: HashMap<&str, (&str, Option<&str>)> = HashMap::new();
    for entry in list {
        let id = required_str(entry, "id")?;
        let name = required_str(entry, "name")?;
        by_id.insert(id, (name, entry.get("parentId").and_then(Value::as_str)));
    }
    let mut mailboxes = Vec::with_capacity(list.len());
    for entry in list {
        let id = required_str(entry, "id")?;
        let mut segments = Vec::new();
        let mut cursor = Some(id);
        while let Some(current) = cursor.take() {
            let Some((name, parent)) = by_id.get(current) else { break };
            segments.push(*name);
            // A malformed parent cycle would loop forever; the hierarchy can
            // never be deeper than the mailbox count.
            if segments.len() > list.len() {
                return Err("JMAP mailbox hierarchy contains a cycle".into());
            }
            cursor = *parent;
        }
        segments.reverse();
        mailboxes.push(JmapMailbox {
            id: id.to_string(),
            path: segments.join("/"),
            role: entry.get("role").and_then(Value::as_str).map(str::to_string),
        });
    }
    Ok(mailboxes)
}

fn describe_http_error(error: ureq::Error) -> Box<dyn Error> {
    match error {
        ureq::Error::Status(status, response) => {
            let body = response.into_string().unwrap_or_default();
            let body = body.trim();
            let detail = if body.is_empty() { "" } else { ": " };
            format!("HTTP {status}{detail}{}", &body[..body.len().min(300)]).into()
        }
        other => Box::new(other),
    }
}

/// Splits a `text/event-stream` into events, invoking the callback with each
/// event name and joined data payload. Returns when the stream ends or the
/// reader errors (including its read timeout).
pub fn read_sse_events(
    stream: impl Read,
    mut on_event: impl FnMut(&str, &str) -> Result<(), Box<dyn Error>>,
) -> Result<(), Box<dyn Error>> {
    use std::io::{BufRead, BufReader};
    let mut lines = BufReader::new(stream);
    let mut event = String::new();
    let mut data = Vec::new();
    let mut line = String::new();
    loop {
        line.clear();
        if lines.read_line(&mut line)? == 0 {
            return Ok(());
        }
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            if !event.is_empty() || !data.is_empty() {
                on_event(&event, &data.join("\n"))?;
            }
            event.clear();
            data.clear();
        } else if let Some(value) = line.strip_prefix("event:") {
            event = value.trim_start().to_string();
        } else if let Some(value) = line.strip_prefix("data:") {
            data.push(value.trim_start().to_string());
        }
    }
}

/// The URL authority for a JMAP host. Accounts switched from IMAP commonly
/// keep their old port; no JMAP server ever listens for HTTPS on the classic
/// mail ports, so a leftover one would only produce a connection timeout —
/// warn and use 443 instead.
fn https_authority(host: &str, port: u16) -> String {
    match port {
        0 | 443 => host.to_string(),
        110 | 143 | 465 | 587 | 993 | 995 => {
            crate::debug_log!("{}", crate::labels::diagnostics::ignoring_mail_port_jmap_using_https(port));
            host.to_string()
        }
        other => format!("{host}:{other}"),
    }
}

/// The Email state carried by a push `state` event for one account, if any.
/// The payload is an RFC 8620 StateChange:
/// `{"changed":{"<accountId>":{"Email":"...", …}}}`.
pub fn state_event_email_state(data: &str, account: &str) -> Option<String> {
    let payload: Value = serde_json::from_str(data).ok()?;
    payload
        .get("changed")?
        .get(account)?
        .get("Email")?
        .as_str()
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{
        https_authority, mailboxes_with_paths, parse_email_meta, read_sse_events,
        resolve_redirect, state_event_email_state,
    };

    #[test]
    fn redirects_resolve_to_https_targets_only() {
        assert_eq!(
            resolve_redirect(
                "https://api.fastmail.com/.well-known/jmap",
                "https://api.fastmail.com/jmap/session",
            )
            .unwrap(),
            "https://api.fastmail.com/jmap/session"
        );
        assert_eq!(
            resolve_redirect("https://api.fastmail.com/.well-known/jmap", "/jmap/session")
                .unwrap(),
            "https://api.fastmail.com/jmap/session"
        );
        assert!(resolve_redirect("https://a.example/x", "http://a.example/y").is_err());
        assert!(resolve_redirect("https://a.example/x", "relative/path").is_err());
    }

    #[test]
    fn leftover_imap_ports_fall_back_to_https() {
        assert_eq!(https_authority("api.fastmail.com", 993), "api.fastmail.com");
        assert_eq!(https_authority("api.fastmail.com", 443), "api.fastmail.com");
        assert_eq!(https_authority("api.fastmail.com", 0), "api.fastmail.com");
        assert_eq!(https_authority("localhost", 8443), "localhost:8443");
    }

    #[test]
    fn mailbox_paths_follow_parent_chains() {
        let list = json!([
            { "id": "a", "name": "Inbox", "parentId": null },
            { "id": "b", "name": "Lists", "parentId": null },
            { "id": "c", "name": "Rust", "parentId": "b" },
        ]);
        let mailboxes = mailboxes_with_paths(list.as_array().unwrap()).unwrap();
        let paths: Vec<_> = mailboxes.iter().map(|m| m.path.as_str()).collect();
        assert_eq!(paths, ["Inbox", "Lists", "Lists/Rust"]);
    }

    #[test]
    fn mailbox_cycles_are_reported_not_looped() {
        let list = json!([
            { "id": "a", "name": "A", "parentId": "b" },
            { "id": "b", "name": "B", "parentId": "a" },
        ]);
        assert!(mailboxes_with_paths(list.as_array().unwrap()).is_err());
    }

    #[test]
    fn email_meta_maps_keywords_and_mailboxes() {
        let meta = parse_email_meta(&json!({
            "id": "M1",
            "blobId": "B1",
            "size": 2048,
            "keywords": { "$seen": true, "$flagged": true, "junk": true },
            "mailboxIds": { "mb1": true, "mb2": false },
        }))
        .unwrap();
        assert!(meta.flags.seen && meta.flags.flagged);
        assert!(!meta.flags.draft && !meta.flags.answered);
        assert_eq!(meta.mailbox_ids, ["mb1"]);
        assert_eq!(meta.size_bytes, 2048);
    }

    #[test]
    fn sse_events_are_split_on_blank_lines() {
        let stream = "event: state\ndata: {\"changed\":1}\n\n: ping\n\nevent: state\ndata: a\ndata: b\n\n";
        let mut events = Vec::new();
        read_sse_events(stream.as_bytes(), |event, data| {
            events.push((event.to_string(), data.to_string()));
            Ok(())
        })
        .unwrap();
        assert_eq!(
            events,
            [
                ("state".to_string(), "{\"changed\":1}".to_string()),
                ("state".to_string(), "a\nb".to_string()),
            ]
        );
    }

    #[test]
    fn state_events_yield_the_accounts_email_state() {
        let data = r#"{"@type":"StateChange","changed":{"acc1":{"Email":"s99","Mailbox":"m2"},"acc2":{"Email":"s1"}}}"#;
        assert_eq!(state_event_email_state(data, "acc1").as_deref(), Some("s99"));
        assert_eq!(state_event_email_state(data, "acc3"), None);
        assert_eq!(state_event_email_state("not json", "acc1"), None);
    }
}
