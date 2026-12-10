//! SFTP browsing (issue 1379): a server's folders opened in a tab, as `ftp://` ones are (ftp.rs). Locations are
//! `sftp://[user@]host[:port]/path` strings, and inside the app they travel as `PathBuf`s like FTP's, so the backslashes `Path::join`
//! adds are normalized here. `/~` at the start of the path is the user's home folder on the server.
//!
//! Signing in, in this order: the keys of the OpenSSH agent (Windows' own `ssh-agent` service), the keys in `~/.ssh` that have no
//! passphrase, then a password the user typed for this one connection ([`set_password`]). A password is never written anywhere, and
//! one in the address is ignored. The server's key is checked against `~/.ssh/known_hosts`: an unknown key stops the connection and
//! asks the user ([`Question::UnknownKey`], then [`trust`]); a changed one is refused.
//!
//! A connection stays open for the next listing of the same server, so a password is asked once per connection. Blocking: call off
//! the interface thread. Every wait has a limit, so a server that stops answering fails its own listing only.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use rf_core::{Entry, EntryKind};
use russh::MethodKind;
use russh::client::{self, AuthResult};
use russh::keys::{HashAlg, PrivateKeyWithHashAlg, PublicKey};
use russh_sftp::client::SftpSession;

/// How long connecting and signing in may take.
const CONNECT_FOR: Duration = Duration::from_secs(15);
/// How long one request to the server may take once connected.
const ASK_FOR_SECS: u64 = 20;
/// The key files tried from `~/.ssh`, in OpenSSH's order.
const KEY_FILES: [&str; 3] = ["id_ed25519", "id_ecdsa", "id_rsa"];
/// Windows' OpenSSH agent.
const AGENT_PIPE: &str = r"\\.\pipe\openssh-ssh-agent";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SftpUrl {
    pub host: String,
    pub port: u16,
    pub user: Option<String>,
    /// Always starts with '/', no trailing '/' except for the root.
    pub path: String,
}

pub fn is_sftp(p: &Path) -> bool {
    // byte-safe: never slice inside a multi-byte character (C:\Öğrenci)
    p.to_str().is_some_and(|s| s.len() > 7 && s.as_bytes()[..7].eq_ignore_ascii_case(b"sftp://"))
}

impl SftpUrl {
    pub fn parse(s: &str) -> Option<SftpUrl> {
        let s = s.replace('\\', "/");
        let rest = s.get(..7).filter(|p| p.eq_ignore_ascii_case("sftp://")).map(|_| &s[7..])?;
        let (authority, path) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, "/"),
        };
        let (user, hostport) = match authority.rfind('@') {
            // (a password in the address is left out: it would sit in the history and the tab's title)
            Some(i) => (authority[..i].split(':').next().filter(|u| !u.is_empty()).map(str::to_string), &authority[i + 1..]),
            None => (None, authority),
        };
        let (host, port) = match hostport.rsplit_once(':') {
            Some((h, p)) if !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()) => (h, p.parse().ok()?),
            _ => (hostport, 22),
        };
        let host = host.trim_start_matches('[').trim_end_matches(']');
        if host.is_empty() {
            return None;
        }
        let mut path = path.to_string();
        while path.contains("//") {
            path = path.replace("//", "/");
        }
        while path.len() > 1 && path.ends_with('/') {
            path.pop();
        }
        Some(SftpUrl { host: host.to_string(), port, user, path })
    }

    /// The user signed in as: the address's, or the Windows user's name as OpenSSH takes it.
    pub fn user_name(&self) -> String {
        self.user.clone().or_else(|| std::env::var("USERNAME").ok()).unwrap_or_default()
    }

    /// What one connection is kept and asked about under: `user@host:port`.
    pub fn target(&self) -> String {
        format!("{}@{}:{}", self.user_name(), self.host, self.port)
    }
}

/// What the user has to answer before a server can be listed. Carried in a listing's error text ([`Question::encode`]), the way an
/// archive's password question is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Question {
    /// The server's key is not in known_hosts: trust it ([`trust`]) or not. `fingerprint` is SHA-256, as `ssh` prints it.
    UnknownKey { target: String, algorithm: String, fingerprint: String },
    /// No key was taken: a password for `target`, `wrong` when the one typed was refused. `keys`: one of the user's keys was
    /// offered and refused (without, the user has none the app could offer: what the question says is not the same).
    Password { target: String, wrong: bool, keys: bool },
}

const MARK: &str = "\u{1}sftp:";

impl Question {
    pub fn encode(&self) -> String {
        match self {
            Question::UnknownKey { target, algorithm, fingerprint } => format!("{MARK}key\n{target}\n{algorithm}\n{fingerprint}"),
            Question::Password { target, wrong, keys } => format!("{MARK}pw{}{}\n{target}", u8::from(*wrong), u8::from(*keys)),
        }
    }

    /// The question a listing's error text carries, if it carries one.
    pub fn decode(error: &str) -> Option<Question> {
        let rest = error.strip_prefix(MARK)?;
        let mut lines = rest.split('\n');
        match lines.next()? {
            "key" => Some(Question::UnknownKey {
                target: lines.next()?.to_string(),
                algorithm: lines.next()?.to_string(),
                fingerprint: lines.next()?.to_string(),
            }),
            kind @ ("pw00" | "pw01" | "pw10" | "pw11") => Some(Question::Password {
                target: lines.next()?.to_string(),
                wrong: kind.as_bytes()[2] == b'1',
                keys: kind.as_bytes()[3] == b'1',
            }),
            _ => None,
        }
    }
}

fn runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("rf-sftp")
            .enable_all()
            .build()
            .expect("SFTP runtime")
    })
}

struct Conn {
    // (kept for as long as the session: dropping it closes the connection)
    _handle: client::Handle<Client>,
    sftp: SftpSession,
}

fn pool() -> &'static Mutex<HashMap<String, Arc<Conn>>> {
    static POOL: OnceLock<Mutex<HashMap<String, Arc<Conn>>>> = OnceLock::new();
    POOL.get_or_init(Default::default)
}

/// Passwords typed for one connection each, taken out by it ([`set_password`]).
fn passwords() -> &'static Mutex<HashMap<String, String>> {
    static PW: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    PW.get_or_init(Default::default)
}

/// A server's key the user was asked about: its host and port, as known_hosts names them, and the key.
type Pending = (String, u16, PublicKey);

/// Server keys the user was asked about, kept until they answer ([`trust`]).
fn unknown_keys() -> &'static Mutex<HashMap<String, Pending>> {
    static KEYS: OnceLock<Mutex<HashMap<String, Pending>>> = OnceLock::new();
    KEYS.get_or_init(Default::default)
}

/// The password the user typed for `target`, used by its next connection and then forgotten.
pub fn set_password(target: &str, password: String) {
    passwords().lock().unwrap().insert(target.to_string(), password);
}

/// The user trusts the key `target` showed ([`Question::UnknownKey`]): it is added to known_hosts, as `ssh` does when answered yes.
/// `fingerprint` is the one the user was shown: another connection may have met a different key meanwhile, and only the key the
/// user saw is written.
pub fn trust(target: &str, fingerprint: &str) -> std::io::Result<()> {
    let gone = || std::io::Error::other(crate::tr::tr("the server's key is no longer known"));
    let (host, port, key) = {
        let mut pending = unknown_keys().lock().unwrap();
        if pending.get(target).ok_or_else(gone)?.2.fingerprint(HashAlg::Sha256).to_string() != fingerprint {
            return Err(gone());
        }
        pending.remove(target).ok_or_else(gone)?
    };
    russh::keys::known_hosts::learn_known_hosts_path(&host, port, &key, known_hosts()?).map_err(std::io::Error::other)
}

fn ssh_dir() -> std::io::Result<PathBuf> {
    std::env::home_dir().map(|h| h.join(".ssh")).ok_or_else(|| std::io::Error::other("no home folder"))
}

fn known_hosts() -> std::io::Result<PathBuf> {
    Ok(ssh_dir()?.join("known_hosts"))
}

/// What the server's key turned out to be, read after a connection that stopped.
#[derive(Default)]
enum KeyCheck {
    #[default]
    NotYet,
    Known,
    Unknown(PublicKey),
    Changed,
    Unreadable(String),
}

struct Client {
    host: String,
    port: u16,
    seen: Arc<Mutex<KeyCheck>>,
}

impl client::Handler for Client {
    type Error = russh::Error;

    async fn check_server_key(&mut self, key: &russh::keys::PublicKeyOrCertificate) -> Result<bool, Self::Error> {
        let key = key.public_key();
        let check = match known_hosts() {
            Ok(path) => match russh::keys::known_hosts::check_known_hosts_path(&self.host, self.port, &key, &path) {
                Ok(true) => KeyCheck::Known,
                // a key of another type than the one on record: russh calls that no match, but the host is known, and someone
                // in the way would offer just that; it is refused like a changed key, not asked about
                Ok(false) if russh::keys::known_hosts::known_host_keys_path(&self.host, self.port, &path).is_ok_and(|k| !k.is_empty()) => {
                    KeyCheck::Changed
                }
                Ok(false) => KeyCheck::Unknown(key),
                Err(russh::keys::Error::KeyChanged { .. }) => KeyCheck::Changed,
                Err(e) => KeyCheck::Unreadable(e.to_string()),
            },
            Err(e) => KeyCheck::Unreadable(e.to_string()),
        };
        let ok = matches!(check, KeyCheck::Known);
        *self.seen.lock().unwrap() = check;
        Ok(ok)
    }
}

fn fail(text: impl Into<String>) -> std::io::Error {
    std::io::Error::other(text.into())
}

fn asked(q: Question) -> std::io::Error {
    fail(q.encode())
}

async fn connect(u: &SftpUrl) -> std::io::Result<Conn> {
    let target = u.target();
    let seen = Arc::new(Mutex::new(KeyCheck::NotYet));
    let config = Arc::new(client::Config { inactivity_timeout: None, ..Default::default() });
    let handler = Client { host: u.host.clone(), port: u.port, seen: seen.clone() };
    let connected = client::connect(config, (u.host.as_str(), u.port), handler).await;
    let check = std::mem::take(&mut *seen.lock().unwrap());
    let mut handle = match (connected, check) {
        (Ok(h), KeyCheck::Known) => h,
        (_, KeyCheck::Unknown(key)) => {
            let fingerprint = key.fingerprint(HashAlg::Sha256).to_string();
            let algorithm = key.algorithm().to_string();
            unknown_keys().lock().unwrap().insert(target.clone(), (u.host.clone(), u.port, key));
            return Err(asked(Question::UnknownKey { target, algorithm, fingerprint }));
        }
        (_, KeyCheck::Changed) => {
            return Err(fail(
                crate::tr::tr("The key of {host} differs from the one in known_hosts; not connected").replace("{host}", &u.host),
            ))
        }
        (_, KeyCheck::Unreadable(e)) => return Err(fail(format!("known_hosts: {e}"))),
        (Err(e), _) => return Err(fail(format!("{}: {e}", crate::tr::tr("SFTP connection")))),
        (Ok(_), KeyCheck::NotYet) => return Err(fail(crate::tr::tr("SFTP connection"))),
    };
    let user = u.user_name();
    let signed = sign_in(&mut handle, &user).await;
    if !signed.done {
        // A server that does not take a password (one that takes only keys) is not asked for one that cannot work: it says so
        // (a server with only keys allowed asked for a password, PR 1490)
        if !signed.password {
            let msg = if signed.keys {
                "{host} accepts only SSH keys, and none of yours was accepted"
            } else {
                "{host} accepts only SSH keys, and none was found in the SSH agent or in .ssh"
            };
            return Err(fail(crate::tr::tr(msg).replace("{host}", &u.host)));
        }
        // the password is taken out here: a refused one is not tried again
        let typed = passwords().lock().unwrap().remove(&target);
        match typed {
            Some(pw) => {
                let ok = handle.authenticate_password(user.as_str(), pw).await.map_err(|e| fail(e.to_string()))?.success();
                if !ok {
                    return Err(asked(Question::Password { target, wrong: true, keys: signed.keys }));
                }
            }
            None => return Err(asked(Question::Password { target, wrong: false, keys: signed.keys })),
        }
    }
    let channel = handle.channel_open_session().await.map_err(|e| fail(e.to_string()))?;
    channel.request_subsystem(true, "sftp").await.map_err(|e| fail(e.to_string()))?;
    let sftp = SftpSession::new(channel.into_stream()).await.map_err(|e| fail(e.to_string()))?;
    sftp.set_timeout(ASK_FOR_SECS);
    Ok(Conn { _handle: handle, sftp })
}

/// How signing in with keys went: `done` when one was taken; else `keys` when one was offered at all, and `password` when the
/// server still lists a password among the ways in.
struct SignedIn {
    done: bool,
    keys: bool,
    password: bool,
}

impl SignedIn {
    /// Takes in one answer of the server: signed in, or the ways in it still allows.
    fn take(&mut self, r: AuthResult) {
        match r {
            AuthResult::Success => self.done = true,
            AuthResult::Failure { remaining_methods, .. } => self.password = remaining_methods.contains(&MethodKind::Password),
        }
    }
}

/// Signs in with a key: the agent's, then the files' without a passphrase.
async fn sign_in(handle: &mut client::Handle<Client>, user: &str) -> SignedIn {
    // (a password is assumed allowed until the server says otherwise: one that never answers with its list is still asked)
    let mut s = SignedIn { done: false, keys: false, password: true };
    // "none" first: its refusal is the list of the ways in the server takes
    if let Ok(r) = handle.authenticate_none(user).await {
        s.take(r);
        if s.done {
            return s;
        }
    }
    let rsa_hash = handle.best_supported_rsa_hash().await.ok().flatten().flatten();
    if let Ok(mut agent) = russh::keys::agent::client::AgentClient::connect_named_pipe(AGENT_PIPE).await
        && let Ok(ids) = agent.request_identities().await
    {
        for id in ids {
            let russh::keys::agent::AgentIdentity::PublicKey { key, .. } = id else { continue };
            s.keys = true;
            if let Ok(r) = handle.authenticate_publickey_with(user, key, rsa_hash, &mut agent).await {
                s.take(r);
                if s.done {
                    return s;
                }
            }
        }
    }
    let Ok(dir) = ssh_dir() else { return s };
    for name in KEY_FILES {
        // (a key with a passphrase is left to the agent, which asks for it itself)
        let Ok(key) = russh::keys::load_secret_key(dir.join(name), None) else { continue };
        s.keys = true;
        if let Ok(r) = handle.authenticate_publickey(user, PrivateKeyWithHashAlg::new(Arc::new(key), rsa_hash)).await {
            s.take(r);
            if s.done {
                return s;
            }
        }
    }
    s
}

/// The kept connection to `u`'s server, or a new one.
async fn conn(u: &SftpUrl) -> std::io::Result<Arc<Conn>> {
    let target = u.target();
    if let Some(c) = pool().lock().unwrap().get(&target).cloned() {
        return Ok(c);
    }
    let c = Arc::new(tokio::time::timeout(CONNECT_FOR, connect(u)).await.map_err(|_| fail(crate::tr::tr("zaman aşımı")))??);
    pool().lock().unwrap().insert(target, c.clone());
    Ok(c)
}

/// What a server's refusal says, once: OpenSSH sends the status's own name as its message, which russh-sftp prints after the
/// name ("Permission denied: Permission denied", PR 1490).
fn says(e: &russh_sftp::client::error::Error) -> String {
    match e {
        russh_sftp::client::error::Error::Status(st) => {
            let code = st.status_code.to_string();
            let msg = st.error_message.trim();
            if msg.is_empty() || msg.eq_ignore_ascii_case(&code) { code } else { format!("{code}: {msg}") }
        }
        e => e.to_string(),
    }
}

/// `/~` and `/~/…` on the server's home folder.
async fn real_path(sftp: &SftpSession, path: &str) -> std::io::Result<String> {
    let Some(rest) = path.strip_prefix("/~").filter(|r| r.is_empty() || r.starts_with('/')) else { return Ok(path.to_string()) };
    let home = sftp.canonicalize(".").await.map_err(|e| fail(says(&e)))?;
    Ok(format!("{}{rest}", home.trim_end_matches('/')))
}

async fn list_on(sftp: &SftpSession, path: &str) -> std::io::Result<Vec<Entry>> {
    let dir = real_path(sftp, path).await?;
    let read = sftp.read_dir(dir.as_str()).await.map_err(|e| fail(format!("{dir}: {}", says(&e))))?;
    let mut out = Vec::new();
    for e in read {
        let name = e.file_name();
        if !safe_name(&name) {
            continue;
        }
        let mut meta = e.metadata();
        if e.file_type().is_symlink() {
            // a link is listed as what it points to, a folder one opened like a folder; a broken one stays a file
            if let Ok(m) = sftp.metadata(join(&dir, &name)).await {
                meta = m;
            }
        }
        out.push(entry(&name, meta.is_dir(), meta.size.unwrap_or(0), meta.mtime));
    }
    Ok(out)
}

/// Whether a server's name can stand for one item of the folder. The app makes an item's location by joining its name to the
/// folder's, and on Windows a name holding `\`, `/` or a drive (`C:\Windows`) would not stay under the `sftp://` folder: it could
/// make a local path the read-only guards let through. A server may send any bytes, so such names are left out of the listing.
fn safe_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.chars().any(|c| c.is_control() || matches!(c, '/' | '\\' | ':'))
}

/// An entry as the folder view shows it; names starting with a dot are hidden, as Unix keeps them.
fn entry(name: &str, dir: bool, size: u64, mtime: Option<u32>) -> Entry {
    const HIDDEN: u32 = 0x2;
    const DIRECTORY: u32 = 0x10;
    let attrs = if dir { DIRECTORY } else { 0 } | if name.starts_with('.') { HIDDEN } else { 0 };
    let modified = mtime.map_or(0, |t| i64::from(t) * 1000);
    Entry::new(name, if dir { EntryKind::Dir } else { EntryKind::File }, if dir { 0 } else { size }, modified, 0, attrs)
}

/// `name` inside the remote directory `dir` (a path on the server).
fn join(dir: &str, name: &str) -> String {
    if dir == "/" { format!("/{name}") } else { format!("{dir}/{name}") }
}

/// Lists a remote directory. An error may carry a [`Question`] for the user.
pub fn list(url: &str) -> std::io::Result<Vec<Entry>> {
    let u = SftpUrl::parse(url).ok_or_else(|| fail(crate::tr::tr("invalid SFTP address")))?;
    runtime().block_on(async {
        let c = conn(&u).await?;
        match list_on(&c.sftp, &u.path).await {
            Ok(v) => Ok(v),
            Err(e) => {
                // a connection the server closed meanwhile is opened again once; a folder that cannot be read fails as it is
                if c._handle.is_closed() {
                    pool().lock().unwrap().remove(&u.target());
                    let c = conn(&u).await?;
                    return list_on(&c.sftp, &u.path).await;
                }
                Err(e)
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_that_would_leave_the_folder_is_left_out() {
        for ok in ["readme.txt", ".profile", "a b", "ünï"] {
            assert!(safe_name(ok), "{ok}");
        }
        for bad in ["", ".", "..", "a/b", r"a\b", "C:", r"C:\Windows", "x\0y", "x\ny"] {
            assert!(!safe_name(bad), "{bad:?}");
        }
    }

    #[test]
    fn an_address_gives_its_server_user_and_path() {
        let u = SftpUrl::parse("sftp://me@example.com:2222/srv/www/").unwrap();
        assert_eq!((u.host.as_str(), u.port, u.user.as_deref(), u.path.as_str()), ("example.com", 2222, Some("me"), "/srv/www"));
        let u = SftpUrl::parse(r"sftp://example.com\home\me\a b").unwrap();
        assert_eq!((u.port, u.path.as_str(), u.user), (22, "/home/me/a b", None));
        assert_eq!(SftpUrl::parse("SFTP://h").unwrap().path, "/");
        assert_eq!(SftpUrl::parse("sftp://h//a///b").unwrap().path, "/a/b");
        assert_eq!(SftpUrl::parse("sftp://[::1]:22/x").unwrap().host, "::1");
        assert!(SftpUrl::parse("sftp:///x").is_none());
        assert!(SftpUrl::parse("ftp://h/x").is_none());
    }

    #[test]
    fn a_password_in_the_address_is_left_out() {
        let u = SftpUrl::parse("sftp://me:secret@h/x").unwrap();
        assert_eq!(u.user.as_deref(), Some("me"));
        assert_eq!(u.target(), "me@h:22");
        assert!(!format!("{u:?}").contains("secret"));
    }

    #[test]
    fn only_an_sftp_address_is_one() {
        assert!(is_sftp(Path::new("sftp://h/x")));
        assert!(is_sftp(Path::new(r"SFTP://h\x")));
        assert!(!is_sftp(Path::new("ftp://h/x")));
        assert!(!is_sftp(Path::new(r"C:\Öğrenci")));
        assert!(!is_sftp(Path::new("sftp://")));
    }

    #[test]
    fn a_question_survives_the_error_text_it_travels_in() {
        let key = Question::UnknownKey { target: "me@h:22".into(), algorithm: "ssh-ed25519".into(), fingerprint: "SHA256:abc+/=".into() };
        assert_eq!(Question::decode(&key.encode()), Some(key));
        for (wrong, keys) in [(false, false), (false, true), (true, false), (true, true)] {
            let pw = Question::Password { target: "me@h:2222".into(), wrong, keys };
            assert_eq!(Question::decode(&pw.encode()), Some(pw));
        }
        assert_eq!(Question::decode("Permission denied"), None);
        assert_eq!(Question::decode(&format!("{MARK}what\nx")), None);
    }

    #[test]
    fn a_refusal_whose_message_is_its_name_says_it_once() {
        use russh_sftp::client::error::Error;
        use russh_sftp::protocol::{Status, StatusCode};
        let st = |m: &str| Error::Status(Status { id: 1, status_code: StatusCode::PermissionDenied, error_message: m.into(), language_tag: "en".into() });
        assert_eq!(says(&st("Permission denied")), "Permission denied");
        assert_eq!(says(&st("")), "Permission denied");
        assert_eq!(says(&st("quota reached")), "Permission denied: quota reached");
        assert_eq!(says(&Error::Timeout), "Timeout");
    }

    #[test]
    fn a_listed_entry_is_hidden_when_its_name_starts_with_a_dot() {
        let e = entry(".bashrc", false, 3771, Some(1_700_000_000));
        assert_eq!((e.size, e.modified_ms, e.attrs & 0x2), (3771, 1_700_000_000_000, 0x2));
        let d = entry("www", true, 4096, None);
        assert!(d.is_dir());
        assert_eq!((d.size, d.attrs & 0x2), (0, 0), "a folder's own size is the server's block, not what it holds");
    }

    /// Needs a server: RF_SFTP_TEST=sftp://user@host/path, signed in with the agent or a key in ~/.ssh, its key in known_hosts.
    #[test]
    fn live_server() {
        let Ok(base) = std::env::var("RF_SFTP_TEST") else { return };
        let entries = list(&base).expect("list");
        eprintln!("{:?}", entries.iter().map(|e| e.name.to_string()).collect::<Vec<_>>());
        assert!(!entries.is_empty());
        // asked again, the kept connection answers
        let again = list(&base).expect("list again");
        assert_eq!(again.len(), entries.len());
    }

    /// The whole way in, against four local servers with known_hosts and keys of a home of their own (USERPROFILE set to a test
    /// folder): RF_SFTP_FLOW=1, user `tester`; 127.0.0.1:2222 takes the home's id_ed25519, :2223 only the password `pw-test`, :2224
    /// has a key of its own, :2225 takes only a key that is not the home's. Each server's key must be unknown at the start.
    #[test]
    fn live_way_in() {
        if std::env::var("RF_SFTP_FLOW").is_err() {
            return;
        }
        let question = |url: &str| Question::decode(&list(url).expect_err("a question").to_string());
        // an unknown server asks first, and is listed once trusted, signed in with the home's key
        let url = "sftp://tester@127.0.0.1:2222/";
        let Some(Question::UnknownKey { target, algorithm, fingerprint }) = question(url) else { panic!("asked about the key") };
        assert_eq!((target.as_str(), algorithm.as_str()), ("tester@127.0.0.1:2222", "ssh-ed25519"));
        assert!(fingerprint.starts_with("SHA256:"), "{fingerprint}");
        assert!(trust(&target, "SHA256:not-the-one-shown").is_err(), "only the key the user was shown is trusted");
        trust(&target, &fingerprint).expect("trust");
        let names: Vec<String> = list(url).expect("list").iter().map(|e| e.name.to_string()).collect();
        assert!(names.contains(&"readme.txt".to_string()) && names.contains(&"docs".to_string()), "{names:?}");
        let inner = list("sftp://tester@127.0.0.1:2222/docs").expect("a folder inside");
        assert_eq!(inner.iter().map(|e| (e.name.to_string(), e.size)).collect::<Vec<_>>(), vec![("data.bin".to_string(), 5000)]);
        // a server that takes no key asks for a password, again when the one typed is refused, and lists with the right one
        let url = "sftp://tester@127.0.0.1:2223/";
        let Some(Question::UnknownKey { target, fingerprint, .. }) = question(url) else { panic!("asked about the key") };
        trust(&target, &fingerprint).unwrap();
        assert_eq!(question(url), Some(Question::Password { target: target.clone(), wrong: false, keys: true }));
        set_password(&target, "nope".into());
        assert_eq!(question(url), Some(Question::Password { target: target.clone(), wrong: true, keys: true }));
        assert_eq!(question(url), Some(Question::Password { target: target.clone(), wrong: false, keys: true }), "a refused password is not kept");
        set_password(&target, "pw-test".into());
        assert!(!list(url).expect("list with the password").is_empty());
        assert!(passwords().lock().unwrap().is_empty(), "the password is forgotten once used");
        // a server that takes only keys, none of them the home's, says so and asks for no password (PR 1490)
        let url = "sftp://tester@127.0.0.1:2225/";
        let Some(Question::UnknownKey { target, fingerprint, .. }) = question(url) else { panic!("asked about the key") };
        trust(&target, &fingerprint).unwrap();
        let e = list(url).expect_err("refused").to_string();
        assert!(Question::decode(&e).is_none() && e.contains("accepts only SSH keys, and none of yours"), "{e}");
        // a server whose key is not the one known_hosts has for it is refused, and asks nothing
        let path = known_hosts().unwrap();
        let (_, other) = russh::keys::known_hosts::known_host_keys_path("127.0.0.1", 2222, &path).unwrap().remove(0);
        russh::keys::known_hosts::learn_known_hosts_path("127.0.0.1", 2224, &other, &path).unwrap();
        let e = list("sftp://tester@127.0.0.1:2224/").expect_err("refused").to_string();
        assert!(Question::decode(&e).is_none() && e.contains("known_hosts"), "{e}");
    }
}
