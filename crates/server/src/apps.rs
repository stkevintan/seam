//! Discovery and launching of remote XDG `.desktop` GUI applications.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use seam_proto::AppEntry;

#[derive(Debug, Clone)]
pub struct DesktopApp {
    pub entry: AppEntry,
    pub exec_args: Vec<String>,
    pub working_dir: Option<PathBuf>,
}

/// Standard XDG directories searched in priority order (first occurrence of a desktop ID wins).
fn desktop_search_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(xdg_home) = std::env::var("XDG_DATA_HOME") {
        if !xdg_home.is_empty() {
            dirs.push(PathBuf::from(xdg_home).join("applications"));
        }
    } else if let Ok(home) = std::env::var("HOME") {
        if !home.is_empty() {
            dirs.push(PathBuf::from(home).join(".local/share/applications"));
        }
    }

    let xdg_dirs = std::env::var("XDG_DATA_DIRS")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".to_string());
    for part in xdg_dirs.split(':') {
        if !part.is_empty() {
            dirs.push(PathBuf::from(part).join("applications"));
        }
    }

    for extra in [
        "/var/lib/flatpak/exports/share/applications",
        "/var/lib/snapd/desktop/applications",
    ] {
        let p = PathBuf::from(extra);
        if !dirs.contains(&p) {
            dirs.push(p);
        }
    }
    dirs
}

/// Scan standard XDG `.desktop` directories and return launchable GUI applications sorted by name.
pub fn scan_desktop_apps() -> Vec<DesktopApp> {
    scan_desktop_apps_in_dirs(&desktop_search_dirs())
}

pub fn scan_desktop_apps_in_dirs(dirs: &[PathBuf]) -> Vec<DesktopApp> {
    let mut seen_ids = HashSet::new();
    let mut apps = Vec::new();

    for dir in dirs {
        let Ok(rd) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("desktop") {
                continue;
            }
            let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let id = file_name.to_string();
            if !seen_ids.insert(id.clone()) {
                continue;
            }
            let Ok(content) = std::fs::read_to_string(&path) else {
                continue;
            };
            if let Some(app) = parse_desktop_entry(&id, &content) {
                apps.push(app);
            }
        }
    }

    apps.sort_by(|a, b| {
        a.entry
            .name
            .to_lowercase()
            .cmp(&b.entry.name.to_lowercase())
            .then_with(|| a.entry.id.cmp(&b.entry.id))
    });
    apps
}

/// Parse a single `.desktop` file's `[Desktop Entry]` section into a launchable GUI `DesktopApp`.
pub fn parse_desktop_entry(id: &str, content: &str) -> Option<DesktopApp> {
    let mut in_desktop_entry = false;
    let mut fields: HashMap<String, String> = HashMap::new();

    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            in_desktop_entry = line == "[Desktop Entry]";
            continue;
        }
        if !in_desktop_entry {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            let key = k.trim().to_string();
            let val = v.trim().to_string();
            fields.entry(key).or_insert(val);
        }
    }

    if fields.get("Type").map(|s| s.as_str()) != Some("Application") {
        return None;
    }
    if fields
        .get("NoDisplay")
        .is_some_and(|v| v.eq_ignore_ascii_case("true"))
    {
        return None;
    }
    if fields
        .get("Hidden")
        .is_some_and(|v| v.eq_ignore_ascii_case("true"))
    {
        return None;
    }
    if fields
        .get("Terminal")
        .is_some_and(|v| v.eq_ignore_ascii_case("true"))
    {
        return None;
    }

    let name = fields.get("Name")?.trim().to_string();
    if name.is_empty() {
        return None;
    }
    let exec_raw = fields.get("Exec")?.trim();
    let exec_args = parse_desktop_exec(exec_raw, &name);
    if exec_args.is_empty() {
        return None;
    }

    if let Some(try_exec) = fields.get("TryExec").map(|s| s.trim()).filter(|s| !s.is_empty()) {
        if !executable_exists(try_exec) {
            return None;
        }
    }

    let generic_name = fields
        .get("GenericName")
        .or_else(|| fields.get("Comment"))
        .cloned()
        .unwrap_or_default();
    let categories = fields.get("Categories").cloned().unwrap_or_default();
    let working_dir = fields
        .get("Path")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);

    Some(DesktopApp {
        entry: AppEntry {
            id: id.to_string(),
            name,
            generic_name,
            categories,
        },
        exec_args,
        working_dir,
    })
}

fn executable_exists(bin: &str) -> bool {
    let p = Path::new(bin);
    if p.is_absolute() {
        return p.is_file();
    }
    let Ok(path_var) = std::env::var("PATH") else {
        return true;
    };
    std::env::split_paths(&path_var).any(|dir| dir.join(bin).is_file())
}

/// Tokenize an XDG `Exec=` command line, unquoting strings and stripping `%u/%U/%f/%F/%i/%k` field codes.
pub fn parse_desktop_exec(exec: &str, app_name: &str) -> Vec<String> {
    let mut raw_tokens = Vec::new();
    let mut cur = String::new();
    let mut in_double = false;
    let mut in_single = false;
    let mut chars = exec.chars().peekable();

    while let Some(c) = chars.next() {
        if in_double {
            if c == '\\' {
                if let Some(next) = chars.next() {
                    cur.push(next);
                }
            } else if c == '"' {
                in_double = false;
            } else {
                cur.push(c);
            }
        } else if in_single {
            if c == '\'' {
                in_single = false;
            } else {
                cur.push(c);
            }
        } else {
            match c {
                '"' => in_double = true,
                '\'' => in_single = true,
                '\\' => {
                    if let Some(next) = chars.next() {
                        cur.push(next);
                    }
                }
                c if c.is_whitespace() => {
                    if !cur.is_empty() {
                        raw_tokens.push(std::mem::take(&mut cur));
                    }
                }
                _ => cur.push(c),
            }
        }
    }
    if !cur.is_empty() {
        raw_tokens.push(cur);
    }

    let mut out = Vec::with_capacity(raw_tokens.len());
    for tok in raw_tokens {
        let mut expanded = String::with_capacity(tok.len());
        let mut it = tok.chars().peekable();
        let mut only_dropped_code = true;
        while let Some(c) = it.next() {
            if c == '%' {
                match it.next() {
                    Some('%') => {
                        expanded.push('%');
                        only_dropped_code = false;
                    }
                    Some('c') => {
                        expanded.push_str(app_name);
                        only_dropped_code = false;
                    }
                    // File/URL/icon/deprecated field codes are omitted when launching without arguments.
                    Some('f' | 'F' | 'u' | 'U' | 'd' | 'D' | 'n' | 'N' | 'i' | 'k' | 'v' | 'm') => {}
                    Some(other) => {
                        expanded.push('%');
                        expanded.push(other);
                        only_dropped_code = false;
                    }
                    None => {
                        expanded.push('%');
                        only_dropped_code = false;
                    }
                }
            } else {
                expanded.push(c);
                only_dropped_code = false;
            }
        }
        if !expanded.is_empty() || !only_dropped_code {
            out.push(expanded);
        }
    }
    out
}

/// Spawn a discovered `DesktopApp` detached with the session's display/URL-forwarding environment.
pub fn launch_desktop_app(app: &DesktopApp, env_overrides: &[(&str, String)]) -> Result<(), String> {
    let (program, args) = app
        .exec_args
        .split_first()
        .ok_or_else(|| format!("desktop app '{}' has empty Exec", app.entry.id))?;
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(ref dir) = app.working_dir {
        if dir.is_dir() {
            cmd.current_dir(dir);
        }
    }
    for (k, v) in env_overrides {
        cmd.env(k, v);
    }
    cmd.spawn()
        .map(|_| ())
        .map_err(|e| format!("failed to launch '{}' ({program}): {e}", app.entry.id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_desktop_exec_strips_field_codes_and_unquotes() {
        assert_eq!(
            parse_desktop_exec(r#""/opt/google/chrome/chrome" --new-window %U"#, "Chrome"),
            vec!["/opt/google/chrome/chrome", "--new-window"]
        );
        assert_eq!(
            parse_desktop_exec("firefox --name %c --percent 100%% %u", "Firefox"),
            vec!["firefox", "--name", "Firefox", "--percent", "100%"]
        );
    }

    #[test]
    fn parse_desktop_entry_filters_hidden_and_terminal_apps() {
        let gui = r#"
[Desktop Entry]
Type=Application
Name=Firefox Web Browser
GenericName=Web Browser
Categories=Network;WebBrowser;
Exec=firefox %u
"#;
        let parsed = parse_desktop_entry("firefox.desktop", gui).expect("gui app should parse");
        assert_eq!(parsed.entry.id, "firefox.desktop");
        assert_eq!(parsed.entry.name, "Firefox Web Browser");
        assert_eq!(parsed.exec_args, vec!["firefox"]);

        let hidden = "[Desktop Entry]\nType=Application\nName=Helper\nExec=/bin/true\nNoDisplay=true\n";
        assert!(parse_desktop_entry("helper.desktop", hidden).is_none());

        let term = "[Desktop Entry]\nType=Application\nName=htop\nExec=htop\nTerminal=true\n";
        assert!(parse_desktop_entry("htop.desktop", term).is_none());
    }
}
