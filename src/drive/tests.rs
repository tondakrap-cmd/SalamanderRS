//! The services are played by a small server on the loopback interface; requests go through
//! the real `curl`.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::Ordering;

use super::http::Curl;
use super::transfer::Listener;
use super::*;
use crate::ops::ConflictAction;
use crate::overwritten;

#[derive(Clone, Default)]
struct File {
    id: String,
    name: String,
    /// Of the parent; "root" for the top.
    parent: String,
    mime: String,
    data: Vec<u8>,
    modified: String,
    trashed: bool,
    /// Grows with each change.
    version: usize,
}

struct Upload {
    file: File,
    replaces: Option<String>,
    data: Vec<u8>,
}

#[derive(Default)]
struct State {
    url: String,
    files: Vec<File>,
    uploads: HashMap<String, Upload>,
    counter: usize,
    tokens: Vec<String>,
    refreshes: usize,
    challenge: String,
    /// The refresh token that is valid now.
    refresh: String,
    requests: Vec<String>,
    /// Answers "too many requests" this many times.
    busy: usize,
    /// Stores only a half of the next part of an upload.
    halves: bool,
    /// Never confirms that an upload is complete.
    unfinished: bool,
    /// Answers with another identity of the drive each time.
    many_drives: bool,
    /// What a file contains right after its next download; the size and the time stay.
    rewrite: Option<&'static str>,
    /// Of the current request.
    if_match: Option<String>,
}

const DIRECTORY: &str = "application/vnd.google-apps.folder";
const TIME: &str = "2024-01-01T00:00:00Z";

type Answer = (u16, Vec<(&'static str, String)>, Vec<u8>);

fn answer(status: u16, value: Value) -> Answer {
    (status, Vec::new(), value.to_string().into_bytes())
}

fn refusal(status: u16, message: &str) -> Answer {
    answer(status, json!({ "error": { "message": message } }))
}

impl State {
    fn add(&mut self, mut file: File) -> File {
        self.counter += 1;
        file.id = format!("id{}", self.counter);
        if file.modified.is_empty() {
            file.modified = TIME.to_owned();
        }
        self.files.push(file.clone());
        file
    }

    fn at(&self, id: &str) -> Option<usize> {
        self.files.iter().position(|file| file.id == id && !file.trashed)
    }

    fn child(&self, parent: &str, name: &str) -> Option<&File> {
        self.files.iter().find(|file| file.parent == parent && file.name.to_lowercase() == name.to_lowercase() && !file.trashed)
    }

    fn content(&mut self, at: usize) -> Answer {
        let (file, rewrite) = (&mut self.files[at], self.rewrite.take());
        let old = file.data.clone();
        if let Some(new) = rewrite {
            assert_eq!(new.len(), old.len());
            file.data = new.into();
            file.version += 1;
        }
        (200, Vec::new(), old)
    }

    /// The id of an item of OneDrive, which is addressed by its path.
    fn resolve(&self, path: &str) -> Option<String> {
        path.split('/').filter(|part| !part.is_empty()).try_fold("root".to_owned(), |parent, name| {
            self.child(&parent, name).map(|file| file.id.clone())
        })
    }

    fn handle(&mut self, method: &str, target: &str, headers: &HashMap<String, String>, body: &[u8]) -> Answer {
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        let path = oauth::decode(&path.replace('+', "%2B"));
        self.requests.push(format!("{method} {path}"));
        let form = |text: &str| -> HashMap<String, String> {
            text.split('&').filter_map(|pair| pair.split_once('=')).map(|(name, value)| (oauth::decode(name), oauth::decode(value))).collect()
        };
        let token = headers.get("authorization").and_then(|value| value.strip_prefix("Bearer "));
        if path.ends_with("/token") {
            return self.token(&form(std::str::from_utf8(body).unwrap()));
        }
        // These addresses must not get the token.
        if let Some(id) = path.strip_prefix("/upload/session/") {
            return if token.is_some() { refusal(400, "token") } else { self.part(method, id, headers, body) };
        }
        if let Some(id) = path.strip_prefix("/data/") {
            let at = self.at(id).unwrap();
            return if token.is_some() { refusal(400, "token") } else { self.content(at) };
        }
        if !token.is_some_and(|token| self.tokens.iter().any(|known| known == token)) {
            return refusal(401, "invalid token");
        }
        if self.busy > 0 {
            self.busy -= 1;
            return (429, vec![("Retry-After", "1".to_owned())], Vec::new());
        }
        let body: Value = if path.ends_with("/content") { Value::Null } else { serde_json::from_slice(body).unwrap_or_default() };
        self.if_match = headers.get("if-match").cloned();
        if let Some(path) = path.strip_prefix("/graph") {
            self.graph(method, path, &form(query), &body)
        } else if let Some(path) = path.strip_prefix("/upload/drive") {
            self.google_upload(method, path, &body)
        } else {
            self.google(method, path.strip_prefix("/drive").unwrap(), &form(query), &body)
        }
    }

    fn token(&mut self, form: &HashMap<String, String>) -> Answer {
        let value = |key: &str| form.get(key).map_or("", String::as_str);
        let known = match value("grant_type") {
            "authorization_code" => value("code") == "the code" && oauth::challenge(value("code_verifier")) == self.challenge,
            "refresh_token" => value("refresh_token") == self.refresh,
            _ => false,
        };
        if !known || value("client_id") != "client" {
            return answer(400, json!({ "error": "invalid_grant", "error_description": "bad" }));
        }
        self.counter += 1;
        let access = format!("access{}", self.counter);
        self.tokens.push(access.clone());
        let mut tokens = json!({ "access_token": access, "expires_in": 3600 });
        if value("grant_type") == "authorization_code" {
            tokens["refresh_token"] = json!(self.refresh);
        } else {
            self.refreshes += 1;
        }
        answer(200, tokens)
    }

    fn part(&mut self, method: &str, id: &str, headers: &HashMap<String, String>, body: &[u8]) -> Answer {
        let Some(upload) = self.uploads.get_mut(id) else { return refusal(404, "no session") };
        if method == "DELETE" {
            self.uploads.remove(id);
            return (204, Vec::new(), Vec::new());
        }
        let (range, total) = headers["content-range"].strip_prefix("bytes ").unwrap().split_once('/').unwrap();
        if let Some((start, end)) = range.split_once('-') {
            assert_eq!(start.parse(), Ok(upload.data.len()));
            assert_eq!(end.parse(), Ok(upload.data.len() + body.len() - 1));
        }
        let taken = if std::mem::take(&mut self.halves) { body.len() / 2 } else { body.len() };
        upload.data.extend_from_slice(&body[..taken]);
        let stored = upload.data.len();
        if stored.to_string() != total || self.unfinished {
            return if id.starts_with('g') {
                answer(202, json!({ "nextExpectedRanges": [format!("{stored}-")] }))
            } else {
                let range = (stored > 0).then(|| ("Range", format!("bytes=0-{}", stored - 1)));
                (308, range.into_iter().collect(), Vec::new())
            };
        }
        let upload = self.uploads.remove(id).unwrap();
        let stored = match upload.replaces.and_then(|id| self.at(&id)) {
            Some(at) => {
                self.files[at].data = upload.data;
                self.files[at].modified = upload.file.modified;
                self.files[at].version += 1;
                at
            }
            None => {
                self.add(File { data: upload.data, ..upload.file });
                self.files.len() - 1
            }
        };
        let file = &self.files[stored];
        answer(201, json!({ "id": file.id, "version": file.version.to_string(), "eTag": State::etag(file) }))
    }

    fn identity(&mut self) -> String {
        self.counter += usize::from(self.many_drives);
        format!("drive{}", if self.many_drives { self.counter } else { 0 })
    }

    fn etag(file: &File) -> String {
        format!("\"{},{}\"", file.id, file.version)
    }

    fn graph_item(file: &File) -> Value {
        let mut item = json!({ "name": file.name, "eTag": State::etag(file), "size": file.data.len(), "fileSystemInfo": { "lastModifiedDateTime": file.modified } });
        item[if file.mime == DIRECTORY { "folder" } else { "file" }] = json!({});
        item
    }

    fn graph(&mut self, method: &str, path: &str, query: &HashMap<String, String>, body: &Value) -> Answer {
        match path {
            "/me" => return answer(200, json!({ "mail": null, "userPrincipalName": "user@example.com" })),
            "/me/drive" => return answer(200, json!({ "id": self.identity(), "quota": { "total": 1000, "remaining": 400 } })),
            _ => {}
        }
        let rest = path.strip_prefix("/me/drive/root").unwrap();
        let (item, facet) = match rest.strip_prefix(':') {
            Some(rest) => rest.rsplit_once(":/").unwrap_or((rest, "")),
            None => ("", rest.trim_start_matches('/')),
        };
        let found = self.resolve(item);
        let (parent, name) = split(item);
        let parent = self.resolve(parent);
        let fails = |body: &Value| body["@microsoft.graph.conflictBehavior"] == "fail";
        match (method, facet) {
            ("GET", "children") => {
                let Some(id) = found else { return refusal(404, "itemNotFound") };
                let all: Vec<Value> = self.files.iter().filter(|file| file.parent == id && !file.trashed).map(State::graph_item).collect();
                let skip: usize = query.get("skip").map_or(0, |skip| skip.parse().unwrap());
                let mut page = json!({ "value": all.iter().skip(skip).take(2).collect::<Vec<_>>() });
                if all.len() > skip + 2 {
                    let path: Vec<String> = path.split('/').map(encode).collect();
                    page["@odata.nextLink"] = json!(format!("{}/graph{}?skip={}", self.url, path.join("/"), skip + 2));
                }
                answer(200, page)
            }
            ("POST", "children") => {
                let (parent, name) = (found.unwrap(), body["name"].as_str().unwrap().to_owned());
                if self.child(&parent, &name).is_some() {
                    return refusal(409, "nameAlreadyExists");
                }
                self.add(File { name, parent, mime: DIRECTORY.to_owned(), ..File::default() });
                answer(201, json!({}))
            }
            ("GET", "content") => match found {
                // The real service also sends the client elsewhere.
                Some(id) => (302, vec![("Location", format!("{}/data/{id}", self.url.replace("127.0.0.1", "localhost")))], Vec::new()),
                None => refusal(404, "itemNotFound"),
            },
            ("PUT", "content") => {
                if found.is_some() && query["@microsoft.graph.conflictBehavior"] == "fail" {
                    return refusal(409, "nameAlreadyExists");
                }
                let at = match found.and_then(|id| self.at(&id)) {
                    Some(at) => {
                        self.files[at].data.clear();
                        self.files[at].version += 1;
                        at
                    }
                    None => {
                        self.add(File { name: name.to_owned(), parent: parent.unwrap(), ..File::default() });
                        self.files.len() - 1
                    }
                };
                answer(201, State::graph_item(&self.files[at]))
            }
            ("POST", "createUploadSession") => {
                if found.is_some() && fails(&body["item"]) {
                    return refusal(409, "nameAlreadyExists");
                }
                self.counter += 1;
                let id = format!("g{}", self.counter);
                let modified = body["item"]["fileSystemInfo"]["lastModifiedDateTime"].as_str().unwrap().to_owned();
                let file = File { name: name.to_owned(), parent: parent.unwrap(), modified, ..File::default() };
                self.uploads.insert(id.clone(), Upload { file, replaces: found, data: Vec::new() });
                answer(200, json!({ "uploadUrl": format!("{}/upload/session/{id}", self.url) }))
            }
            ("GET", "") if item.is_empty() => answer(200, json!({ "id": "id of root", "name": "root", "folder": {} })),
            (_, "") => {
                let Some(at) = found.and_then(|id| self.at(&id)) else { return refusal(404, "itemNotFound") };
                if self.if_match.as_ref().is_some_and(|wanted| *wanted != State::etag(&self.files[at])) {
                    return refusal(412, "preconditionFailed");
                }
                if method == "DELETE" {
                    self.files[at].trashed = true;
                    return (204, Vec::new(), Vec::new());
                }
                if method != "GET" {
                    self.files[at].version += 1;
                }
                if let Some(time) = body["fileSystemInfo"]["lastModifiedDateTime"].as_str() {
                    self.files[at].modified = time.to_owned();
                }
                if let Some(name) = body["name"].as_str() {
                    let target = &body["parentReference"];
                    let parent = match (target["id"].as_str(), target["path"].as_str()) {
                        (Some("id of root"), None) => "root".to_owned(),
                        (None, Some(path)) => match oauth::decode(path).strip_prefix("/drive/root:/") {
                            Some(path) => self.resolve(path).unwrap(),
                            None => return refusal(400, "invalidRequest"),
                        },
                        (None, None) => self.files[at].parent.clone(),
                        _ => return refusal(400, "invalidRequest"),
                    };
                    if self.child(&parent, name).is_some_and(|other| other.id != self.files[at].id) {
                        return refusal(409, "nameAlreadyExists");
                    }
                    self.files[at].name = name.to_owned();
                    self.files[at].parent = parent;
                }
                answer(200, State::graph_item(&self.files[at]))
            }
            _ => refusal(400, "unknown request"),
        }
    }

    fn google(&mut self, method: &str, path: &str, query: &HashMap<String, String>, body: &Value) -> Answer {
        if path == "/about" {
            return answer(200, json!({ "user": { "emailAddress": "user@gmail.com" }, "storageQuota": { "limit": "1000", "usage": "250" } }));
        }
        if path == "/files" && method == "GET" {
            let parent = query["q"].strip_suffix("' in parents and trashed=false").unwrap().strip_prefix('\'').unwrap();
            let all: Vec<Value> = self
                .files
                .iter()
                .filter(|file| file.parent == parent && !file.trashed)
                .map(|file| {
                    let mut item = json!({ "id": file.id, "name": file.name, "mimeType": file.mime, "modifiedTime": file.modified });
                    if !file.mime.starts_with("application/vnd.google-apps.") {
                        item["size"] = json!(file.data.len().to_string());
                    }
                    item
                })
                .collect();
            let skip: usize = query.get("pageToken").map_or(0, |skip| skip.parse().unwrap());
            let mut page = json!({ "files": all.iter().skip(skip).take(2).collect::<Vec<_>>() });
            if all.len() > skip + 2 {
                page["nextPageToken"] = json!((skip + 2).to_string());
            }
            return answer(200, page);
        }
        if path == "/files" {
            let text = |value: &Value| value.as_str().unwrap().to_owned();
            self.add(File { name: text(&body["name"]), parent: text(&body["parents"][0]), mime: text(&body["mimeType"]), ..File::default() });
            return answer(200, json!({}));
        }
        if path == "/files/root" {
            return answer(200, json!({ "id": self.identity() }));
        }
        let (id, facet) = path.strip_prefix("/files/").map(|rest| rest.split_once('/').unwrap_or((rest, ""))).unwrap();
        let Some(at) = self.at(id) else { return refusal(404, "File not found") };
        let file = &mut self.files[at];
        match (method, facet) {
            ("GET", "export") => (200, Vec::new(), format!("exported {}", query["mimeType"]).into_bytes()),
            ("GET", _) if query.contains_key("fields") => {
                let all = json!({
                    "id": file.id, "modifiedTime": file.modified, "size": file.data.len().to_string(),
                    "trashed": false, "version": file.version.to_string(),
                });
                // Only what was asked for, like the real service.
                answer(200, query["fields"].split(',').map(|field| (field.to_owned(), all[field].clone())).collect::<serde_json::Map<_, _>>().into())
            }
            ("GET", _) => self.content(at),
            _ => {
                if let Some(name) = body["name"].as_str() {
                    file.name = name.to_owned();
                }
                if let Some(time) = body["modifiedTime"].as_str() {
                    file.modified = time.to_owned();
                }
                file.version += 1;
                file.trashed = body["trashed"] == true;
                if let Some(parent) = query.get("addParents") {
                    assert_eq!(file.parent, query["removeParents"]);
                    file.parent.clone_from(parent);
                }
                answer(200, json!({}))
            }
        }
    }

    fn google_upload(&mut self, method: &str, path: &str, body: &Value) -> Answer {
        self.counter += 1;
        let session = format!("d{}", self.counter);
        let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
        let file = File { name: text(&body["name"]), parent: text(&body["parents"][0]), modified: text(&body["modifiedTime"]), ..File::default() };
        let replaces = (method == "PATCH").then(|| path.strip_prefix("/files/").unwrap().to_owned());
        self.uploads.insert(session.clone(), Upload { file, replaces, data: Vec::new() });
        (200, vec![("Location", format!("{}/upload/session/{session}", self.url))], Vec::new())
    }
}

pub struct Fake(Arc<Mutex<State>>);

fn serve(stream: TcpStream, state: &Mutex<State>) -> Option<()> {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    let mut parts = line.split(' ');
    let (method, target) = (parts.next()?.to_owned(), parts.next()?.to_owned());
    let mut headers = HashMap::new();
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).ok()?;
        let Some((name, value)) = line.trim_end().split_once(": ") else { break };
        headers.insert(name.to_lowercase(), value.to_owned());
    }
    let mut body = vec![0; headers.get("content-length").map_or(0, |length| length.parse().unwrap())];
    reader.read_exact(&mut body).ok()?;
    let (status, more, data) = state.lock().unwrap().handle(&method, &target, &headers, &body);
    let mut head = format!("HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n", data.len());
    for (name, value) in more {
        head += &format!("{name}: {value}\r\n");
    }
    let stream = reader.get_mut();
    stream.write_all(format!("{head}\r\n").as_bytes()).ok()?;
    stream.write_all(&data).ok()
}

impl Fake {
    pub fn start() -> Fake {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let state = State { url: format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port()), refresh: "refresh".into(), ..State::default() };
        let state = Arc::new(Mutex::new(state));
        let served = Arc::clone(&state);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let state = Arc::clone(&served);
                std::thread::spawn(move || serve(stream, &state));
            }
        });
        Fake(state)
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap()
    }

    pub fn endpoints(&self) -> Endpoints {
        let url = self.state().url.clone();
        Endpoints {
            microsoft_login: format!("{url}/login"),
            graph: format!("{url}/graph"),
            google_auth: format!("{url}/auth"),
            google_token: format!("{url}/google/token"),
            google_drive: format!("{url}/drive"),
            google_upload: format!("{url}/upload/drive"),
        }
    }

    /// Accounts "Práce" in the file `file`, not signed in yet.
    pub fn drives(&self, file: &Path) -> Arc<Drives> {
        let drives = Drives::load(file.to_path_buf(), Arc::new(Curl), Arc::new(Reversed), self.endpoints(), Arc::new(Nobody));
        if drives.accounts().is_empty() {
            for kind in Kind::CLOUD {
                drives.put(None, account(kind, "Práce")).unwrap();
            }
        }
        drives
    }

    /// Plays the browser as well.
    pub fn sign_in(&self, drives: &Arc<Drives>, kind: Kind) {
        let url = drives.start_sign_in(kind, "Práce").unwrap();
        let query: HashMap<String, String> =
            url.split_once('?').unwrap().1.split('&').filter_map(|pair| pair.split_once('=')).map(|(name, value)| (name.to_owned(), oauth::decode(value))).collect();
        assert_eq!((query["code_challenge_method"].as_str(), query["client_id"].as_str()), ("S256", "client"));
        self.state().challenge.clone_from(&query["code_challenge"]);
        let redirect = query["redirect_uri"].clone();
        assert!(redirect.starts_with(if kind == Kind::OneDrive { "http://localhost:" } else { "http://127.0.0.1:" }));
        let state = query["state"].clone();
        let browser = std::thread::spawn(move || {
            let visit = |query: &str| {
                let request = http::Request::new("GET", format!("{redirect}/?{query}"));
                String::from_utf8(http::Http::send(&Curl, &request, None, &AtomicBool::new(false), &mut |_| {}).unwrap().body).unwrap()
            };
            assert!(visit("code=evil&state=wrong").contains("slouží jen k dokončení"));
            assert!(visit(&format!("state={state}&code=the%20code")).contains("Přihlášení dokončeno"));
        });
        drives.finish_sign_in(&AtomicBool::new(false)).unwrap();
        browser.join().unwrap();
    }
}

/// The accounts of the whole test program, both signed in. One test may use each of them.
pub fn shared() -> &'static Arc<Drives> {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let directory = tempfile::tempdir().unwrap().keep();
        let fake = Fake::start();
        let drives = fake.drives(&directory.join("accounts"));
        Kind::CLOUD.iter().for_each(|kind| fake.sign_in(&drives, *kind));
        super::set_global(drives);
    });
    super::global().unwrap()
}

/// Must not be asked.
pub struct Nobody;

impl servers::Prompts for Nobody {
    fn ask(&self, server: &str, question: &servers::Question) -> Option<servers::Answer> {
        panic!("{server}: {question:?}")
    }
}

/// Only shows that the tokens are not stored as they are.
pub struct Reversed;

impl Seal for Reversed {
    fn seal(&self, plain: &[u8]) -> std::result::Result<Vec<u8>, String> {
        Ok(plain.iter().rev().copied().collect())
    }

    fn open(&self, sealed: &[u8]) -> std::result::Result<Vec<u8>, String> {
        self.seal(sealed)
    }
}

fn account(kind: Kind, name: &str) -> Account {
    Account {
        kind,
        name: name.to_owned(),
        client_id: "client".to_owned(),
        client_secret: if kind == Kind::GoogleDrive { "secret".to_owned() } else { String::new() },
        tenant: String::new(),
        user: String::new(),
    }
}

struct Script {
    action: ConflictAction,
    conflicts: Vec<String>,
    /// Cancels when this many bytes of a file are done.
    cancel_at: Option<u64>,
    cancel: Arc<AtomicBool>,
}

impl Listener for Script {
    fn progress(&mut self, _path: &str, done: u64, _total: u64) {
        if self.cancel_at.is_some_and(|limit| done >= limit) {
            self.cancel.store(true, Ordering::Relaxed);
        }
    }

    fn conflict(&mut self, _source: &str, target: &str) -> ConflictAction {
        self.conflicts.push(target.to_owned());
        self.action
    }
}

/// Different answers to conflicts, which are noted.
struct Answers<F: FnMut(&str) -> ConflictAction>(F, Vec<String>);

impl<F: FnMut(&str) -> ConflictAction> Listener for Answers<F> {
    fn progress(&mut self, _path: &str, _done: u64, _total: u64) {}

    fn conflict(&mut self, _source: &str, target: &str) -> ConflictAction {
        self.1.push(target.to_owned());
        (self.0)(target)
    }
}

/// Runs something during a transfer.
struct Meanwhile<F: FnMut(&str, u64)>(F);

impl<F: FnMut(&str, u64)> Listener for Meanwhile<F> {
    fn progress(&mut self, path: &str, done: u64, _total: u64) {
        (self.0)(path, done);
    }

    fn conflict(&mut self, _source: &str, _target: &str) -> ConflictAction {
        panic!("no conflict was expected")
    }
}

struct Test {
    fake: Fake,
    drives: Arc<Drives>,
    temp: tempfile::TempDir,
    root: String,
}

impl Test {
    fn new(kind: Kind) -> Test {
        let (fake, temp) = (Fake::start(), tempfile::tempdir().unwrap());
        let drives = fake.drives(&temp.path().join("accounts"));
        fake.sign_in(&drives, kind);
        Test { fake, drives, temp, root: format!("{}://Práce", kind.key()) }
    }

    fn dir(&self, name: &str) -> PathBuf {
        let path = self.temp.path().join(name);
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn cloud(&self, path: &str) -> PathBuf {
        PathBuf::from(format!("{}{path}", self.root))
    }

    fn run(&self, moving: bool, sources: &[PathBuf], target: &Path, action: ConflictAction) -> (crate::archive::JobResult, Vec<String>) {
        let cancel = Arc::new(AtomicBool::new(false));
        let mut script = Script { action, conflicts: Vec::new(), cancel_at: None, cancel: Arc::clone(&cancel) };
        let result = transfer::run(&self.drives, moving, sources, target, &cancel, &mut script);
        assert!(!result.cancelled);
        (result, script.conflicts)
    }

    /// Moves one item while `body` runs with each progress; returns the only error.
    fn disturbed(&self, source: PathBuf, target: &Path, body: impl FnMut(&str, u64)) -> String {
        let result = transfer::run(&self.drives, true, &[source], target, &AtomicBool::new(false), &mut Meanwhile(body));
        assert_eq!(result.errors.len(), 1, "{:?}", result.errors);
        result.errors[0].error.clone()
    }

    fn ok(&self, moving: bool, sources: &[PathBuf], target: &Path) {
        let (result, conflicts) = self.run(moving, sources, target, ConflictAction::Abort);
        assert!(result.errors.is_empty() && conflicts.is_empty(), "{:?} {conflicts:?}", result.errors);
    }

    fn service(&self) -> Arc<dyn Service> {
        self.drives.service_of(&Place::parse(&self.cloud("")).unwrap()).unwrap()
    }

    fn names(&self, path: &str) -> Vec<String> {
        let mut names: Vec<String> =
            self.service().list(path, &AtomicBool::new(false)).unwrap().into_iter().map(|item| item.name).collect();
        names.sort();
        names
    }

    fn read(&self, path: &str) -> String {
        let directory = tempfile::tempdir_in(self.temp.path()).unwrap();
        self.ok(false, &[self.cloud(path)], directory.path());
        let file = fs::read_dir(directory.path()).unwrap().next().unwrap().unwrap().path();
        fs::read_to_string(file).unwrap()
    }

    /// The same has to work with both services. `size` needs more parts.
    fn scenario(&self, size: usize) {
        assert!(self.names("/").is_empty());
        let (left, right) = (self.dir("left"), self.dir("right"));
        fs::create_dir_all(left.join("tree/sub/deep")).unwrap();
        let big: Vec<u8> = (0..size).map(|at| (at * 31 % 251) as u8).collect();
        for (name, data) in [("a.txt", "alpha".as_bytes()), ("Příliš žluťoučký & #1+%.txt", "kůň".as_bytes()), ("empty", b""), ("sub/deep/big", &big)] {
            fs::write(left.join("tree").join(name), data).unwrap();
        }
        let time = UNIX_EPOCH + Duration::from_secs(1_600_000_000);
        crate::sys::set_times(&left.join("tree/a.txt"), None, Some(time)).unwrap();

        // There and back; more entries than fit on one page of a listing.
        self.ok(false, &[left.join("tree")], &self.cloud(""));
        assert_eq!(self.names("/tree"), ["Příliš žluťoučký & #1+%.txt", "a.txt", "empty", "sub"]);
        let item = self.service().stat("/tree/a.txt", &AtomicBool::new(false)).unwrap().unwrap();
        assert_eq!((item.kind, item.size, item.modified), (ItemKind::File, 5, Some(1_600_000_000)));
        self.ok(false, &[self.cloud("/tree")], &right);
        assert_eq!(fs::read(right.join("tree/sub/deep/big")).unwrap(), big);
        assert_eq!(fs::read_to_string(right.join("tree/Příliš žluťoučký & #1+%.txt")).unwrap(), "kůň");
        assert_eq!(fs::metadata(right.join("tree/empty")).unwrap().len(), 0);
        assert_eq!(fs::metadata(right.join("tree/a.txt")).unwrap().modified().unwrap(), time);
        assert_eq!(fs::read_dir(right.join("tree")).unwrap().count(), 4, "a temporary file was left");

        // Existing files are replaced only when the user says so.
        fs::write(left.join("tree/a.txt"), "changed").unwrap();
        let (_, conflicts) = self.run(false, &[left.join("tree/a.txt")], &self.cloud("/tree"), ConflictAction::Skip);
        assert_eq!(conflicts, [format!("{}/tree/a.txt", self.root)]);
        assert_eq!(self.read("/tree/a.txt"), "alpha");
        let (_, conflicts) = self.run(false, &[left.join("tree")], &self.cloud(""), ConflictAction::OverwriteAll);
        assert_eq!(conflicts.len(), 1);
        assert_eq!(self.read("/tree/a.txt"), "changed");
        for (action, content) in [(ConflictAction::Skip, "alpha"), (ConflictAction::Overwrite, "changed")] {
            let since = overwritten::now();
            let (_, conflicts) = self.run(false, &[self.cloud("/tree/a.txt")], &right.join("tree"), action);
            assert_eq!(conflicts.len(), 1);
            assert_eq!(fs::read_to_string(right.join("tree/a.txt")).unwrap(), content);
            // Ctrl+Z has to know that something else is there.
            assert_eq!(overwritten::since(&overwritten::real(&right.join("tree")), since), action == ConflictAction::Overwrite);
        }

        // A cancelled upload leaves the old file alone and what is moved stays.
        fs::write(left.join("big"), &big).unwrap();
        fs::write(left.join("small"), "small").unwrap();
        self.ok(false, &[left.join("small")], &self.cloud(""));
        fs::rename(left.join("big"), left.join("small")).unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let mut script =
            Script { action: ConflictAction::Overwrite, conflicts: Vec::new(), cancel_at: Some(1), cancel: Arc::clone(&cancel) };
        let result = transfer::run(&self.drives, true, &[left.join("small")], &self.cloud(""), &cancel, &mut script);
        assert!(result.cancelled && left.join("small").exists());
        assert_eq!(self.read("/small"), "small");
        assert!(self.fake.state().uploads.is_empty());

        // Within the account things only get another place.
        let service = self.service();
        let cancel = AtomicBool::new(false);
        service.create_directory("/moved", None, &cancel).unwrap();
        assert!(service.create_directory("/moved", None, &cancel).is_err());
        service.rename("/tree/a.txt", "/tree/c.txt", &cancel).unwrap();
        assert!(service.rename("/tree/empty", "/tree/c.txt", &cancel).is_err());
        self.fake.state().requests.clear();
        self.ok(true, &[self.cloud("/tree/c.txt"), self.cloud("/tree/sub")], &self.cloud("/moved"));
        assert!(!self.fake.state().requests.iter().any(|request| request.contains("upload") || request.contains("data")));
        assert_eq!(self.names("/tree"), ["Příliš žluťoučký & #1+%.txt", "empty"]);
        assert_eq!(self.names("/moved"), ["c.txt", "sub"]);
        for (source, target) in [("/moved", "/moved/sub"), ("/moved/sub", "/moved")] {
            let (result, _) = self.run(true, &[self.cloud(source)], &self.cloud(target), ConflictAction::Abort);
            assert_eq!(result.errors.len(), 1);
        }
        self.ok(true, &[self.cloud("/moved/c.txt")], &self.cloud(""));
        assert_eq!(self.names("/"), ["c.txt", "moved", "small", "tree"]);
        self.ok(true, &[self.cloud("/c.txt")], &self.cloud("/moved"));
        self.ok(false, &[self.cloud("/moved/c.txt")], &self.cloud("/tree"));
        assert_eq!(self.read("/tree/c.txt"), "changed");

        // Moving down and up empties the source, but only when everything has arrived.
        let down = self.dir("down");
        self.ok(true, &[self.cloud("/moved")], &down);
        assert_eq!(self.names("/"), ["small", "tree"]);
        fs::create_dir_all(self.dir("up").join("moved/sub/deep")).unwrap();
        self.ok(false, &[self.dir("up").join("moved")], &self.cloud(""));
        self.ok(false, &[down.join("moved/c.txt")], &self.cloud("/moved"));
        let (result, _) = self.run(true, &[down.join("moved")], &self.cloud(""), ConflictAction::Skip);
        assert!(result.errors.is_empty());
        assert!(down.join("moved/c.txt").exists() && !down.join("moved/sub").exists());

        // Both files stay, there and here, and a copy may be next to its original.
        fs::write(left.join("both.txt"), "one").unwrap();
        self.ok(false, &[left.join("both.txt")], &self.cloud("/tree"));
        fs::write(left.join("both.txt"), "two").unwrap();
        let (result, conflicts) = self.run(false, &[left.join("both.txt")], &self.cloud("/tree"), ConflictAction::KeepBothAll);
        assert!(result.errors.is_empty() && conflicts.len() == 1, "{:?}", result.errors);
        assert_eq!((self.read("/tree/both.txt"), self.read("/tree/both (2).txt")), ("one".into(), "two".into()));
        let (result, _) = self.run(false, &[self.cloud("/tree/both.txt")], &left, ConflictAction::KeepBoth);
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert_eq!(fs::read_to_string(left.join("both.txt")).unwrap(), "two");
        assert_eq!(fs::read_to_string(left.join("both (2).txt")).unwrap(), "one");
        self.ok(false, &[self.cloud("/tree/both.txt")], &self.cloud("/tree"));
        assert_eq!(self.read("/tree/both (3).txt"), "one");
        let before = self.names("/tree");
        self.ok(false, &[self.cloud("/tree")], &self.cloud(""));
        assert_eq!((self.names("/tree"), self.names("/tree (2)")), (before.clone(), before));

        let mut script = Script { action: ConflictAction::Abort, conflicts: Vec::new(), cancel_at: None, cancel: Arc::default() };
        let result = transfer::delete(&self.drives, &[self.cloud("/tree (2)"), self.cloud("/tree"), self.cloud("/moved"), self.cloud("/small")], &cancel, &mut script);
        assert!(result.errors.is_empty());
        assert!(self.names("/").is_empty());
        assert!(service.list("/tree", &cancel).is_err());
        assert!(service.delete("/", None, &cancel).is_err());
    }
}

#[test]
fn onedrive_scenario() {
    let test = Test::new(Kind::OneDrive);
    let place = Place::parse(&test.cloud("")).unwrap();
    assert_eq!(test.drives.space(&place, &AtomicBool::new(false)), Some((400, 1000)));
    assert_eq!(test.drives.accounts()[0].0.user, "user@example.com");
    test.scenario(6 * 1024 * 1024);
    // Names that differ only in case are one file there.
    let left = test.dir("case");
    fs::write(left.join("a"), "1").unwrap();
    test.ok(false, &[left.join("a")], &test.cloud(""));
    fs::write(left.join("A"), "2").unwrap();
    let (_, conflicts) = test.run(false, &[left.join("A")], &test.cloud(""), ConflictAction::Skip);
    assert_eq!(conflicts.len(), 1);
}

#[test]
fn google_drive_scenario() {
    let test = Test::new(Kind::GoogleDrive);
    let place = Place::parse(&test.cloud("")).unwrap();
    assert_eq!(test.drives.space(&place, &AtomicBool::new(false)), Some((750, 1000)));
    assert_eq!(test.drives.accounts()[1].0.user, "user@gmail.com");
    test.scenario(9 * 1024 * 1024);
    assert!(test.fake.state().files.iter().all(|file| file.trashed || file.parent != "root"));
}

#[test]
fn sets_times_in_the_cloud() {
    for kind in Kind::CLOUD {
        let test = Test::new(kind);
        let file = test.dir("times").join("a");
        fs::write(&file, "a").unwrap();
        test.ok(false, &[file], &test.cloud(""));
        let (service, cancel) = (test.service(), AtomicBool::new(false));
        service.set_attributes("/a", None, Some(1_000_000_000), &cancel).unwrap();
        assert_eq!(service.stat("/a", &cancel).unwrap().unwrap().modified, Some(1_000_000_000));
        assert!(service.set_attributes("/a", Some(0o600), None, &cancel).is_err());
    }
}

#[test]
fn google_documents_and_equal_names() {
    let test = Test::new(Kind::GoogleDrive);
    let add = |name: &str, mime: &str, data: &str| {
        let file = File { name: name.into(), mime: mime.into(), parent: "root".into(), data: data.into(), ..File::default() };
        test.fake.state().add(file);
    };
    add("Zpráva", "application/vnd.google-apps.document", "");
    add("same.txt", "text/plain", "one");
    add("same.txt", "text/plain", "two");
    add("Formulář", "application/vnd.google-apps.form", "");
    add("a/b", "text/plain", "slash");
    assert_eq!(test.names("/"), ["Formulář", "Zpráva.docx", "a_b", "same (2).txt", "same.txt"]);
    assert!(test.read("/Zpráva.docx").contains("wordprocessingml"));
    assert_eq!(test.read("/same (2).txt"), "two");
    assert_eq!(test.read("/a_b"), "slash");
    let cancel = AtomicBool::new(false);
    let converted = |path: &str| test.service().is_converted(path, &cancel).unwrap();
    assert_eq!((converted("/Zpráva.docx"), converted("/same.txt")), (true, false));
    test.service().rename("/Zpráva.docx", "/Jiná.docx", &cancel).unwrap();
    assert!(test.fake.state().files.iter().any(|file| file.name == "Jiná"));

    // A document must not be replaced by a file, and what cannot be downloaded must stay.
    let left = test.dir("left");
    fs::write(left.join("Jiná.docx"), "file").unwrap();
    let (result, _) = test.run(false, &[left.join("Jiná.docx")], &test.cloud(""), ConflictAction::Overwrite);
    assert!(result.errors[0].error.contains("dokument Google"), "{:?}", result.errors);
    let (result, _) = test.run(true, &[test.cloud("/Formulář")], &left, ConflictAction::Overwrite);
    assert_eq!(result.errors.len(), 1);
    assert!(test.names("/").contains(&"Formulář".to_owned()));
}

#[test]
fn tokens_are_refreshed_and_stored_sealed() {
    let test = Test::new(Kind::OneDrive);
    let file = test.temp.path().join("accounts");
    assert!(!fs::read_to_string(&file).unwrap().contains(&hex(b"refresh")));
    test.fake.state().tokens.clear();
    test.fake.state().busy = 1;
    assert!(test.names("/").is_empty());
    assert_eq!(test.fake.state().refreshes, 1);
    // Another run of the program uses the refreshed token.
    let again = test.fake.drives(&file);
    assert_eq!(again.accounts(), test.drives.accounts());
    again.service(Kind::OneDrive, "Práce").unwrap().list("/", &AtomicBool::new(false)).unwrap();
    assert_eq!(test.fake.state().refreshes, 1);

    again.put(Some("Práce"), account(Kind::OneDrive, "Doma")).unwrap();
    assert!(again.accounts()[0].1, "renaming must not sign out");
    let other = Account { client_id: "another".to_owned(), ..account(Kind::OneDrive, "Doma") };
    again.put(Some("Doma"), other).unwrap();
    assert!(!again.accounts()[0].1);
    assert!(again.service(Kind::OneDrive, "Doma").is_err());
    again.remove(Kind::OneDrive, "Doma").unwrap();
    assert_eq!(test.fake.drives(&file).accounts().len(), 1);
}

#[test]
fn accounts_are_checked_and_sign_in_can_be_cancelled() {
    let (fake, temp) = (Fake::start(), tempfile::tempdir().unwrap());
    let drives = fake.drives(&temp.path().join("accounts"));
    for bad in [
        account(Kind::OneDrive, "práce"),
        account(Kind::OneDrive, "a/b"),
        account(Kind::OneDrive, ""),
        Account { client_id: String::new(), ..account(Kind::OneDrive, "x") },
        Account { client_secret: String::new(), ..account(Kind::GoogleDrive, "x") },
    ] {
        assert!(drives.put(None, bad.clone()).is_err(), "{bad:?}");
    }
    assert!(drives.service(Kind::OneDrive, "Práce").err().unwrap().to_string().contains("není přihlášený"));
    drives.start_sign_in(Kind::OneDrive, "Práce").unwrap();
    assert_eq!(drives.finish_sign_in(&AtomicBool::new(true)), Err(Error::Cancelled));
}

#[test]
fn places_and_encoding() {
    let place = |text: &str| Place::parse(Path::new(text));
    let found = place("onedrive://Můj účet/a/./b//../c/").unwrap();
    assert_eq!((found.kind, found.account.as_str(), found.path.as_str()), (Kind::OneDrive, "Můj účet", "/a/c"));
    assert_eq!(found.text(), "onedrive://Můj účet/a/c");
    assert_eq!(place("gdrive://x").unwrap().path, "/");
    assert_eq!(place("gdrive://x/../..").unwrap().text(), "gdrive://x");
    assert_eq!(place("/storage/onedrive"), None);
    assert_eq!(place("sftp://user@host:22/x"), Some(Place { kind: Kind::Sftp, account: "user@host:22".into(), path: "/x".into() }));
    assert_eq!(place("smb://NAS/x"), Some(Place { kind: Kind::Smb, account: "NAS".into(), path: "/x".into() }));
    assert_eq!(place("ftp://id/x"), None);
    assert_eq!(oauth::decode(&encode("ž +%/")), "ž +%/");
    assert_eq!(oauth::base64(b"\xfb\xff\xfe\x00"), "-__-AA");
    // RFC 7636, appendix B.
    assert_eq!(oauth::challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"), "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
}

#[test]
fn equal_names_keep_belonging_to_the_same_files() {
    let test = Test::new(Kind::GoogleDrive);
    let add = |data: &str| {
        let file = File { name: "same.txt".into(), mime: "text/plain".into(), parent: "root".into(), data: data.into(), ..File::default() };
        test.fake.state().add(file);
    };
    ["1", "2", "3", "4", "5"].into_iter().for_each(add);
    assert_eq!(test.names("/").len(), 5);
    let mut script = Script { action: ConflictAction::Abort, conflicts: Vec::new(), cancel_at: None, cancel: Arc::default() };
    let chosen = [test.cloud("/same.txt"), test.cloud("/same (2).txt")];
    assert!(transfer::delete(&test.drives, &chosen, &AtomicBool::new(false), &mut script).errors.is_empty());
    assert_eq!(test.names("/"), ["same (3).txt", "same (4).txt", "same (5).txt"]);
    let down = test.dir("down");
    test.ok(true, &[test.cloud("/same (3).txt"), test.cloud("/same (4).txt")], &down);
    assert_eq!(fs::read_to_string(down.join("same (3).txt")).unwrap(), "3");
    assert_eq!(fs::read_to_string(down.join("same (4).txt")).unwrap(), "4");
    assert_eq!(test.names("/"), ["same (5).txt"]);
    // The name that is free again goes to a new file.
    add("6");
    assert_eq!(test.names("/"), ["same (5).txt", "same.txt"]);
    assert_eq!((test.read("/same (5).txt"), test.read("/same.txt")), ("5".to_owned(), "6".to_owned()));
}

#[test]
fn new_sign_in_replaces_the_revoked_one() {
    let test = Test::new(Kind::OneDrive);
    let old = test.service();
    {
        let mut state = test.fake.state();
        state.tokens.clear();
        state.refresh = "another".to_owned();
    }
    let cancel = AtomicBool::new(false);
    assert_eq!(old.list("/", &cancel).err(), Some(Error::Status(401, oauth::SIGN_IN_AGAIN.to_owned())));
    test.fake.sign_in(&test.drives, Kind::OneDrive);
    assert!(test.names("/").is_empty());
    // A session from before must not store its tokens over the new ones.
    let tokens = Tokens { refresh: "refresh".to_owned(), ..Tokens::default() };
    let account = test.drives.accounts()[0].0.clone();
    test.drives.set_tokens(&account, &tokens, Some(0)).unwrap();
    assert_eq!(test.drives.entries()[0].tokens.refresh, "another");
}

#[test]
fn uploads_need_a_confirmation() {
    for kind in Kind::CLOUD {
        let test = Test::new(kind);
        let file = test.dir("left").join("file");
        fs::write(&file, "0123456789").unwrap();
        test.fake.state().halves = true;
        test.ok(false, &[file.clone()], &test.cloud(""));
        assert_eq!(test.read("/file"), "0123456789");

        test.fake.state().unfinished = true;
        fs::write(&file, "changed").unwrap();
        let (result, _) = test.run(true, &[file.clone()], &test.cloud(""), ConflictAction::Overwrite);
        assert_eq!(result.errors.len(), 1);
        assert!(file.exists() && test.fake.state().uploads.is_empty());
        assert_eq!(test.read("/file"), "0123456789");
    }
    // An empty file is sent in another way there.
    let test = Test::new(Kind::GoogleDrive);
    test.fake.state().unfinished = true;
    let file = test.dir("left").join("empty");
    fs::write(&file, "").unwrap();
    assert_eq!(test.run(true, &[file.clone()], &test.cloud(""), ConflictAction::Overwrite).0.errors.len(), 1);
    assert!(file.exists());
}

#[test]
fn two_accounts_of_one_drive_do_not_lose_files() {
    for kind in Kind::CLOUD {
        let test = Test::new(kind);
        let file = test.dir("left").join("file");
        fs::write(&file, "data").unwrap();
        test.ok(false, &[file], &test.cloud(""));
        let second = account(kind, "Druhý");
        test.drives.put(None, second.clone()).unwrap();
        let tokens = test.drives.entries().iter().find(|entry| !entry.tokens.refresh.is_empty()).unwrap().tokens.clone();
        test.drives.set_tokens(&second, &tokens, None).unwrap();
        let target = PathBuf::from(second.root());
        let (result, conflicts) = test.run(true, &[test.cloud("/file")], &target, ConflictAction::Overwrite);
        assert!(result.errors[0].error.contains("do stejného úložiště") && conflicts.is_empty(), "{:?}", result.errors);
        assert_eq!(test.read("/file"), "data");

        // Drives of different users exchange files.
        test.fake.state().many_drives = true;
        test.drives.entries().iter_mut().for_each(|entry| entry.service = None);
        test.service().create_directory("/other", None, &AtomicBool::new(false)).unwrap();
        test.ok(true, &[test.cloud("/file")], &target.join("other"));
        assert_eq!((test.names("/"), test.read("/other/file")), (vec!["other".to_owned()], "data".to_owned()));
    }
}

#[test]
fn overwrite_all_asks_before_losing_another_source() {
    for kind in Kind::CLOUD {
        let test = Test::new(kind);
        let left = test.dir("left");
        for name in ["x.txt", "a/x.txt", "b/x.txt", "a/new.txt", "b/new.txt", "a/dir/y.txt", "b/dir/y.txt", "b/dir/z.txt"] {
            fs::create_dir_all(left.join(name).parent().unwrap()).unwrap();
            fs::write(left.join(name), name).unwrap();
        }
        test.ok(false, &[left.join("x.txt")], &test.cloud(""));
        let sources = ["a/x.txt", "b/x.txt", "a/new.txt", "b/new.txt", "a/dir", "b/dir"].map(|name| left.join(name));
        let run = |sources: &[PathBuf], target: &Path| {
            let mut first = true;
            let answers = move |_: &str| if std::mem::take(&mut first) { ConflictAction::OverwriteAll } else { ConflictAction::Skip };
            let mut script = Answers(answers, Vec::new());
            let result = transfer::run(&test.drives, true, sources, target, &AtomicBool::new(false), &mut script);
            assert!(result.errors.is_empty(), "{:?}", result.errors);
            script.1.iter().map(|target| target.rsplit('/').next().unwrap().to_owned()).collect::<Vec<_>>()
        };
        assert_eq!(run(&sources, &test.cloud("")), ["x.txt", "x.txt", "new.txt", "y.txt"]);
        assert_eq!(test.names("/"), ["dir", "new.txt", "x.txt"]);
        for (path, text) in [("/x.txt", "a/x.txt"), ("/new.txt", "a/new.txt"), ("/dir/y.txt", "a/dir/y.txt"), ("/dir/z.txt", "b/dir/z.txt")] {
            assert_eq!(test.read(path), text);
        }
        for name in ["b/x.txt", "b/new.txt", "b/dir/y.txt"] {
            assert_eq!(fs::read_to_string(left.join(name)).unwrap(), name);
        }
        assert!(!left.join("a/x.txt").exists() && !left.join("b/dir/z.txt").exists());

        // The same within the account, where things are only renamed.
        let service = test.service();
        let cancel = AtomicBool::new(false);
        for name in ["/one", "/two", "/target"] {
            service.create_directory(name, None, &cancel).unwrap();
        }
        test.ok(false, &[left.join("b/x.txt")], &test.cloud("/one"));
        test.ok(false, &[left.join("b/x.txt"), left.join("b/new.txt")], &test.cloud("/two"));
        let moved = ["/one/x.txt", "/two/x.txt", "/two/new.txt"].map(|name| test.cloud(name));
        let mut script = Answers(|_: &str| ConflictAction::Skip, Vec::new());
        let result = transfer::run(&test.drives, true, &moved, &test.cloud("/target"), &cancel, &mut script);
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert_eq!((script.1.len(), test.names("/two")), (1, vec!["x.txt".to_owned()]));

        // Confirmed once more, the answer is for all.
        for name in ["c/p", "c/q", "d/p", "d/q"] {
            fs::create_dir_all(left.join(name).parent().unwrap()).unwrap();
            fs::write(left.join(name), name).unwrap();
        }
        let sources = ["c/p", "c/q", "d/p", "d/q"].map(|name| left.join(name));
        let (result, conflicts) = test.run(true, &sources, &test.cloud(""), ConflictAction::OverwriteAll);
        assert!(result.errors.is_empty() && conflicts.len() == 1, "{:?} {conflicts:?}", result.errors);
        assert_eq!((test.read("/p"), test.read("/q")), ("d/p".to_owned(), "d/q".to_owned()));
    }
}

/// A new directory is known to be empty, so nobody asks about each file in it.
#[test]
fn upload_of_a_directory_needs_no_questions_to_the_service() {
    let test = Test::new(Kind::OneDrive);
    let dir = test.dir("left/dir");
    test.names("/");
    let requests = |count: usize| {
        for number in 0..count {
            fs::write(dir.join(number.to_string()), "x").unwrap();
        }
        test.fake.state().requests.clear();
        test.ok(false, &[dir.clone()], &test.cloud(""));
        let requests = test.fake.state().requests.len();
        transfer::delete(&test.drives, &[test.cloud("/dir")], &AtomicBool::new(false), &mut Answers(|_: &str| ConflictAction::Abort, Vec::new()));
        requests
    };
    let (few, more) = (requests(1), requests(5));
    let each = (more - few) / 4;
    assert!(each <= 2, "{each} requests for each file");
}

#[test]
fn moved_file_changed_meanwhile_stays() {
    for kind in Kind::CLOUD {
        let test = Test::new(kind);
        let left = test.dir("left");
        let (file, other) = (left.join("file"), left.join("other"));
        fs::write(&file, vec![1; 9 * 1024 * 1024]).unwrap();
        let mut appended = false;
        let error = test.disturbed(file.clone(), &test.cloud(""), |_, done| {
            if done > 0 && !std::mem::replace(&mut appended, true) {
                fs::OpenOptions::new().append(true).open(&file).unwrap().write_all(b"new").unwrap();
            }
        });
        assert!(error.contains("změnil"), "{error}");
        assert_eq!(fs::metadata(&file).unwrap().len(), 9 * 1024 * 1024 + 3);

        // Another file under the same name, with the same size and time.
        let (first, second) = (left.join("first"), left.join("second"));
        let time = UNIX_EPOCH + Duration::from_secs(1_600_000_000);
        for (path, data) in [(&first, "old"), (&other, "new")] {
            fs::write(path, data).unwrap();
            crate::sys::set_times(path, None, Some(time)).unwrap();
        }
        let error = test.disturbed(first.clone(), &test.cloud(""), |_, done| {
            if done > 0 && other.exists() {
                fs::rename(&first, &second).unwrap();
                fs::rename(&other, &first).unwrap();
            }
        });
        assert!(error.contains("změnil"), "{error}");
        assert_eq!(fs::read_to_string(&first).unwrap(), "new");

        // The same in the cloud.
        let down = test.dir("down");
        let mut calls = 0;
        let error = test.disturbed(test.cloud("/first"), &down, |_, _| {
            calls += 1;
            if calls == 2 {
                let mut state = test.fake.state();
                let file = state.files.iter_mut().find(|file| file.name == "first").unwrap();
                file.data = b"newer".to_vec();
                file.modified = "2025-01-01T00:00:00Z".to_owned();
                file.version += 1;
            }
        });
        assert!(error.contains("změnil"), "{error}");
        assert!(test.names("/").contains(&"first".to_owned()));

        // Only the content is different.
        let down = test.dir("down again");
        test.fake.state().rewrite = Some("third");
        let error = test.disturbed(test.cloud("/first"), &down, |_, _| {});
        assert!(error.contains("změnil"), "{error}");
        assert_eq!(fs::read_to_string(down.join("first")).unwrap(), "newer");
        let state = test.fake.state();
        let file = state.files.iter().find(|file| file.name == "first").unwrap();
        assert_eq!((file.trashed, &file.data[..]), (false, &b"third"[..]));
    }
}

#[test]
fn moved_directory_with_new_content_stays() {
    for kind in Kind::CLOUD {
        let test = Test::new(kind);
        let left = test.dir("left/dir");
        fs::write(left.join("old.txt"), "old").unwrap();
        test.ok(false, &[left], &test.cloud(""));
        let mut added = false;
        let error = test.disturbed(test.cloud("/dir"), &test.dir("down"), |path, _| {
            if path.ends_with("old.txt") && !std::mem::replace(&mut added, true) {
                let mut state = test.fake.state();
                let parent = state.files.iter().find(|file| file.name == "dir").unwrap().id.clone();
                state.add(File { name: "new.txt".into(), parent, data: b"new".to_vec(), ..File::default() });
            }
        });
        assert!(error.contains("přibylo"), "{error}");
        assert_eq!(test.names("/dir"), ["new.txt"]);
        assert_eq!(fs::read_to_string(test.dir("down").join("dir/old.txt")).unwrap(), "old");
    }
}

#[test]
fn downloaded_file_does_not_replace_a_new_one() {
    for kind in Kind::CLOUD {
        let test = Test::new(kind);
        let file = test.dir("left").join("a.txt");
        fs::write(&file, "from cloud").unwrap();
        test.ok(false, &[file], &test.cloud(""));
        let down = test.dir("down");
        let mut calls = 0;
        let error = test.disturbed(test.cloud("/a.txt"), &down, |_, _| {
            calls += 1;
            if calls == 2 {
                fs::write(down.join("a.txt"), "local").unwrap();
            }
        });
        assert_eq!(error, "cíl již existuje");
        assert_eq!(fs::read_to_string(down.join("a.txt")).unwrap(), "local");
        assert_eq!(fs::read_dir(&down).unwrap().count(), 1, "a temporary file was left");
        assert_eq!(test.names("/"), ["a.txt"]);
    }
}

#[test]
fn new_file_is_not_created_twice() {
    let test = Test::new(Kind::GoogleDrive);
    assert!(test.names("/").is_empty());
    test.fake.state().add(File { name: "a.txt".into(), parent: "root".into(), mime: "text/plain".into(), ..File::default() });
    let empty = test.dir("left").join("empty");
    fs::write(&empty, "").unwrap();
    let cancel = AtomicBool::new(false);
    let created = test.service().upload(&empty, "/a.txt", false, None, &mut Control { cancel: &cancel, expected: "", progress: &mut |_| {} });
    assert_eq!(created, Err(Error::Other("cíl již existuje".to_owned())));
    assert_eq!(test.names("/"), ["a.txt"]);
}

#[test]
fn accounts_that_cannot_be_stored_are_not_kept() {
    let (fake, temp) = (Fake::start(), tempfile::tempdir().unwrap());
    let file = temp.path().join("accounts");
    let drives = Drives::load(file.clone(), Arc::new(Curl), Arc::new(Reversed), fake.endpoints(), Arc::new(Nobody));
    let new = account(Kind::OneDrive, "Práce");
    // A file cannot replace a directory.
    fs::create_dir_all(file.join("x")).unwrap();
    assert!(drives.put(None, new.clone()).is_err());
    assert!(drives.accounts().is_empty());
    fs::remove_dir_all(&file).unwrap();
    drives.put(None, new.clone()).unwrap();

    let stored = drives.accounts();
    fs::remove_file(&file).unwrap();
    fs::create_dir_all(file.join("x")).unwrap();
    assert!(drives.put(Some("Práce"), account(Kind::OneDrive, "Doma")).is_err());
    assert!(drives.remove(Kind::OneDrive, "Práce").is_err());
    assert_eq!(drives.accounts(), stored);
    fs::remove_dir_all(&file).unwrap();
    drives.put(Some("Práce"), account(Kind::OneDrive, "Doma")).unwrap();
    drives.remove(Kind::OneDrive, "Doma").unwrap();
    assert!(drives.accounts().is_empty());
}

#[test]
fn upload_does_not_replace_a_newer_file() {
    for kind in Kind::CLOUD {
        let test = Test::new(kind);
        let mime = "text/plain".to_owned();
        test.fake.state().add(File { name: "a.txt".into(), parent: "root".into(), mime, data: b"old".to_vec(), ..File::default() });
        let source = test.dir("left").join("source");
        let cancel = AtomicBool::new(false);
        let expected = test.service().version("/a.txt", &cancel).unwrap();
        // Somebody else changes it between the parts (of 5 or 8 MiB), or before the only one.
        for size in [17 * 1024 * 1024, 3, 0] {
            fs::write(&source, vec![b'x'; size]).unwrap();
            let mut progress = |_| {
                let mut state = test.fake.state();
                let file = state.files.iter_mut().find(|file| file.name == "a.txt").unwrap();
                (file.data, file.version) = (b"new".to_vec(), 7);
            };
            let mut control = Control { cancel: &cancel, expected: &expected, progress: &mut progress };
            let sent = test.service().upload(&source, "/a.txt", true, None, &mut control);
            assert_eq!(sent, Err(Error::Other(VERSION_CHANGED.to_owned())), "{kind:?} {size}");
            assert_eq!(test.fake.state().files.iter().find(|file| file.name == "a.txt").unwrap().data, b"new");
        }
        let expected = test.service().version("/a.txt", &cancel).unwrap();
        let mut control = Control { cancel: &cancel, expected: &expected, progress: &mut |_| {} };
        let version = test.service().upload(&source, "/a.txt", true, None, &mut control).unwrap();
        assert_eq!(version, test.service().version("/a.txt", &cancel).unwrap());
        fs::write(&source, "text").unwrap();
        let mut control = Control { cancel: &cancel, expected: &version, progress: &mut |_| {} };
        let version = test.service().upload(&source, "/a.txt", true, None, &mut control).unwrap();
        assert_eq!(version, test.service().version("/a.txt", &cancel).unwrap());
        assert!(test.fake.state().files.iter().find(|file| file.name == "a.txt").unwrap().data == b"text");
    }
}
