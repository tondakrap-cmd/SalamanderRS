//! OneDrive, personal and for work, through Microsoft Graph.

use std::path::Path;
use std::sync::atomic::AtomicBool;

use serde_json::{json, Value};

use super::http::Request;
use super::oauth::{check, Session};
use super::{format_time, NO_MODE, clean_name, encode, other, parse_time, send_parts, source_info, split};
use super::{Control, Error, Item, ItemKind, Result, Service, Stored, CHANGED};

const FIELDS: &str = "$select=name,size,folder,file,package,lastModifiedDateTime,fileSystemInfo";
/// Has to be a multiple of 320 KiB.
const PART: usize = 16 * 320 * 1024;

pub struct Graph {
    session: Session,
    base: String,
}

fn item_of(value: &Value) -> Option<Item> {
    let kind = if value["folder"].is_object() {
        ItemKind::Directory
    } else if value["file"].is_object() {
        ItemKind::File
    } else {
        ItemKind::Special
    };
    Some(Item {
        name: clean_name(value["name"].as_str()?),
        kind,
        size: if kind == ItemKind::File { value["size"].as_u64().unwrap_or(0) } else { 0 },
        modified: parse_time(&value["fileSystemInfo"]["lastModifiedDateTime"]).or_else(|| parse_time(&value["lastModifiedDateTime"])),
        mode: None,
        link: None,
    })
}

fn with_json(method: &'static str, url: String, body: &Value, send: impl FnOnce(Request) -> Result<Value>) -> Result<Value> {
    let body = body.to_string();
    let mut request = Request::new(method, url);
    request.headers.push(("Content-Type", "application/json".to_owned()));
    send(Request { body: Some(body.as_bytes()), ..request })
}

impl Graph {
    pub fn new(session: Session, base: String) -> Graph {
        Graph { session, base }
    }

    /// Address of an item or of its part `facet`; the root has a form of its own.
    fn url(&self, path: &str, facet: &str) -> String {
        let parts: Vec<String> = path.split('/').filter(|part| !part.is_empty()).map(encode).collect();
        let root = format!("{}/me/drive/root", self.base);
        match (parts.is_empty(), facet.is_empty()) {
            (true, true) => root,
            (true, false) => format!("{root}/{facet}"),
            (false, true) => format!("{root}:/{}", parts.join("/")),
            (false, false) => format!("{root}:/{}:/{facet}", parts.join("/")),
        }
    }

    fn change(&self, method: &'static str, url: String, body: &Value, cancel: &AtomicBool) -> Result<Value> {
        with_json(method, url, body, |request| self.session.json(request, cancel))
    }
}

fn etag(item: &Value) -> Option<String> {
    item["eTag"].as_str().or_else(|| item["@odata.etag"].as_str()).map(str::to_owned)
}

impl Service for Graph {
    fn list(&self, directory: &str, cancel: &AtomicBool) -> Result<Vec<Item>> {
        let mut items = Vec::new();
        let mut url = format!("{}?$top=200&{FIELDS}", self.url(directory, "children"));
        loop {
            let page = self.session.json(Request::new("GET", url), cancel)?;
            items.extend(page["value"].as_array().into_iter().flatten().filter_map(item_of));
            match page["@odata.nextLink"].as_str() {
                Some(next) if self.session.same_service(next, &self.base) => url = next.to_owned(),
                Some(_) => return other("služba poslala nečekanou odpověď"),
                None => return Ok(items),
            }
        }
    }

    fn stat(&self, path: &str, cancel: &AtomicBool) -> Result<Option<Item>> {
        match self.session.json(Request::new("GET", format!("{}?{FIELDS}", self.url(path, ""))), cancel) {
            Ok(value) => Ok(item_of(&value)),
            Err(Error::Status(404, _)) => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn download(&self, path: &str, output: &Path, control: &mut Control) -> Result<()> {
        let request = Request::new("GET", self.url(path, "content"));
        check(&self.session.send(request, true, Some(output), control.cancel, control.progress)?)
    }

    fn upload(&self, source: &Path, path: &str, replace: bool, _: Option<u32>, control: &mut Control) -> Result<String> {
        let (size, modified) = source_info(source)?;
        let behavior = if replace { "replace" } else { "fail" };
        let times = modified.map(|time| json!({ "lastModifiedDateTime": time }));
        if size == 0 {
            // An upload session cannot send an empty file.
            control.check(self, path)?;
            let url = format!("{}?@microsoft.graph.conflictBehavior={behavior}", self.url(path, "content"));
            let request = Request { body: Some(b""), ..Request::new("PUT", url) };
            let version = etag(&self.session.json(request, control.cancel)?).unwrap_or_default();
            let Some(times) = times else { return Ok(version) };
            // Not of a file that somebody else has put there meanwhile.
            let changed = with_json("PATCH", self.url(path, ""), &json!({ "fileSystemInfo": times }), |mut request| {
                if !version.is_empty() {
                    request.headers.push(("If-Match", version.clone()));
                }
                self.session.json(request, control.cancel)
            });
            return match changed {
                Ok(item) => Ok(etag(&item).unwrap_or_default()),
                Err(Error::Status(412, _)) => Ok(version),
                Err(error) => Err(error),
            };
        }
        let mut item = json!({ "@microsoft.graph.conflictBehavior": behavior });
        if let Some(times) = times {
            item["fileSystemInfo"] = times;
        }
        let created = self.change("POST", self.url(path, "createUploadSession"), &json!({ "item": item }), control.cancel)?;
        let Some(url) = created["uploadUrl"].as_str() else { return other("služba poslala nečekanou odpověď") };
        // The file appears only when it is complete. The address carries its own permission
        // and must not get the token.
        let sent = send_parts(source, size, PART, control, |control| control.check(self, path), |data, offset, cancel| {
            let mut request = Request::new("PUT", url);
            request.headers.push(("Content-Range", format!("bytes {offset}-{}/{size}", offset + data.len() as u64 - 1)));
            let response = self.session.send(Request { body: Some(data), ..request }, false, None, cancel, &mut |_| {})?;
            check(&response)?;
            let answer: Value = serde_json::from_slice(&response.body).unwrap_or_default();
            if response.status != 202 {
                return Ok(Stored::Complete(etag(&answer).unwrap_or_default()));
            }
            // The first of the missing ranges, e.g. "100-" or "100-199".
            let next = answer["nextExpectedRanges"][0].as_str().and_then(|range| range.split('-').next()?.parse().ok());
            Ok(Stored::Part(next.unwrap_or(0)))
        });
        if sent.is_err() {
            let _ = self.session.send(Request::new("DELETE", url), false, None, &AtomicBool::new(false), &mut |_| {});
        }
        sent
    }

    fn create_directory(&self, path: &str, _: Option<u32>, cancel: &AtomicBool) -> Result<()> {
        let (parent, name) = split(path);
        let body = json!({ "name": name, "folder": {}, "@microsoft.graph.conflictBehavior": "fail" });
        self.change("POST", self.url(parent, "children"), &body, cancel).map(drop)
    }

    fn version(&self, path: &str, cancel: &AtomicBool) -> Result<String> {
        let item = self.session.json(Request::new("GET", format!("{}?$select=eTag", self.url(path, ""))), cancel)?;
        etag(&item).map_or_else(|| other("služba poslala nečekanou odpověď"), Ok)
    }

    fn delete(&self, path: &str, version: Option<&str>, cancel: &AtomicBool) -> Result<()> {
        if path == "/" {
            return other("celé úložiště nelze smazat");
        }
        let mut request = Request::new("DELETE", self.url(path, ""));
        request.headers.extend(version.map(|version| ("If-Match", version.to_owned())));
        match self.session.json(request, cancel) {
            Err(Error::Status(412, _)) => other(CHANGED),
            result => result.map(drop),
        }
    }

    fn rename(&self, from: &str, to: &str, cancel: &AtomicBool) -> Result<()> {
        let ((old_parent, _), (parent, name)) = (split(from), split(to));
        let mut body = json!({ "name": name, "@microsoft.graph.conflictBehavior": "fail" });
        if parent == "/" && parent != old_parent {
            // The root has to be given by its real id.
            let root = self.session.json(Request::new("GET", format!("{}?$select=id", self.url("/", ""))), cancel)?;
            let Some(id) = root["id"].as_str() else { return other("služba poslala nečekanou odpověď") };
            body["parentReference"] = json!({ "id": id });
        } else if parent != old_parent {
            let parts: Vec<String> = parent.split('/').map(encode).collect();
            body["parentReference"] = json!({ "path": format!("/drive/root:{}", parts.join("/")) });
        }
        self.change("PATCH", self.url(from, ""), &body, cancel).map(drop)
    }

    fn set_attributes(&self, path: &str, mode: Option<u32>, modified: Option<i64>, cancel: &AtomicBool) -> Result<()> {
        if mode.is_some() {
            return other(NO_MODE);
        }
        let Some(modified) = modified.and_then(format_time) else { return Ok(()) };
        let body = json!({ "fileSystemInfo": { "lastModifiedDateTime": modified } });
        self.change("PATCH", self.url(path, ""), &body, cancel).map(drop)
    }

    fn space(&self, _: &str, cancel: &AtomicBool) -> Result<Option<(u64, u64)>> {
        let drive = self.session.json(Request::new("GET", format!("{}/me/drive?$select=quota", self.base)), cancel)?;
        let (free, total) = (drive["quota"]["remaining"].as_u64(), drive["quota"]["total"].as_u64());
        Ok(free.zip(total).filter(|(_, total)| *total > 0))
    }

    fn user(&self, cancel: &AtomicBool) -> Result<String> {
        let url = format!("{}/me?$select=userPrincipalName,mail,displayName", self.base);
        let user = self.session.json(Request::new("GET", url), cancel)?;
        let name = ["mail", "userPrincipalName", "displayName"].iter().find_map(|key| user[key].as_str().filter(|text| !text.is_empty()));
        Ok(name.unwrap_or_default().to_owned())
    }

    fn identity(&self, cancel: &AtomicBool) -> Result<String> {
        self.session.identity(format!("{}/me/drive?$select=id", self.base), cancel)
    }

    fn ignores_case(&self) -> bool {
        true
    }
}
