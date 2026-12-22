//! Pulling images from a registry (Docker Hub, ghcr.io, quay.io, your own) without Docker:
//! the image's index, the manifest for this kind of computer, its settings and its layers,
//! each checked against its sha256.

use crate::http::{self, Asked};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const MANIFEST_TYPES: &str = "application/vnd.oci.image.index.v1+json, application/vnd.docker.distribution.manifest.list.v2+json, \
application/vnd.oci.image.manifest.v1+json, application/vnd.docker.distribution.manifest.v2+json";

/// Manifests and settings are small: registries themselves take no manifest above 4 MB.
const MAX_JSON: u64 = 4 << 20;
/// Docker's own limit is 127.
const MAX_LAYERS: usize = 1000;

/// A name like python:3.12, ghcr.io/owner/tool:v1 or node@sha256:...
#[derive(Clone, Debug, PartialEq)]
pub struct Ref {
    /// where it lives: docker.io, ghcr.io, localhost:5000 ...
    pub registry: String,
    pub repo: String,
    pub tag: String,
    pub digest: Option<String>,
}

impl Ref {
    pub fn parse(s: &str) -> Result<Ref, String> {
        let s = s.trim();
        let bad = || format!("{s} is not an image name (try python:3.12, node:22 or ghcr.io/owner/name:tag)");
        if s.is_empty() || s.contains(char::is_whitespace) {
            return Err(bad());
        }
        let (rest, digest) = match s.split_once('@') {
            Some((r, d)) => {
                if !d.starts_with("sha256:") || d.len() != 71 || !d[7..].bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Err(format!("{d} is not a sha256 digest"));
                }
                (r, Some(d.to_ascii_lowercase()))
            }
            None => (s, None),
        };
        let (registry, path) = match rest.split_once('/') {
            Some((first, more)) if first.contains('.') || first.contains(':') || first == "localhost" => (first.to_ascii_lowercase(), more.to_string()),
            _ => ("docker.io".to_string(), rest.to_string()),
        };
        let (repo, tag) = match path.rsplit_once(':') {
            Some((r, t)) if !t.contains('/') => (r.to_string(), t.to_string()),
            _ => (path.clone(), "latest".to_string()),
        };
        let registry = if registry == "index.docker.io" || registry == "registry-1.docker.io" { "docker.io".to_string() } else { registry };
        let repo = if registry == "docker.io" && !repo.contains('/') { format!("library/{repo}") } else { repo };
        let ok_repo = !repo.is_empty()
            && repo.split('/').all(|c| !c.is_empty() && c.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b)));
        let ok_tag = !tag.is_empty() && tag.len() <= 128 && tag.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
        if !ok_repo || !ok_tag || !is_host(&registry) {
            return Err(bad());
        }
        Ok(Ref { registry, repo, tag, digest })
    }

    /// The full name, as stored: docker.io/library/python:3.12
    pub fn full(&self) -> String {
        match &self.digest {
            Some(d) => format!("{}/{}@{d}", self.registry, self.repo),
            None => format!("{}/{}:{}", self.registry, self.repo, self.tag),
        }
    }

    /// The short name people use: python:3.12, ghcr.io/owner/tool:v1
    pub fn short(&self) -> String {
        let name = if self.registry == "docker.io" {
            self.repo.strip_prefix("library/").unwrap_or(&self.repo).to_string()
        } else {
            format!("{}/{}", self.registry, self.repo)
        };
        match &self.digest {
            Some(d) => format!("{name}@{}", &d[..19]),
            None => format!("{name}:{}", self.tag),
        }
    }

    fn reference(&self) -> &str {
        self.digest.as_deref().unwrap_or(&self.tag)
    }
}

/// A host name or address, with a port or without, and nothing else.
fn is_host(s: &str) -> bool {
    let (host, port) = match s.rsplit_once(':') {
        Some((h, p)) if !p.ends_with(']') => (h, Some(p)),
        _ => (s, None),
    };
    let named = match host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        Some(v6) => v6.parse::<std::net::Ipv6Addr>().is_ok(),
        None => !host.is_empty() && host.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)),
    };
    named && port.is_none_or(|p| p.parse::<u16>().is_ok())
}

/// A registry's address for its API.
fn api_base(host: &str) -> String {
    match host {
        "docker.io" => "https://registry-1.docker.io".into(),
        // (this computer only: localhost.example.com is somebody else's)
        h if matches!(h.split(':').next(), Some("localhost" | "127.0.0.1")) => format!("http://{h}"),
        h => format!("https://{h}"),
    }
}

// ------------------------------------------------------------------ logging in

/// Your login for a registry, from Docker's own settings (~/.docker/config.json), if any.
fn credentials(registry: &str) -> Option<(String, String)> {
    let home = crate::image::home();
    let dir = std::env::var_os("DOCKER_CONFIG").map(PathBuf::from).unwrap_or_else(|| home.join(".docker"));
    let cfg: Value = serde_json::from_str(&fs::read_to_string(dir.join("config.json")).ok()?).ok()?;
    let keys: Vec<String> = if registry == "docker.io" {
        vec!["https://index.docker.io/v1/".into(), "index.docker.io".into(), "docker.io".into(), "registry-1.docker.io".into()]
    } else {
        vec![registry.to_string(), format!("https://{registry}"), format!("https://{registry}/v1/"), format!("http://{registry}")]
    };
    // a credential helper (docker-credential-osxkeychain, -desktop, -pass ...)
    let helper = keys
        .iter()
        .find_map(|k| cfg["credHelpers"][k].as_str().map(String::from))
        .or_else(|| cfg["credsStore"].as_str().map(String::from));
    for k in &keys {
        if let Some(a) = cfg["auths"][k]["auth"].as_str() {
            if let Some((u, p)) = crate::unb64(a).ok().and_then(|b| String::from_utf8(b).ok()).and_then(|s| s.split_once(':').map(|(u, p)| (u.to_string(), p.to_string()))) {
                return Some((u, p));
            }
        }
    }
    let helper = helper?;
    for k in &keys {
        let mut c = std::process::Command::new(format!("docker-credential-{helper}"))
            .arg("get")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .ok()?;
        let _ = c.stdin.take()?.write_all(k.as_bytes());
        let out = c.wait_with_output().ok()?;
        if out.status.success() {
            let v: Value = serde_json::from_slice(&out.stdout).ok()?;
            if let (Some(u), Some(s)) = (v["Username"].as_str(), v["Secret"].as_str()) {
                return Some((u.to_string(), s.to_string()));
            }
        }
    }
    None
}

fn challenge_params(h: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let rest = h.split_once(' ').map(|(_, r)| r).unwrap_or("");
    let mut cur = rest;
    while let Some((k, v)) = cur.split_once('=') {
        let k = k.trim().trim_start_matches(',').trim().to_ascii_lowercase();
        let v = v.trim_start();
        let (val, next) = if let Some(q) = v.strip_prefix('"') {
            match q.find('"') {
                Some(i) => (&q[..i], &q[i + 1..]),
                None => (q, ""),
            }
        } else {
            match v.find(',') {
                Some(i) => (&v[..i], &v[i..]),
                None => (v, ""),
            }
        };
        out.insert(k, val.to_string());
        cur = next;
    }
    out
}

/// A session with one registry for one repository: logs in when asked to.
pub struct Session {
    base: String,
    registry: String,
    repo: String,
    asked: Asked,
    auth: Mutex<Option<String>>,
}

impl Session {
    pub fn new(registry: &str, repo: &str, asked: Asked) -> Session {
        Session { base: api_base(registry), registry: registry.into(), repo: repo.into(), asked, auth: Mutex::new(None) }
    }

    fn login(&self, www: &str) -> Result<(), String> {
        let creds = match self.asked {
            Asked::You => credentials(&self.registry),
            Asked::Agent(_) => None,
        };
        if www.to_ascii_lowercase().starts_with("basic") {
            let (u, p) = creds.ok_or_else(|| match self.asked {
                Asked::You => format!("{} needs a login: run docker login {}", self.registry, self.registry),
                Asked::Agent(_) => format!("{} needs a login, and an agent does not get the user's", self.registry),
            })?;
            *self.auth.lock().unwrap() = Some(format!("Basic {}", crate::b64(format!("{u}:{p}").as_bytes())));
            return Ok(());
        }
        let ps = challenge_params(www);
        let realm = ps.get("realm").ok_or("the registry asked for a login it did not explain")?;
        if self.base.starts_with("https://") && !realm.starts_with("https://") {
            return Err(format!("{} wants the login sent without encryption", self.registry));
        }
        let mut url = format!("{realm}{}", if realm.contains('?') { "&" } else { "?" });
        if let Some(s) = ps.get("service") {
            url.push_str(&format!("service={}&", enc(s)));
        }
        url.push_str(&format!("scope={}", enc(&format!("repository:{}:pull", self.repo))));
        let basic = creds.map(|(u, p)| format!("Basic {}", crate::b64(format!("{u}:{p}").as_bytes())));
        let mut hs: Vec<(&str, &str)> = vec![];
        if let Some(b) = &basic {
            hs.push(("Authorization", b));
        }
        let r = http::get(&url, &hs, &self.asked)?;
        let st = r.status;
        let body = String::from_utf8_lossy(&r.bytes(MAX_JSON)?).into_owned();
        if st != 200 {
            return Err(format!("could not log in to {} ({st}): {}", self.registry, body.trim().chars().take(200).collect::<String>()));
        }
        let v: Value = serde_json::from_str(&body).map_err(|e| format!("login answer: {e}"))?;
        let tok = v["token"].as_str().or(v["access_token"].as_str()).ok_or("the registry's login answer had no token")?;
        *self.auth.lock().unwrap() = Some(format!("Bearer {tok}"));
        Ok(())
    }

    /// GET a path of the registry's API, logging in once if it asks.
    pub fn get(&self, path: &str, accept: Option<&str>) -> Result<http::Response, String> {
        let url = format!("{}/v2/{}/{path}", self.base, self.repo);
        for attempt in 0..2 {
            let auth = self.auth.lock().unwrap().clone();
            let mut hs: Vec<(&str, &str)> = vec![];
            if let Some(a) = &auth {
                hs.push(("Authorization", a));
            }
            if let Some(a) = accept {
                hs.push(("Accept", a));
            }
            let r = http::get(&url, &hs, &self.asked)?;
            if r.status == 401 && attempt == 0 {
                let www = r.header("www-authenticate").unwrap_or("").to_string();
                self.login(&www)?;
                continue;
            }
            return Ok(r);
        }
        Err(format!("{} refused the login", self.registry))
    }
}

fn enc(s: &str) -> String {
    let mut o = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            o.push(b as char);
        } else {
            o.push_str(&format!("%{b:02X}"));
        }
    }
    o
}

pub fn sha256_hex(data: &[u8]) -> String {
    hex(ring::digest::digest(&ring::digest::SHA256, data).as_ref())
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

// ------------------------------------------------------------------ the manifest

#[derive(Clone, Debug)]
pub struct Layer {
    pub digest: String,
    pub size: u64,
    pub media_type: String,
}

#[derive(Clone, Debug)]
pub struct Manifest {
    /// the digest of the manifest for this kind of computer (what an image is known by)
    pub digest: String,
    pub config_digest: String,
    pub layers: Vec<Layer>,
    /// where it was found (Docker Hub, or the mirror when Docker Hub was busy)
    pub from: String,
}

fn http_err(what: &str, r: http::Response) -> String {
    let st = r.status;
    let body = String::from_utf8_lossy(&r.bytes(MAX_JSON).unwrap_or_default()).into_owned();
    let msg = serde_json::from_str::<Value>(&body)
        .ok()
        .and_then(|v| v["errors"][0]["message"].as_str().map(String::from))
        .unwrap_or_else(|| body.trim().chars().take(160).collect());
    format!("{what}: {st} {msg}")
}

/// The checksum in a digest (sha256: and 64 hex digits, nothing else: it goes into addresses).
fn sha256_of(digest: &str) -> Result<&str, String> {
    match digest.strip_prefix("sha256:") {
        Some(h) if h.len() == 64 && h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) => Ok(h),
        _ => Err(format!("{}: only sha256 digests are supported", crate::flight::plain(digest))),
    }
}

fn platform_ok(p: &Value) -> bool {
    p["os"] == "linux" && p["architecture"] == crate::image::OCI_ARCH
}

/// Read a manifest (or index) body, checked against the digest it was asked for.
fn fetch_manifest(s: &Session, reference: &str) -> Result<(String, Value, String), String> {
    let r = s.get(&format!("manifests/{reference}"), Some(MANIFEST_TYPES))?;
    if r.status != 200 {
        let st = r.status;
        let e = http_err("manifest", r);
        return Err(if st == 404 { format!("not found ({e})") } else { e });
    }
    let ct = r.header("content-type").unwrap_or("").to_string();
    let body = r.bytes(MAX_JSON)?;
    let digest = format!("sha256:{}", sha256_hex(&body));
    if reference.starts_with("sha256:") && reference != digest {
        return Err(format!("the registry sent a manifest that does not match {reference}"));
    }
    let v: Value = serde_json::from_slice(&body).map_err(|e| format!("manifest: {e}"))?;
    let ct = if ct.is_empty() { v["mediaType"].as_str().unwrap_or("").to_string() } else { ct };
    Ok((digest, v, ct))
}

/// The manifest of `r` for this computer (linux/amd64 or linux/arm64).
pub fn resolve(s: &Session, r: &Ref) -> Result<Manifest, String> {
    let (mut digest, mut v, mut ct) = fetch_manifest(s, r.reference())?;
    if ct.contains("index") || ct.contains("manifest.list") || v["manifests"].is_array() {
        let list = v["manifests"].as_array().cloned().unwrap_or_default();
        let pick = list
            .iter()
            .filter(|m| platform_ok(&m["platform"]))
            .find(|m| crate::image::OCI_ARCH != "arm64" || m["platform"]["variant"].as_str().map(|x| x == "v8").unwrap_or(true))
            .or_else(|| list.iter().find(|m| platform_ok(&m["platform"])));
        let Some(m) = pick else {
            let have: Vec<String> = list
                .iter()
                .filter(|m| m["platform"]["os"] != "unknown")
                .map(|m| format!("{}/{}", m["platform"]["os"].as_str().unwrap_or("?"), m["platform"]["architecture"].as_str().unwrap_or("?")))
                .collect();
            return Err(format!("{} has no version for linux/{} (it has {})", r.short(), crate::image::OCI_ARCH, have.join(", ")));
        };
        let d = m["digest"].as_str().ok_or("index without digests")?.to_string();
        sha256_of(&d)?;
        (digest, v, ct) = fetch_manifest(s, &d)?;
    }
    if ct.contains("v1+prettyjws") || v["schemaVersion"] == 1 {
        return Err(format!("{} uses an old image format (Docker schema 1) that nakedbox does not read", r.short()));
    }
    let config_digest = v["config"]["digest"].as_str().ok_or("manifest without settings")?.to_string();
    let layers = v["layers"].as_array().ok_or("manifest without layers")?;
    if layers.len() > MAX_LAYERS {
        return Err(format!("{} has {} layers, more than any real image", r.short(), layers.len()));
    }
    let layers = layers
        .iter()
        .map(|l| Layer {
            digest: l["digest"].as_str().unwrap_or("").to_string(),
            size: l["size"].as_u64().unwrap_or(0),
            media_type: l["mediaType"].as_str().unwrap_or("application/vnd.oci.image.layer.v1.tar+gzip").to_string(),
        })
        .collect();
    Ok(Manifest { digest, config_digest, layers, from: s.base.clone() })
}

/// Download a blob to `to`, checking its sha256, and stopping once more than `max` bytes came
/// (the size the image promised). `got` counts the bytes as they come.
pub fn blob(s: &Session, digest: &str, max: u64, to: &Path, got: &AtomicU64) -> Result<(), String> {
    let want = sha256_of(digest)?;
    let mut last = String::new();
    for attempt in 0..4 {
        if attempt > 0 {
            std::thread::sleep(Duration::from_millis(500 << attempt));
        }
        let start = got.load(Ordering::Relaxed);
        let res = (|| -> Result<(), String> {
            let mut r = s.get(&format!("blobs/{digest}"), None)?;
            if r.status != 200 {
                return Err(http_err("download", r));
            }
            let tmp = to.with_extension("part");
            let mut f = fs::File::create(&tmp).map_err(|e| format!("{}: {e}", tmp.display()))?;
            let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
            let mut buf = vec![0u8; 256 << 10];
            let mut size = 0u64;
            loop {
                let n = r.read(&mut buf).map_err(|e| format!("download: {e}"))?;
                if n == 0 {
                    break;
                }
                size += n as u64;
                if size > max {
                    let _ = fs::remove_file(&tmp);
                    return Err(format!("{digest} is bigger than the image said ({max} bytes)"));
                }
                ctx.update(&buf[..n]);
                f.write_all(&buf[..n]).map_err(|e| format!("{}: {e}", tmp.display()))?;
                got.fetch_add(n as u64, Ordering::Relaxed);
            }
            drop(f);
            let have = hex(ctx.finish().as_ref());
            if have != want {
                let _ = fs::remove_file(&tmp);
                return Err(format!("{digest} arrived damaged (its sha256 is {have})"));
            }
            fs::rename(&tmp, to).map_err(|e| e.to_string())
        })();
        match res {
            Ok(()) => return Ok(()),
            Err(e) => {
                // start the count again for this blob
                let now = got.load(Ordering::Relaxed);
                got.fetch_sub(now.saturating_sub(start), Ordering::Relaxed);
                last = e;
            }
        }
    }
    Err(last)
}

/// Where to try: the registry itself; for Docker Hub also Google's copy of it (mirror.gcr.io),
/// which has no pull limit. NAKEDBOX_MIRROR=host puts your own Docker Hub mirror first.
pub fn sessions(r: &Ref, asked: &Asked) -> Vec<Session> {
    let mut v = vec![];
    if r.registry == "docker.io" {
        if let Ok(m) = std::env::var("NAKEDBOX_MIRROR") {
            let m = m.trim().trim_start_matches("https://").trim_end_matches('/').to_string();
            if !m.is_empty() {
                // (you chose this one, so an agent's downloads may use it, wherever it is)
                let asked = match asked {
                    Asked::Agent(allow) => Asked::Agent([&allow[..], std::slice::from_ref(&m)].concat()),
                    Asked::You => Asked::You,
                };
                v.push(Session::new(&m, &r.repo, asked));
            }
        }
        v.push(Session::new("docker.io", &r.repo, asked.clone()));
        v.push(Session::new("mirror.gcr.io", &r.repo, asked.clone()));
    } else {
        v.push(Session::new(&r.registry, &r.repo, asked.clone()));
    }
    v
}

/// The first place that has the image (Docker Hub may say "too many pulls": then its mirror).
pub fn resolve_any(r: &Ref, asked: &Asked) -> Result<(Arc<Session>, Manifest), String> {
    let mut errs = vec![];
    for s in sessions(r, asked) {
        match resolve(&s, r) {
            Ok(m) => return Ok((Arc::new(s), m)),
            Err(e) => errs.push(format!("{}: {e}", s.registry)),
        }
    }
    let all = errs.join("; ");
    if let Asked::Agent(_) = asked {
        return Err(format!("could not get {}: {all}. (An agent gets images that anyone can download. The user can get others with: nakedbox pull {})", r.short(), r.full()));
    }
    if all.contains("429") || all.to_ascii_lowercase().contains("toomanyrequests") {
        return Err(format!("Docker Hub limits pulls without a login ({all}). Log in with docker login, or try again later"));
    }
    Err(format!("could not get {}: {all}", r.short()))
}

/// The image's settings (environment, working folder, user, command).
pub fn config(s: &Session, m: &Manifest, dir: &Path) -> Result<Value, String> {
    let p = dir.join("config.json");
    blob(s, &m.config_digest, MAX_JSON, &p, &AtomicU64::new(0))?;
    let v: Value = serde_json::from_slice(&fs::read(&p).map_err(|e| e.to_string())?).map_err(|e| format!("image settings: {e}"))?;
    let _ = fs::remove_file(&p);
    if let Some(a) = v["architecture"].as_str() {
        if a != crate::image::OCI_ARCH {
            return Err(format!("this image is for {a} computers, and this one is {}", crate::image::OCI_ARCH));
        }
    }
    let c = &v["config"];
    Ok(json!({
        "env": c["Env"].as_array().cloned().unwrap_or_default(),
        "workdir": c["WorkingDir"].as_str().unwrap_or(""),
        "user": c["User"].as_str().unwrap_or(""),
        "cmd": c["Cmd"],
        "entrypoint": c["Entrypoint"],
        "created": v["created"],
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_parse_like_docker() {
        let r = Ref::parse("python:3.12-slim").unwrap();
        assert_eq!((r.registry.as_str(), r.repo.as_str(), r.tag.as_str()), ("docker.io", "library/python", "3.12-slim"));
        assert_eq!(r.short(), "python:3.12-slim");
        assert_eq!(r.full(), "docker.io/library/python:3.12-slim");
        let r = Ref::parse("node").unwrap();
        assert_eq!((r.repo.as_str(), r.tag.as_str()), ("library/node", "latest"));
        let r = Ref::parse("ghcr.io/astral-sh/uv:python3.12-bookworm-slim").unwrap();
        assert_eq!((r.registry.as_str(), r.repo.as_str(), r.tag.as_str()), ("ghcr.io", "astral-sh/uv", "python3.12-bookworm-slim"));
        assert_eq!(r.short(), "ghcr.io/astral-sh/uv:python3.12-bookworm-slim");
        let r = Ref::parse("localhost:5000/team/app").unwrap();
        assert_eq!((r.registry.as_str(), r.repo.as_str(), r.tag.as_str()), ("localhost:5000", "team/app", "latest"));
        assert_eq!(api_base(&r.registry), "http://localhost:5000");
        assert_eq!(api_base("127.0.0.1:5000"), "http://127.0.0.1:5000");
        assert_eq!(api_base("localhost.example.com"), "https://localhost.example.com");
        assert_eq!(api_base("127.0.0.1.example.com:5000"), "https://127.0.0.1.example.com:5000");
        let d = format!("ubuntu@sha256:{}", "a".repeat(64));
        assert_eq!(Ref::parse(&d).unwrap().digest.as_deref(), Some(&*format!("sha256:{}", "a".repeat(64))));
        assert_eq!(Ref::parse("bitnami/redis:7").unwrap().repo, "bitnami/redis");
        assert!(Ref::parse("Python:3").is_err());
        assert!(Ref::parse("py thon").is_err());
        assert!(Ref::parse("ubuntu@sha256:zz").is_err());
        assert_eq!(Ref::parse("[::1]:5000/x").unwrap().registry, "[::1]:5000");
        assert_eq!(Ref::parse("My-Registry.example.com/x").unwrap().registry, "my-registry.example.com");
        for bad in ["evil.com\u{1b}[2J/x", "evil.com?a=./x", "evil.com#./x", "a.b:c/x", "a.b:99999/x", ":5000/x", "[::1/x", "[evil.com]/x", "é.com/x"] {
            assert!(Ref::parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn logins_stay_with_you_and_encrypted() {
        let agent = Session::new("registry.example.com", "x", Asked::Agent(vec![]));
        assert!(agent.login(r#"Basic realm="x""#).unwrap_err().contains("does not get the user's"));
        // an encrypted registry does not get to ask for your login on an open line
        for asked in [Asked::You, Asked::Agent(vec![])] {
            let s = Session::new("registry.example.com", "x", asked);
            assert!(s.login(r#"Bearer realm="http://192.0.2.1/token",service="x""#).unwrap_err().contains("without encryption"));
        }
    }

    #[test]
    fn digests_are_checksums_and_nothing_else() {
        let good = format!("sha256:{}", "0a".repeat(32));
        assert_eq!(sha256_of(&good), Ok(&good[7..]));
        for bad in ["", "sha256:", "sha512:00", "sha256:../../x", &good[..70], &format!("{good} HTTP/1.1\r\nX: y"), &good.to_uppercase()] {
            assert!(sha256_of(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn login_challenges_parse() {
        let p = challenge_params(r#"Bearer realm="https://auth.docker.io/token",service="registry.docker.io",scope="repository:library/python:pull""#);
        assert_eq!(p["realm"], "https://auth.docker.io/token");
        assert_eq!(p["service"], "registry.docker.io");
        assert_eq!(p["scope"], "repository:library/python:pull");
    }
}
