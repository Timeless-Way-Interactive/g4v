//! Talks to the Git LFS locking API directly over HTTP.
//!
//! `git lfs lock` and `git lfs unlock` take one file per call and each call is a round trip to the server, so g4v runs
//! several at once. But every git-lfs process reads and rewrites the repository's lock cache
//! (`<git dir>/lfs/lockcache.db`) without any locking between processes. Parallel calls interleave their writes and
//! leave the cache unreadable, and from then on every `git lfs lock`/`unlock` in that repository fails with
//! "lock cache initialization ... gob: bad data". Sending the requests ourselves keeps them parallel without touching
//! the cache; one `git lfs locks --verify` afterwards brings the cache up to date.
//!
//! API: <https://github.com/git-lfs/git-lfs/blob/main/docs/api/locking.md>

use serde::Deserialize;
use serde_json::{json, Value};
use std::io::Read;
use std::time::Duration;

const MEDIA_TYPE: &str = "application/vnd.git-lfs+json";

/// A lock as the server reports it.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct ApiLock {
    pub id: String,
    pub path: String,
    #[serde(default)]
    pub owner: Option<ApiOwner>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct ApiOwner {
    #[serde(default)]
    pub name: String,
}

impl ApiLock {
    pub fn owner_name(&self) -> &str {
        self.owner.as_ref().map(|o| o.name.as_str()).unwrap_or("")
    }
}

#[derive(Deserialize)]
struct VerifyPage {
    #[serde(default)]
    ours: Vec<ApiLock>,
    #[serde(default)]
    theirs: Vec<ApiLock>,
    #[serde(default)]
    next_cursor: String,
}

/// The endpoint and auth git-lfs would use, as `git lfs env` reports them.
#[derive(Debug, PartialEq, Eq)]
pub struct Endpoint {
    pub url: String,
    /// git-lfs sends credentials up front (`auth=basic`) rather than waiting to be challenged.
    pub basic_auth: bool,
}

/// Reads the first `Endpoint=<url> (auth=<mode>)` line of `git lfs env`. Only http(s) endpoints are usable here: SSH
/// endpoints need git-lfs's own `git-lfs-authenticate` handshake, so those keep going through the git-lfs CLI.
pub fn parse_endpoint(env: &str) -> Option<Endpoint> {
    let line = env.lines().find_map(|l| l.strip_prefix("Endpoint="))?;
    let (url, rest) = match line.split_once(" (") {
        Some((u, r)) => (u.trim(), r),
        None => (line.trim(), ""),
    };
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return None;
    }
    Some(Endpoint { url: url.trim_end_matches('/').to_string(), basic_auth: rest.contains("auth=basic") })
}

/// `Basic <base64(user:password)>`.
pub fn basic_auth_header(user: &str, password: &str) -> String {
    const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let input = format!("{user}:{password}").into_bytes();
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4 + 6);
    out.push_str("Basic ");
    for chunk in input.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for (i, shift) in [18, 12, 6, 0].into_iter().enumerate() {
            if i <= chunk.len() {
                out.push(ABC[((n >> shift) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

pub struct LfsApi {
    endpoint: String,
    auth: Option<String>,
    /// The current branch (`refs/heads/...`); some servers scope locks by it.
    git_ref: Option<String>,
    agent: ureq::Agent,
}

impl LfsApi {
    pub fn new(endpoint: &str, auth: Option<String>, git_ref: Option<String>) -> LfsApi {
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(20))
            .timeout_read(Duration::from_secs(60))
            .user_agent(concat!("g4v/", env!("CARGO_PKG_VERSION")))
            .build();
        LfsApi { endpoint: endpoint.trim_end_matches('/').to_string(), auth, git_ref, agent }
    }

    fn post(&self, path: &str, body: Value) -> Result<Value, String> {
        let url = format!("{}{}", self.endpoint, path);
        let mut req = self.agent.post(&url).set("Accept", MEDIA_TYPE).set("Content-Type", MEDIA_TYPE);
        if let Some(a) = &self.auth {
            req = req.set("Authorization", a);
        }
        match req.send_string(&body.to_string()) {
            Ok(r) => read_json(r).map_err(|e| format!("Unreadable answer from the LFS server: {e}")),
            Err(ureq::Error::Status(code, r)) => {
                let body = read_json(r).unwrap_or(Value::Null);
                Err(describe_status(code, &body))
            }
            Err(ureq::Error::Transport(t)) => Err(format!("Could not reach the LFS server: {t}")),
        }
    }

    fn with_ref(&self, mut body: Value) -> Value {
        if let Some(r) = &self.git_ref {
            body["ref"] = json!({ "name": r });
        }
        body
    }

    /// Every lock on the server, split into ours and theirs.
    pub fn verify_locks(&self) -> Result<(Vec<ApiLock>, Vec<ApiLock>), String> {
        let (mut ours, mut theirs) = (Vec::new(), Vec::new());
        let mut cursor = String::new();
        // A runaway cursor must not loop forever; 1000 pages of 100 is far beyond any real repository.
        for _ in 0..1000 {
            let mut body = json!({ "limit": 100 });
            if !cursor.is_empty() {
                body["cursor"] = json!(cursor);
            }
            let page: VerifyPage = serde_json::from_value(self.post("/locks/verify", self.with_ref(body))?)
                .map_err(|e| format!("Unreadable lock list from the LFS server: {e}"))?;
            ours.extend(page.ours);
            theirs.extend(page.theirs);
            if page.next_cursor.is_empty() {
                return Ok((ours, theirs));
            }
            cursor = page.next_cursor;
        }
        Err("The LFS server kept returning more lock pages".into())
    }

    /// Locks `path` (repository-relative, forward slashes).
    pub fn lock(&self, path: &str) -> Result<ApiLock, String> {
        let v = self.post("/locks", self.with_ref(json!({ "path": path })))?;
        serde_json::from_value(v.get("lock").cloned().unwrap_or(Value::Null))
            .map_err(|e| format!("Unreadable answer from the LFS server: {e}"))
    }

    /// Releases the lock with `id`. `force` breaks someone else's lock (needs admin rights on the server).
    pub fn unlock(&self, id: &str, force: bool) -> Result<(), String> {
        let id: String = id
            .bytes()
            .map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") })
            .collect();
        self.post(&format!("/locks/{id}/unlock"), self.with_ref(json!({ "force": force }))).map(|_| ())
    }
}

fn read_json(r: ureq::Response) -> Result<Value, String> {
    let mut s = String::new();
    r.into_reader().take(32 << 20).read_to_string(&mut s).map_err(|e| e.to_string())?;
    if s.trim().is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_str(&s).map_err(|e| e.to_string())
}

fn describe_status(code: u16, body: &Value) -> String {
    let message = body.get("message").and_then(Value::as_str).unwrap_or("").trim();
    match code {
        409 => {
            let owner = body.pointer("/lock/owner/name").and_then(Value::as_str).unwrap_or("");
            if owner.is_empty() {
                "Already locked".into()
            } else {
                format!("Already locked by {owner}")
            }
        }
        401 => "The LFS server refused your credentials. Sign in again with any fetch or push and retry.".into(),
        403 if message.is_empty() => "The LFS server did not allow this (you may need admin rights to break locks).".into(),
        404 if message.is_empty() => "The LFS server does not support file locking for this repository.".into(),
        _ if message.is_empty() => format!("The LFS server answered HTTP {code}"),
        _ => format!("{message} (HTTP {code})"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    #[test]
    fn parses_env_endpoints() {
        let env = "git-lfs/3.7.1\n\nEndpoint=https://github.com/o/r.git/info/lfs (auth=basic)\nEndpoint (upstream)=https://x (auth=none)\n";
        assert_eq!(parse_endpoint(env), Some(Endpoint { url: "https://github.com/o/r.git/info/lfs".into(), basic_auth: true }));
        assert!(!parse_endpoint("Endpoint=http://127.0.0.1:9/x/ (auth=none)").unwrap().basic_auth);
        assert_eq!(parse_endpoint("Endpoint=ssh://git@host/r.git (auth=none)"), None);
        assert_eq!(parse_endpoint("nothing here"), None);
    }

    #[test]
    fn encodes_basic_auth() {
        assert_eq!(basic_auth_header("Aladdin", "open sesame"), "Basic QWxhZGRpbjpvcGVuIHNlc2FtZQ==");
        assert_eq!(basic_auth_header("a", "b"), "Basic YTpi");
        assert_eq!(basic_auth_header("ab", "c"), "Basic YWI6Yw==");
    }

    /// A minimal in-memory LFS locking server.
    fn serve() -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/info/lfs", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            let mut locks: Vec<(String, String, String)> = vec![("7".into(), "theirs.psd".into(), "bob".into())];
            let mut next = 100;
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut first = String::new();
                reader.read_line(&mut first).unwrap();
                let mut len = 0;
                let mut auth = String::new();
                loop {
                    let mut h = String::new();
                    reader.read_line(&mut h).unwrap();
                    if h.trim().is_empty() {
                        break;
                    }
                    let lower = h.to_ascii_lowercase();
                    if let Some(v) = lower.strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap();
                    }
                    if lower.starts_with("authorization:") {
                        auth = h["authorization:".len()..].trim().to_string();
                    }
                }
                let mut body = vec![0; len];
                reader.read_exact(&mut body).unwrap();
                let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                let path = first.split_whitespace().nth(1).unwrap_or("").to_string();
                log.lock().unwrap().push(format!("{path} {auth} {body}"));
                let (code, resp) = if auth != "Basic bWU6cHc=" {
                    (401, json!({ "message": "auth" }))
                } else if path == "/info/lfs/locks/verify" {
                    let view = |o: bool| -> Vec<Value> {
                        locks
                            .iter()
                            .filter(|l| (l.2 == "me") == o)
                            .map(|l| json!({ "id": l.0, "path": l.1, "owner": { "name": l.2 } }))
                            .collect()
                    };
                    (200, json!({ "ours": view(true), "theirs": view(false), "next_cursor": "" }))
                } else if path == "/info/lfs/locks" {
                    let p = body["path"].as_str().unwrap().to_string();
                    if let Some(l) = locks.iter().find(|l| l.1 == p) {
                        (409, json!({ "lock": { "id": l.0, "path": l.1, "owner": { "name": l.2 } }, "message": "already created lock" }))
                    } else {
                        next += 1;
                        locks.push((next.to_string(), p.clone(), "me".into()));
                        (201, json!({ "lock": { "id": next.to_string(), "path": p, "owner": { "name": "me" } } }))
                    }
                } else if let Some(id) = path.strip_prefix("/info/lfs/locks/").and_then(|p| p.strip_suffix("/unlock")) {
                    match locks.iter().position(|l| l.0 == id) {
                        Some(i) if locks[i].2 == "me" || body["force"] == json!(true) => {
                            let l = locks.remove(i);
                            (200, json!({ "lock": { "id": l.0, "path": l.1 } }))
                        }
                        Some(_) => (403, json!({ "message": "lock owned by someone else" })),
                        None => (404, json!({ "message": "not found" })),
                    }
                } else {
                    (404, Value::Null)
                };
                let text = resp.to_string();
                let _ = write!(
                    stream,
                    "HTTP/1.1 {code} X\r\nContent-Type: {MEDIA_TYPE}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
                    text.len()
                );
            }
        });
        (url, seen)
    }

    #[test]
    fn locks_and_unlocks_against_a_server() {
        let (url, seen) = serve();
        let api = LfsApi::new(&url, Some(basic_auth_header("me", "pw")), Some("refs/heads/main".into()));

        let l = api.lock("Content/a.uasset").unwrap();
        assert_eq!(l.path, "Content/a.uasset");
        assert_eq!(api.lock("theirs.psd").unwrap_err(), "Already locked by bob");

        let (ours, theirs) = api.verify_locks().unwrap();
        assert_eq!(ours.iter().map(|l| l.path.as_str()).collect::<Vec<_>>(), ["Content/a.uasset"]);
        assert_eq!(theirs[0].owner_name(), "bob");

        api.unlock(&l.id, false).unwrap();
        assert!(api.unlock("7", false).unwrap_err().contains("owned by someone else"));
        api.unlock("7", true).unwrap();
        let (ours, theirs) = api.verify_locks().unwrap();
        assert!(ours.is_empty() && theirs.is_empty());

        assert!(seen.lock().unwrap()[0].contains("\"ref\":{\"name\":\"refs/heads/main\"}"));

        let anon = LfsApi::new(&url, None, None);
        assert!(anon.verify_locks().unwrap_err().contains("refused your credentials"));
    }
}
