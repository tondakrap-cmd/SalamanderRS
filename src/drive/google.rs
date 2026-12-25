//! Google Drive. It addresses files by id and allows equal names in one directory, so paths
//! are resolved through remembered listings.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::http::{Header, Request};
use super::oauth::{check, Session};
use super::{format_time, NO_MODE, clean_name, encode, other, parse_time, send_parts, source_info, split};
use super::{Control, Error, Item, ItemKind, Result, Service, Stored, CHANGED};

const DIRECTORY: &str = "application/vnd.google-apps.folder";
const VERSION_FIELDS: &str = "id,version,trashed";
const OWN_TYPES: &str = "application/vnd.google-apps.";
/// Has to be a multiple of 256 KiB.
const PART: usize = 8 * 1024 * 1024;
const CACHE_AGE: Duration = Duration::from_secs(30);

/// Documents of Google are downloaded converted: type, extension, type of the result.
const EXPORTS: [(&str, &str, &str); 4] = [
    ("document", ".docx", "application/vnd.openxmlformats-officedocument.wordprocessingml.document"),
    ("spreadsheet", ".xlsx", "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"),
    ("presentation", ".pptx", "application/vnd.openxmlformats-officedocument.presentationml.presentation"),
    ("drawing", ".pdf", "application/pdf"),
];

fn export_of(mime: &str) -> Option<(&'static str, &'static str)> {
    let own = mime.strip_prefix(OWN_TYPES)?;
    EXPORTS.iter().find(|(kind, ..)| *kind == own).map(|(_, extension, result)| (*extension, *result))
}

#[derive(Clone)]
struct Node {
    id: String,
    mime: String,
    item: Item,
}

type Nodes = Arc<Vec<Node>>;

/// Names given to files, by the id of the directory and of the file, each with the name it was
/// made from. A file keeps its name when another one with the same name goes away; otherwise a
/// job with several of them would continue with a file the user has not chosen.
pub type Aliases = Arc<Mutex<HashMap<String, HashMap<String, (String, String)>>>>;

pub struct Google {
    session: Session,
    base: String,
    upload_base: String,
    /// Directory path and what is in it.
    cache: Mutex<HashMap<String, (Instant, Nodes)>>,
    aliases: Aliases,
}

fn missing() -> Error {
    Error::Status(404, "neexistuje".to_owned())
}

/// `counter` tells apart files with the same name.
fn numbered(name: &str, counter: usize) -> String {
    match name.rfind('.').filter(|dot| *dot > 0) {
        Some(dot) => format!("{} ({counter}){}", &name[..dot], &name[dot..]),
        None => format!("{name} ({counter})"),
    }
}

impl Google {
    pub fn new(session: Session, base: String, upload_base: String, aliases: Aliases) -> Google {
        Google { session, base, upload_base, cache: Mutex::default(), aliases }
    }

    fn cache(&self) -> MutexGuard<'_, HashMap<String, (Instant, Nodes)>> {
        self.cache.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Forgets the listing with `path` and everything under it.
    fn changed(&self, path: &str) {
        let (parent, _) = split(path);
        let below = format!("{path}/");
        self.cache().retain(|directory, _| directory != parent && directory != path && !directory.starts_with(&below));
    }

    fn load(&self, directory: &str, id: &str, cancel: &AtomicBool) -> Result<Nodes> {
        let query = format!("'{}' in parents and trashed=false", id.replace('\\', "\\\\").replace('\'', "\\'"));
        let fields = encode("nextPageToken,files(id,name,mimeType,size,modifiedTime)");
        // The order keeps the numbers of files with the same name.
        let url = format!("{}/files?q={}&pageSize=1000&orderBy=createdTime&fields={fields}", self.base, encode(&query));
        let mut nodes: Vec<Node> = Vec::new();
        let mut page_token = String::new();
        loop {
            let url = if page_token.is_empty() { url.clone() } else { format!("{url}&pageToken={}", encode(&page_token)) };
            let page = self.session.json(Request::new("GET", url), cancel)?;
            for file in page["files"].as_array().into_iter().flatten() {
                let text = |key: &str| file[key].as_str().unwrap_or_default();
                let mime = text("mimeType");
                let export = export_of(mime);
                let wanted = clean_name(text("name")) + export.map_or("", |(extension, _)| extension);
                let kind = if mime == DIRECTORY {
                    ItemKind::Directory
                } else if export.is_some() || !mime.starts_with(OWN_TYPES) {
                    ItemKind::File
                } else {
                    ItemKind::Special
                };
                let size = if kind == ItemKind::File { text("size").parse().unwrap_or(0) } else { 0 };
                let item = Item { name: wanted, kind, size, modified: parse_time(&file["modifiedTime"]), mode: None, link: None };
                nodes.push(Node { id: text("id").to_owned(), mime: mime.to_owned(), item });
            }
            match page["nextPageToken"].as_str() {
                Some(next) if !next.is_empty() => next.clone_into(&mut page_token),
                _ => break,
            }
        }
        self.name_apart(id, &mut nodes);
        let nodes = Arc::new(nodes);
        self.cache().insert(directory.to_owned(), (Instant::now(), Arc::clone(&nodes)));
        Ok(nodes)
    }

    /// Gives different names to files with the same one.
    fn name_apart(&self, directory: &str, nodes: &mut [Node]) {
        let mut aliases = self.aliases.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let known = aliases.remove(directory).unwrap_or_default();
        let kept = |node: &Node| known.get(&node.id).filter(|(wanted, _)| *wanted == node.item.name).map(|(_, name)| name.clone());
        let mut used: std::collections::HashSet<String> = nodes.iter().filter_map(kept).collect();
        let mut named = HashMap::new();
        for node in nodes {
            let wanted = node.item.name.clone();
            if let Some(name) = kept(node) {
                node.item.name = name;
            } else {
                let mut counter = 2;
                while !used.insert(node.item.name.clone()) {
                    node.item.name = numbered(&wanted, counter);
                    counter += 1;
                }
            }
            named.insert(node.id.clone(), (wanted, node.item.name.clone()));
        }
        aliases.insert(directory.to_owned(), named);
    }

    fn children(&self, directory: &str, fresh: bool, cancel: &AtomicBool) -> Result<Nodes> {
        if !fresh {
            if let Some((read, nodes)) = self.cache().get(directory) {
                if read.elapsed() < CACHE_AGE {
                    return Ok(Arc::clone(nodes));
                }
            }
        }
        let node = self.find(directory, cancel)?.ok_or_else(missing)?;
        if node.mime != DIRECTORY {
            return other("není složka");
        }
        self.load(directory, &node.id, cancel)
    }

    fn find(&self, path: &str, cancel: &AtomicBool) -> Result<Option<Node>> {
        if path == "/" {
            let item = Item { name: String::new(), kind: ItemKind::Directory, size: 0, modified: None, mode: None, link: None };
            return Ok(Some(Node { id: "root".to_owned(), mime: DIRECTORY.to_owned(), item }));
        }
        let (parent, name) = split(path);
        match self.children(parent, false, cancel) {
            Ok(nodes) => Ok(nodes.iter().find(|node| node.item.name == name).cloned()),
            Err(Error::Status(404, _)) => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn need(&self, path: &str, cancel: &AtomicBool) -> Result<Node> {
        self.find(path, cancel)?.ok_or_else(missing)
    }

    fn version_of(&self, node: &Node, cancel: &AtomicBool) -> Result<String> {
        let url = format!("{}/files/{}?fields={}", self.base, encode(&node.id), encode(VERSION_FIELDS));
        let file = self.session.json(Request::new("GET", url), cancel)?;
        if file["trashed"] == true {
            return Err(missing());
        }
        version_from(&file).map_or_else(|| other("služba poslala nečekanou odpověď"), Ok)
    }

    fn change(&self, method: &'static str, url: String, body: &Value, cancel: &AtomicBool) -> Result<super::http::Response> {
        let body = body.to_string();
        let mut request = Request::new(method, url);
        request.headers.push(("Content-Type", "application/json".to_owned()));
        let response = self.session.send(Request { body: Some(body.as_bytes()), ..request }, true, None, cancel, &mut |_| {})?;
        check(&response)?;
        Ok(response)
    }
}

/// The size and the time can stay the same when the content changes.
fn version_from(file: &Value) -> Option<String> {
    Some(format!("{} {}", file["id"].as_str()?, file["version"].as_str()?))
}

impl Service for Google {
    fn list(&self, directory: &str, cancel: &AtomicBool) -> Result<Vec<Item>> {
        Ok(self.children(directory, true, cancel)?.iter().map(|node| node.item.clone()).collect())
    }

    fn stat(&self, path: &str, cancel: &AtomicBool) -> Result<Option<Item>> {
        Ok(self.find(path, cancel)?.map(|node| node.item))
    }

    fn download(&self, path: &str, output: &Path, control: &mut Control) -> Result<()> {
        let node = self.need(path, control.cancel)?;
        let file = format!("{}/files/{}", self.base, encode(&node.id));
        let url = match export_of(&node.mime) {
            Some((_, result)) => format!("{file}/export?mimeType={}", encode(result)),
            None if node.item.kind == ItemKind::File => format!("{file}?alt=media"),
            None => return other("tento typ dokumentu Google nejde stáhnout"),
        };
        check(&self.session.send(Request::new("GET", url), true, Some(output), control.cancel, control.progress)?)
    }

    fn upload(&self, source: &Path, path: &str, replace: bool, _: Option<u32>, control: &mut Control) -> Result<String> {
        let (size, modified) = source_info(source)?;
        let (parent, name) = split(path);
        let mut about = json!({});
        if let Some(time) = modified {
            about["modifiedTime"] = json!(time);
        }
        // The service itself would create another file with the same name, so no cache here.
        let existing = self.children(parent, true, control.cancel)?.iter().find(|node| node.item.name == name).cloned();
        let (method, url) = match existing {
            Some(_) if !replace => return other("cíl již existuje"),
            Some(node) if node.item.kind != ItemKind::File => return other("cíl není soubor"),
            Some(node) if node.mime.starts_with(OWN_TYPES) => return other("dokument Google nejde přepsat souborem"),
            Some(node) => ("PATCH", format!("{}/files/{}?uploadType=resumable&fields={}", self.upload_base, encode(&node.id), encode(VERSION_FIELDS))),
            None => {
                about["name"] = json!(name);
                about["parents"] = json!([self.need(parent, control.cancel)?.id]);
                ("POST", format!("{}/files?uploadType=resumable&fields={}", self.upload_base, encode(VERSION_FIELDS)))
            }
        };
        let started = self.change(method, url, &about, control.cancel)?;
        let Some(url) = started.header(Header::Location) else { return other("služba poslala nečekanou odpověď") };
        // The address carries its own permission. The file changes only when it is complete.
        let send = |data: &[u8], range: String, cancel: &AtomicBool| {
            let mut request = Request::new("PUT", url);
            request.headers.push(("Content-Range", range));
            let response = self.session.send(Request { body: Some(data), ..request }, false, None, cancel, &mut |_| {})?;
            // "Resume Incomplete" tells what is stored, e.g. "bytes=0-99"; nothing without the header.
            if response.status == 308 {
                let last = response.header(Header::Range).and_then(|range| range.rsplit_once('-')?.1.trim().parse::<u64>().ok());
                return Ok(Stored::Part(last.map_or(0, |last| last.saturating_add(1))));
            }
            check(&response)?;
            let file: Value = serde_json::from_slice(&response.body).unwrap_or_default();
            Ok(Stored::Complete(version_from(&file).unwrap_or_default()))
        };
        let sent = if size == 0 {
            match control.check(self, path).and_then(|()| send(b"", "bytes */0".to_owned(), control.cancel)) {
                Ok(Stored::Part(_)) => other("služba nepotvrdila přijetí celého souboru"),
                Ok(Stored::Complete(version)) => Ok(version),
                Err(error) => Err(error),
            }
        } else {
            send_parts(source, size, PART, control, |control| control.check(self, path), |data, offset, cancel| {
                send(data, format!("bytes {offset}-{}/{size}", offset + data.len() as u64 - 1), cancel)
            })
        };
        if sent.is_err() {
            let _ = self.session.send(Request::new("DELETE", url), false, None, &AtomicBool::new(false), &mut |_| {});
        }
        self.changed(path);
        sent
    }

    fn create_directory(&self, path: &str, _: Option<u32>, cancel: &AtomicBool) -> Result<()> {
        let (parent, name) = split(path);
        // The service itself would create another one with the same name.
        if self.children(parent, true, cancel)?.iter().any(|node| node.item.name == name) {
            return other("cíl již existuje");
        }
        let about = json!({ "name": name, "mimeType": DIRECTORY, "parents": [self.need(parent, cancel)?.id] });
        self.change("POST", format!("{}/files?fields=id", self.base), &about, cancel)?;
        self.changed(path);
        Ok(())
    }

    fn version(&self, path: &str, cancel: &AtomicBool) -> Result<String> {
        self.version_of(&self.need(path, cancel)?, cancel)
    }

    fn is_converted(&self, path: &str, cancel: &AtomicBool) -> Result<bool> {
        Ok(self.need(path, cancel)?.mime.starts_with(OWN_TYPES))
    }

    fn delete(&self, path: &str, version: Option<&str>, cancel: &AtomicBool) -> Result<()> {
        if path == "/" {
            return other("celé úložiště nelze smazat");
        }
        let node = self.need(path, cancel)?;
        // The service has no conditional requests.
        if let Some(version) = version {
            if self.version_of(&node, cancel)? != version {
                return other(CHANGED);
            }
        }
        let url = format!("{}/files/{}?fields=id", self.base, encode(&node.id));
        self.change("PATCH", url, &json!({ "trashed": true }), cancel)?;
        self.changed(path);
        Ok(())
    }

    fn rename(&self, from: &str, to: &str, cancel: &AtomicBool) -> Result<()> {
        let ((old_parent, _), (parent, name)) = (split(from), split(to));
        let node = self.need(from, cancel)?;
        if self.children(parent, true, cancel)?.iter().any(|other| other.item.name == name && other.id != node.id) {
            return other("cíl již existuje");
        }
        // The extension of a converted document is not a part of its name.
        let extension = export_of(&node.mime).map_or("", |(extension, _)| extension);
        let mut url = format!("{}/files/{}?fields=id", self.base, encode(&node.id));
        if parent != old_parent {
            let (new, old) = (self.need(parent, cancel)?.id, self.need(old_parent, cancel)?.id);
            url += &format!("&addParents={}&removeParents={}", encode(&new), encode(&old));
        }
        self.change("PATCH", url, &json!({ "name": name.strip_suffix(extension).unwrap_or(name) }), cancel)?;
        self.changed(from);
        self.changed(to);
        Ok(())
    }

    fn set_attributes(&self, path: &str, mode: Option<u32>, modified: Option<i64>, cancel: &AtomicBool) -> Result<()> {
        if mode.is_some() {
            return other(NO_MODE);
        }
        let Some(modified) = modified.and_then(format_time) else { return Ok(()) };
        let url = format!("{}/files/{}?fields=id", self.base, encode(&self.need(path, cancel)?.id));
        self.change("PATCH", url, &json!({ "modifiedTime": modified }), cancel)?;
        self.changed(path);
        Ok(())
    }

    fn space(&self, _: &str, cancel: &AtomicBool) -> Result<Option<(u64, u64)>> {
        let url = format!("{}/about?fields={}", self.base, encode("storageQuota(limit,usage)"));
        let quota = &self.session.json(Request::new("GET", url), cancel)?["storageQuota"];
        let number = |key: &str| quota[key].as_str().and_then(|text| text.parse::<u64>().ok());
        Ok(number("limit").map(|limit| (limit.saturating_sub(number("usage").unwrap_or(0)), limit)))
    }

    fn user(&self, cancel: &AtomicBool) -> Result<String> {
        let url = format!("{}/about?fields={}", self.base, encode("user(emailAddress,displayName)"));
        let user = &self.session.json(Request::new("GET", url), cancel)?["user"];
        let name = ["emailAddress", "displayName"].iter().find_map(|key| user[key].as_str().filter(|text| !text.is_empty()));
        Ok(name.unwrap_or_default().to_owned())
    }

    fn identity(&self, cancel: &AtomicBool) -> Result<String> {
        self.session.identity(format!("{}/files/root?fields=id", self.base), cancel)
    }

    fn ignores_case(&self) -> bool {
        false
    }
}
