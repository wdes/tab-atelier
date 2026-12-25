// SPDX-License-Identifier: MPL-2.0

//! IMAP connector that lists folders and fetches headers of newly arrived mail.
//!
//! Message bodies are never downloaded: only the RFC 5322 header block is
//! requested via `BODY.PEEK[HEADER]`, leaving the messages marked unread.

use imap::types::Uid;
use imap::{ClientBuilder, Connection, ConnectionMode, Session};

use crate::data::ImapAccount;
use crate::providers::EmailHeaders;

/// One selectable folder reported by the IMAP server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderListing {
    pub path: String,
    pub name: String,
}

/// Headers of one new message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewEmail {
    pub uid: u32,
    pub headers: EmailHeaders,
}

/// Result of polling one selected folder.
#[derive(Debug, Clone)]
pub struct PolledFolder {
    pub path: String,
    pub uid_validity: Option<u32>,
    /// The `UIDNEXT` value observed on the server, when it supplies one.
    pub uid_next: u32,
    /// Highest UID already processed (or the new baseline on a reset).
    pub highest_uid: u32,
    /// True when `UIDVALIDITY` changed and the folder was reset to `UIDNEXT - 1`.
    pub reset: bool,
    pub emails: Vec<NewEmail>,
}

/// Poll results for one account.
#[derive(Debug, Clone)]
pub struct AccountPoll {
    pub folders: Vec<PolledFolder>,
}

/// Validate the connection security mode accepted by [`ImapAccount`].
///
/// # Errors
///
/// Returns an error for values other than `tls`, `starttls` or `plain`.
pub fn validate_security(security: &str) -> Result<(), String> {
    match security {
        "tls" | "starttls" | "plain" => Ok(()),
        _ => Err("security must be tls, starttls or plain".to_owned()),
    }
}

fn connect(account: &ImapAccount) -> Result<Session<Connection>, String> {
    validate_security(&account.security)?;
    let mode = match account.security.as_str() {
        "tls" => ConnectionMode::Tls,
        "starttls" => ConnectionMode::StartTls,
        "plain" => ConnectionMode::Plaintext,
        _ => return Err("unsupported IMAP security mode".to_owned()),
    };
    let client = ClientBuilder::new(account.host.as_str(), account.port)
        .mode(mode)
        .connect()
        .map_err(|error| format!("connect to {}:{}: {error}", account.host, account.port))?;
    let session = client
        .login(&account.username, &account.password)
        .map_err(|(error, _client)| format!("IMAP login failed: {error}"))?;
    Ok(session)
}

/// List every folder on the account's IMAP server.
///
/// # Errors
///
/// Returns an error when connecting, logging in or listing folders fails.
pub fn list_folders(account: &ImapAccount) -> Result<Vec<FolderListing>, String> {
    let mut session = connect(account)?;
    let names = session
        .list(Some(""), Some("*"))
        .map_err(|error| format!("list IMAP folders: {error}"))?;
    let mut folders = names
        .iter()
        .map(|name| {
            let path = name.name().to_owned();
            let display = path
                .rsplit(['/', '.'])
                .next()
                .filter(|part| !part.is_empty())
                .unwrap_or(&path)
                .to_owned();
            FolderListing { path, name: display }
        })
        .filter(|folder| !folder.path.is_empty())
        .collect::<Vec<_>>();
    folders.sort_by(|left, right| left.path.cmp(&right.path));
    folders.dedup_by(|left, right| left.path == right.path);
    let _ = session.logout();
    Ok(folders)
}

/// Read the current `UIDNEXT`/`UIDVALIDITY` of a folder so newly selected
/// folders start from the next arriving mail instead of replayed history.
///
/// # Errors
///
/// Returns an error when connecting, logging in or selecting the folder fails.
pub fn folder_baseline(account: &ImapAccount, folder_path: &str) -> Result<(u32, Option<u32>), String> {
    let mut session = connect(account)?;
    let mailbox = session
        .select(folder_path)
        .map_err(|error| format!("select IMAP folder {folder_path}: {error}"))?;
    let uid_next = mailbox.uid_next.unwrap_or(1);
    let baseline = uid_next.saturating_sub(1);
    let validity = mailbox.uid_validity;
    let _ = session.logout();
    Ok((baseline, validity))
}

/// Poll all selected folders of one account and return headers of new mail.
///
/// The connection stays open for all folders in the account. A folder whose
/// `UIDVALIDITY` changed is returned with `reset = true` and its new baseline
/// instead of replaying every message.
///
/// # Errors
///
/// Returns an error when connecting, logging in or any selected folder fails.
pub fn poll_account(account: &ImapAccount) -> Result<AccountPoll, String> {
    let mut session = connect(account)?;
    let mut folders = Vec::new();
    for folder in account.folders.iter().filter(|folder| folder.selected) {
        let mailbox = session
            .select(&folder.path)
            .map_err(|error| format!("select IMAP folder {}: {error}", folder.path))?;
        let uid_validity = mailbox.uid_validity;
        let uid_next = mailbox.uid_next.unwrap_or(1);
        if let (Some(known), Some(current)) = (folder.uid_validity, uid_validity)
            && known != current
        {
            folders.push(PolledFolder {
                path: folder.path.clone(),
                uid_validity,
                uid_next,
                highest_uid: uid_next.saturating_sub(1),
                reset: true,
                emails: Vec::new(),
            });
            continue;
        }
        let first_uid = folder.last_uid.saturating_add(1);
        let query = format!("UID {first_uid}:*");
        let found = session
            .uid_search(&query)
            .map_err(|error| format!("search IMAP folder {}: {error}", folder.path))?;
        let mut uids = found
            .into_iter()
            .filter(|uid| *uid > folder.last_uid)
            .collect::<Vec<_>>();
        uids.sort_unstable();
        let mut emails = Vec::new();
        let mut highest_uid = folder.last_uid;
        if !uids.is_empty() {
            let uid_set = uids.iter().map(Uid::to_string).collect::<Vec<_>>().join(",");
            let fetches = session
                .uid_fetch(&uid_set, "(UID BODY.PEEK[HEADER])")
                .map_err(|error| format!("fetch IMAP headers in {}: {error}", folder.path))?;
            for fetch in fetches.iter() {
                let Some(uid) = fetch.uid else {
                    continue;
                };
                if uid <= folder.last_uid {
                    continue;
                }
                highest_uid = highest_uid.max(uid);
                if let Some(raw) = fetch.header() {
                    emails.push(NewEmail {
                        uid,
                        headers: EmailHeaders::parse(raw),
                    });
                }
            }
            emails.sort_by_key(|email| email.uid);
        }
        folders.push(PolledFolder {
            path: folder.path.clone(),
            uid_validity,
            uid_next,
            highest_uid,
            reset: false,
            emails,
        });
    }
    let _ = session.logout();
    Ok(AccountPoll { folders })
}
