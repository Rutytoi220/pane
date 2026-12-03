//! Persistent MRU store for `recent_hosts.json` used by zero-argument `pane`
//! and the HUD `Hosts` switcher.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const MAX_RECENT_HOSTS: usize = 15;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecentHost {
    pub target: String,
    pub last_used_epoch: u64,
    pub monitor: Option<String>,
}

pub fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Resolve `~/.local/state/pane/recent_hosts.json` (honoring `$XDG_STATE_HOME`).
pub fn recent_hosts_path() -> PathBuf {
    let base = std::env::var_os("XDG_STATE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(dirs::state_dir)
        .or_else(|| dirs::home_dir().map(|h| h.join(".local/state")))
        .unwrap_or_else(std::env::temp_dir);
    base.join("pane").join("recent_hosts.json")
}

pub fn load_recent_hosts() -> Vec<RecentHost> {
    load_recent_hosts_from(&recent_hosts_path())
}

pub fn load_recent_hosts_from(path: &Path) -> Vec<RecentHost> {
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    parse_recent_hosts_json(&text)
}

pub fn save_recent_hosts(hosts: &[RecentHost]) {
    save_recent_hosts_to(&recent_hosts_path(), hosts);
}

pub fn save_recent_hosts_to(path: &Path, hosts: &[RecentHost]) {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let json = serialize_recent_hosts_json(hosts);
    let _ = fs::write(path, json);
}

pub fn record_recent_host(
    hosts: &mut Vec<RecentHost>,
    target: &str,
    monitor: Option<String>,
    now_epoch: u64,
) {
    let trimmed = target.trim();
    if trimmed.is_empty() {
        return;
    }
    let prev_monitor = hosts
        .iter()
        .find(|h| h.target == trimmed)
        .and_then(|h| h.monitor.clone());
    hosts.retain(|h| h.target != trimmed);
    hosts.insert(
        0,
        RecentHost {
            target: trimmed.to_owned(),
            last_used_epoch: now_epoch,
            monitor: monitor.or(prev_monitor),
        },
    );
    hosts.truncate(MAX_RECENT_HOSTS);
}

pub fn remove_recent_host(hosts: &mut Vec<RecentHost>, idx: usize) {
    if idx < hosts.len() {
        hosts.remove(idx);
    }
}

pub fn format_relative_time(last_used_epoch: u64, now_epoch: u64) -> String {
    let diff = now_epoch.saturating_sub(last_used_epoch);
    if diff < 60 {
        "just now".to_owned()
    } else if diff < 3600 {
        format!("{}m ago", diff / 60)
    } else if diff < 86_400 {
        format!("{}h ago", diff / 3600)
    } else {
        format!("{}d ago", diff / 86_400)
    }
}

fn escape_json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

pub fn serialize_recent_hosts_json(hosts: &[RecentHost]) -> String {
    let mut out = String::from("[\n");
    for (idx, h) in hosts.iter().take(MAX_RECENT_HOSTS).enumerate() {
        out.push_str("  {\"target\": ");
        out.push_str(&escape_json_str(&h.target));
        out.push_str(", \"last_used_epoch\": ");
        out.push_str(&h.last_used_epoch.to_string());
        if let Some(ref mon) = h.monitor {
            out.push_str(", \"monitor\": ");
            out.push_str(&escape_json_str(mon));
        }
        out.push('}');
        if idx + 1 < hosts.len().min(MAX_RECENT_HOSTS) {
            out.push(',');
        }
        out.push('\n');
    }
    out.push_str("]\n");
    out
}

pub fn parse_recent_hosts_json(json: &str) -> Vec<RecentHost> {
    fn extract_str(obj: &str, key: &str) -> Option<String> {
        let pat = format!("\"{key}\"");
        let pos = obj.find(&pat)?;
        let rest = obj[pos + pat.len()..].trim_start().strip_prefix(':')?.trim_start();
        let rest = rest.strip_prefix('"')?;
        let mut out = String::new();
        let mut esc = false;
        for ch in rest.chars() {
            if esc {
                match ch {
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    c => out.push(c),
                }
                esc = false;
            } else if ch == '\\' {
                esc = true;
            } else if ch == '"' {
                return Some(out);
            } else {
                out.push(ch);
            }
        }
        None
    }

    fn extract_u64(obj: &str, key: &str) -> Option<u64> {
        let pat = format!("\"{key}\"");
        let pos = obj.find(&pat)?;
        let rest = obj[pos + pat.len()..].trim_start().strip_prefix(':')?.trim_start();
        let num: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        num.parse().ok()
    }

    let mut hosts = Vec::new();
    let mut depth = 0usize;
    let mut obj_start = None;
    let mut in_str = false;
    let mut escaped = false;

    for (idx, ch) in json.char_indices() {
        if in_str {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_str = false;
            }
            continue;
        }
        match ch {
            '"' => in_str = true,
            '{' => {
                if depth == 0 {
                    obj_start = Some(idx);
                }
                depth += 1;
            }
            '}' => {
                depth = depth.saturating_sub(1);
                if depth == 0
                    && let Some(start) = obj_start.take()
                {
                    let obj = &json[start..=idx];
                    if let Some(target) = extract_str(obj, "target")
                        && !target.trim().is_empty()
                    {
                        hosts.push(RecentHost {
                            target,
                            last_used_epoch: extract_u64(obj, "last_used_epoch").unwrap_or(0),
                            monitor: extract_str(obj, "monitor"),
                        });
                    }
                }
            }
            _ => {}
        }
    }

    hosts.truncate(MAX_RECENT_HOSTS);
    hosts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recent_hosts_dedup_mru_cap_and_json_roundtrip() {
        let mut list = Vec::new();
        for i in 0..18u64 {
            record_recent_host(&mut list, &format!("user@host-{i}"), None, 1_000 + i);
        }
        assert_eq!(list.len(), MAX_RECENT_HOSTS);
        assert_eq!(list[0].target, "user@host-17");

        // Re-recording an older entry bumps it to top and preserves monitor if None.
        record_recent_host(&mut list, "user@host-10", Some("eDP-1".into()), 2_000);
        record_recent_host(&mut list, "user@host-10", None, 2_100);
        assert_eq!(list[0].target, "user@host-10");
        assert_eq!(list[0].last_used_epoch, 2_100);
        assert_eq!(list[0].monitor.as_deref(), Some("eDP-1"));

        let json = serialize_recent_hosts_json(&list);
        let parsed = parse_recent_hosts_json(&json);
        assert_eq!(parsed, list);
    }

    #[test]
    fn relative_time_formatting() {
        assert_eq!(format_relative_time(1_000, 1_030), "just now");
        assert_eq!(format_relative_time(1_000, 1_300), "5m ago");
        assert_eq!(format_relative_time(1_000, 8_200), "2h ago");
        assert_eq!(format_relative_time(1_000, 260_200), "3d ago");
    }
}
