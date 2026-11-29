//! Plugins: themes and preset packs that anyone can publish as a GitHub repo.
//!
//! A plugin is a folder (or a GitHub repository) with a `still-plugin.json`:
//!
//! ```json
//! {
//!   "id": "glass",
//!   "name": "Glass",
//!   "version": "1.0.0",
//!   "author": "someone",
//!   "description": "What it does",
//!   "theme": "theme.json",
//!   "presets": ["presets/looks.stillpreset"]
//! }
//! ```
//!
//! Plugins are data only (no code runs), so installing one from a link is
//! safe: Still reads the manifest, then copies the files it names (relative
//! paths inside the plugin, a few MB at most) into `<config>/plugins/<id>`.
//! A theme picks the material Still draws its surfaces with (see `theme.rs`
//! for the format); presets show up in the Presets tab.

use crate::pipeline::Params;
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

pub const MANIFEST: &str = "still-plugin.json";
const MAX_FILE: u64 = 4 * 1024 * 1024;
const MAX_FILES: usize = 64;

#[derive(Clone, Deserialize)]
pub struct Manifest {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub author: String,
    #[serde(default)]
    pub description: String,
    /// a theme file inside the plugin
    #[serde(default)]
    pub theme: Option<String>,
    /// preset files (.stillpreset) inside the plugin
    #[serde(default)]
    pub presets: Vec<String>,
}

impl Manifest {
    fn files(&self) -> Vec<String> {
        self.theme.iter().chain(self.presets.iter()).cloned().collect()
    }

    fn check(&self) -> Result<(), String> {
        let id_ok = !self.id.is_empty()
            && self.id.len() <= 64
            && self.id.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_');
        if !id_ok {
            return Err(format!("the plugin id \"{}\" should be lowercase letters, digits and dashes", self.id));
        }
        if self.name.trim().is_empty() {
            return Err("the plugin has no name".into());
        }
        if self.files().len() > MAX_FILES {
            return Err("the plugin lists too many files".into());
        }
        for f in self.files() {
            safe_rel(&f)?;
        }
        Ok(())
    }
}

/// A path inside the plugin: relative, no `..`, plain characters.
fn safe_rel(p: &str) -> Result<PathBuf, String> {
    let ok = !p.is_empty()
        && !p.starts_with('/')
        && !p.contains('\\')
        && !p.contains(':')
        && p.split('/').all(|seg| !seg.is_empty() && seg != "." && seg != "..")
        && p.chars().all(|c| c.is_ascii_alphanumeric() || "._-/ ".contains(c));
    if ok { Ok(PathBuf::from(p)) } else { Err(format!("\"{p}\" isn't a file inside the plugin")) }
}

#[derive(Clone)]
pub struct Installed {
    pub manifest: Manifest,
    pub dir: PathBuf,
    pub enabled: bool,
    /// where it came from (a GitHub link), for updating
    pub source: Option<String>,
}

impl Installed {
    pub fn has_theme(&self) -> bool {
        self.manifest.theme.is_some()
    }
}

pub fn dir() -> PathBuf {
    crate::io::config_dir().join("plugins")
}

/// Every installed plugin, sorted by name.
pub fn list() -> Vec<Installed> {
    list_in(&dir())
}

fn list_in(root: &Path) -> Vec<Installed> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(root) else { return out };
    for e in rd.flatten() {
        let d = e.path();
        let Ok(text) = std::fs::read_to_string(d.join(MANIFEST)) else { continue };
        let Ok(manifest) = serde_json::from_str::<Manifest>(&text) else { continue };
        if manifest.check().is_err() {
            continue;
        }
        let enabled = !d.join(".disabled").exists();
        let source = std::fs::read_to_string(d.join(".source")).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        out.push(Installed { manifest, dir: d, enabled, source });
    }
    out.sort_by_key(|p| p.manifest.name.to_lowercase());
    out
}

pub fn set_enabled(p: &Installed, on: bool, all: &[Installed]) -> Result<(), String> {
    let marker = p.dir.join(".disabled");
    if on {
        let _ = std::fs::remove_file(&marker);
        // one theme at a time
        if p.has_theme() {
            for other in all.iter().filter(|o| o.has_theme() && o.dir != p.dir && o.enabled) {
                std::fs::write(other.dir.join(".disabled"), b"").map_err(|e| e.to_string())?;
            }
        }
    } else {
        std::fs::write(&marker, b"").map_err(|e| e.to_string())?;
    }
    Ok(())
}

pub fn remove(p: &Installed) -> Result<(), String> {
    remove_in(&dir(), p)
}

fn remove_in(root: &Path, p: &Installed) -> Result<(), String> {
    // only ever delete inside the plugins folder
    if p.dir.parent() != Some(root) {
        return Err("not an installed plugin".into());
    }
    std::fs::remove_dir_all(&p.dir).map_err(|e| e.to_string())
}

// ---------------------------------------------------------------------------
// Installing
// ---------------------------------------------------------------------------

/// "owner/repo", "github.com/owner/repo", "https://github.com/owner/repo(.git)(/tree/branch)".
pub fn parse_github(input: &str) -> Option<(String, String, String)> {
    let s = input.trim().trim_end_matches('/');
    let s = s.strip_prefix("https://").or_else(|| s.strip_prefix("http://")).unwrap_or(s);
    let s = s.strip_prefix("www.").unwrap_or(s);
    let s = s.strip_prefix("github.com/").unwrap_or(s);
    let mut parts = s.split('/');
    let owner = parts.next()?.to_string();
    let repo = parts.next()?.trim_end_matches(".git").to_string();
    let branch = match (parts.next(), parts.next()) {
        (Some("tree"), Some(b)) => b.to_string(),
        (None, _) => "HEAD".to_string(),
        _ => return None,
    };
    let ok = |x: &str| !x.is_empty() && x.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c));
    (ok(&owner) && ok(&repo) && ok(&branch) && owner != "." && repo != ".").then_some((owner, repo, branch))
}

fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(std::time::Duration::from_secs(10))
        .timeout_read(std::time::Duration::from_secs(30))
        .user_agent(&format!("Still/{}", env!("CARGO_PKG_VERSION")))
        .build()
}

fn fetch(agent: &ureq::Agent, url: &str) -> Result<Vec<u8>, String> {
    let resp = agent.get(url).call().map_err(|e| match e {
        ureq::Error::Status(404, _) => "not found".to_string(),
        ureq::Error::Status(code, _) => format!("GitHub answered {code}"),
        ureq::Error::Transport(t) => format!("no connection ({})", t.kind()),
    })?;
    let mut buf = Vec::new();
    use std::io::Read;
    resp.into_reader().take(MAX_FILE + 1).read_to_end(&mut buf).map_err(|e| e.to_string())?;
    if buf.len() as u64 > MAX_FILE {
        return Err(format!("{url} is too big for a plugin file"));
    }
    Ok(buf)
}

/// Download a plugin from a GitHub repository and install it. Returns its name.
pub fn install_github(input: &str) -> Result<String, String> {
    let (owner, repo, branch) = parse_github(input).ok_or("that doesn't look like a GitHub repository link")?;
    let base = format!("https://raw.githubusercontent.com/{owner}/{repo}/{branch}");
    let agent = agent();
    let manifest_bytes = fetch(&agent, &format!("{base}/{MANIFEST}")).map_err(|e| {
        if e == "not found" { format!("{owner}/{repo} has no {MANIFEST}, so it isn't a Still plugin") } else { e }
    })?;
    let manifest = parse_manifest(&manifest_bytes)?;
    let mut files = vec![(MANIFEST.to_string(), manifest_bytes)];
    for f in manifest.files() {
        let data = fetch(&agent, &format!("{base}/{f}")).map_err(|e| format!("{f}: {e}"))?;
        files.push((f, data));
    }
    let source = if branch == "HEAD" { format!("https://github.com/{owner}/{repo}") } else { format!("https://github.com/{owner}/{repo}/tree/{branch}") };
    write_plugin(&dir(), &manifest, files, Some(&source))
}

/// Install a plugin from a folder on disk (one with a still-plugin.json).
pub fn install_folder(folder: &Path) -> Result<String, String> {
    install_folder_into(&dir(), folder)
}

fn install_folder_into(root: &Path, folder: &Path) -> Result<String, String> {
    let read = |rel: &str| -> Result<Vec<u8>, String> {
        let p = folder.join(rel);
        let meta = std::fs::metadata(&p).map_err(|e| format!("{rel}: {e}"))?;
        if meta.len() > MAX_FILE {
            return Err(format!("{rel} is too big for a plugin file"));
        }
        std::fs::read(&p).map_err(|e| format!("{rel}: {e}"))
    };
    let manifest_bytes = read(MANIFEST).map_err(|_| format!("that folder has no {MANIFEST}"))?;
    let manifest = parse_manifest(&manifest_bytes)?;
    let mut files = vec![(MANIFEST.to_string(), manifest_bytes)];
    for f in manifest.files() {
        files.push((f.clone(), read(&f)?));
    }
    write_plugin(root, &manifest, files, None)
}

fn parse_manifest(bytes: &[u8]) -> Result<Manifest, String> {
    let m: Manifest = serde_json::from_slice(bytes).map_err(|e| format!("{MANIFEST} can't be read: {e}"))?;
    m.check()?;
    Ok(m)
}

fn write_plugin(root: &Path, m: &Manifest, files: Vec<(String, Vec<u8>)>, source: Option<&str>) -> Result<String, String> {
    // check everything before anything lands on disk
    if let Some(t) = &m.theme {
        let (_, data) = files.iter().find(|(n, _)| n == t).ok_or("theme file missing")?;
        crate::theme::parse(data)?;
    }
    for p in &m.presets {
        let (_, data) = files.iter().find(|(n, _)| n == p).ok_or("preset file missing")?;
        serde_json::from_slice::<serde_json::Value>(data).map_err(|e| format!("{p}: {e}"))?;
    }
    std::fs::create_dir_all(root).map_err(|e| e.to_string())?;
    let tmp = root.join(format!(".{}.part", m.id));
    let _ = std::fs::remove_dir_all(&tmp);
    for (name, data) in &files {
        let path = tmp.join(safe_rel(name)?);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        std::fs::write(&path, data).map_err(|e| e.to_string())?;
    }
    if let Some(s) = source {
        std::fs::write(tmp.join(".source"), s).map_err(|e| e.to_string())?;
    }
    let dest = root.join(&m.id);
    // an update keeps the plugin switched off if it was
    if dest.join(".disabled").exists() {
        let _ = std::fs::write(tmp.join(".disabled"), b"");
    }
    let _ = std::fs::remove_dir_all(&dest);
    std::fs::rename(&tmp, &dest).map_err(|e| e.to_string())?;
    Ok(m.name.clone())
}

// ---------------------------------------------------------------------------
// What the enabled plugins add
// ---------------------------------------------------------------------------

static THEME: RwLock<Option<Arc<crate::theme::Theme>>> = RwLock::new(None);

/// The theme of the enabled theme plugin, if any.
pub fn theme() -> Option<Arc<crate::theme::Theme>> {
    THEME.read().ok().and_then(|t| t.clone())
}

pub struct Loaded {
    pub looks: Vec<(String, Params)>,
    pub errors: Vec<String>,
}

/// Read what the enabled plugins provide and make their theme current.
pub fn activate(all: &[Installed]) -> Loaded {
    let mut errors = Vec::new();
    let mut theme = None;
    let mut looks = Vec::new();
    for p in all.iter().filter(|p| p.enabled) {
        if let (Some(t), None) = (&p.manifest.theme, &theme) {
            match std::fs::read(p.dir.join(t)).map_err(|e| e.to_string()).and_then(|d| crate::theme::parse(&d)) {
                Ok(t) => theme = Some(Arc::new(t)),
                Err(e) => errors.push(format!("{}: {e}", p.manifest.name)),
            }
        }
        for f in &p.manifest.presets {
            match crate::io::read_looks(&p.dir.join(f)) {
                Ok(l) => looks.extend(l),
                Err(e) => errors.push(format!("{}: {e}", p.manifest.name)),
            }
        }
    }
    if let Ok(mut t) = THEME.write() {
        *t = theme;
    }
    Loaded { looks, errors }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn github_links() {
        let want = Some(("asbestboi".to_string(), "still-glass-theme".to_string(), "HEAD".to_string()));
        assert_eq!(parse_github("https://github.com/asbestboi/still-glass-theme"), want);
        assert_eq!(parse_github("github.com/asbestboi/still-glass-theme.git/"), want);
        assert_eq!(parse_github("asbestboi/still-glass-theme"), want);
        assert_eq!(parse_github("https://github.com/a/b/tree/dev").unwrap().2, "dev");
        assert_eq!(parse_github("https://github.com/a"), None);
        assert_eq!(parse_github("https://github.com/a/b/blob/x"), None);
        assert_eq!(parse_github("https://github.com/a/b?x=../y"), None);
    }

    #[test]
    fn plugin_paths_stay_inside() {
        assert!(safe_rel("presets/a.stillpreset").is_ok());
        for bad in ["../x", "/etc/passwd", "a/../../b", "C:\\x", "a//b", ""] {
            assert!(safe_rel(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn install_from_a_folder() {
        let base = std::env::temp_dir().join(format!("still-plugin-test-{}", std::process::id()));
        let src = base.join("src");
        std::fs::create_dir_all(src.join("presets")).unwrap();
        std::fs::write(src.join(MANIFEST), r#"{"id":"t","name":"T","theme":"theme.json","presets":[]}"#).unwrap();
        std::fs::write(src.join("theme.json"), r#"{"material":"glass"}"#).unwrap();
        let root = base.join("plugins");
        assert_eq!(install_folder_into(&root, &src).unwrap(), "T");
        let all = list_in(&root);
        assert_eq!(all.len(), 1);
        assert!(all[0].enabled && all[0].has_theme());
        set_enabled(&all[0], false, &all).unwrap();
        assert!(!list_in(&root)[0].enabled);
        // a theme file with a typo is refused before anything is written
        std::fs::write(src.join("theme.json"), r#"{"materiel":"glass"}"#).unwrap();
        assert!(install_folder_into(&root, &src).is_err());
        // and nothing outside the plugin is read
        std::fs::write(src.join(MANIFEST), r#"{"id":"t","name":"T","theme":"../secret"}"#).unwrap();
        assert!(install_folder_into(&root, &src).is_err());
        remove_in(&root, &list_in(&root)[0]).unwrap();
        assert!(list_in(&root).is_empty());
        let _ = std::fs::remove_dir_all(&base);
    }
}
